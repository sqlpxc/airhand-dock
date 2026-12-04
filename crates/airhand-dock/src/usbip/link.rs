//! One device's USB/IP connection: answers the host's URBs from a [`UsbDevice`].
//!
//! The connection's reader thread ([`serve`]) decodes commands and answers control and OUT
//! transfers itself. IN transfers on interrupt and bulk endpoints are kept pending until the
//! device has data, like a real device that NAKs: either right away, or later from the thread
//! that fed the device ([`Link::notify_in`]). Pending requests and the write half of the stream
//! live behind one lock, so a reply is always written whole and an unlink can never race the
//! completion of its victim.
//!
//! Hot path (one input report): one uncontended lock, the device copying the report into a
//! reused buffer, one `send` of header plus report. Nothing is allocated per report.
//!
//! Isochronous transfers are paced on a frame clock instead (see [`UsbDevice`]'s "Isochronous
//! endpoints"): the reader schedules each request on the frames after the endpoint's previous one,
//! and a pacing thread ([`pace`]) completes it once its last frame has passed, asking the device for
//! the packets only then. The pacing thread exists only for devices with isochronous endpoints, and
//! takes the same lock, so unlinks work the same way.

use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering, fence};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::usb::{
    ControlOutcome, EndpointKind, LinkEvent, Recipient, RequestKind, SetupPacket, Speed, UsbDevice, descriptor_type,
    request,
};
use crate::usbip::proto::{self, Command, Direction, HEADER_LEN, ISO_DESCRIPTOR_LEN, IsoPacket, Submit, errno};
use crate::usbip::stream::{ReadWaker, Stream};

/// A host that stops reading must not block the threads feeding the device for long.
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
/// Receive buffer: back-to-back commands are read with one system call.
const RX_BUFFER: usize = 16 * 1024;
/// Pending IN requests one connection may hold, and isochronous requests it may have scheduled;
/// more is a misbehaving host.
const MAX_PENDING: usize = 256;
/// The pacing thread looks at least this often whether the connection is over.
const PACER_NAP: Duration = Duration::from_millis(20);
/// The pacing thread fills packets and copies small buffers.
const PACER_STACK: usize = 256 * 1024;

/// `SetFeature(PORT_RESET)` addressed to the port (class request, recipient "other"): how
/// usbip-win2 forwards a port reset to the server.
const PORT_RESET_REQUEST_TYPE: u8 = 0x23;
const PORT_RESET_FEATURE: u16 = 4;

/// A device and its link, shared by the connection thread and whoever feeds the device.
/// `dev` comes last so `Core<D>` can be unsized to `Core<dyn UsbDevice>`.
pub(crate) struct Core<D: ?Sized> {
    pub(crate) link: Link,
    pub(crate) dev: D,
}

impl<D> Core<D> {
    pub(crate) fn new(dev: D) -> Self {
        Self { link: Link::default(), dev }
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingIn {
    seqnum: u32,
    endpoint: u8,
    len: u32,
}

/// What RET_SUBMIT reports as an isochronous request's `start_frame`. The client copies it into
/// the URB, where class drivers compare it with the bus time their host controller reports
/// (`QueryBusTime`): usbaudio.sys takes the difference as the age of captured audio. A virtual
/// device has no bus, so the backend picks what matches the client's notion of bus time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum StartFrame {
    /// Always 0, as usbipd-win sends. usbip-win2 up to 0.9.8.0 and after 0.9.8.1 answers
    /// `QueryBusTime` with a counter starting near 0, so the difference stays plausible; Linux
    /// clients do not look at it.
    #[default]
    Zero = 0,
    /// The client machine's interrupt time in milliseconds when the request's first packet was
    /// due: usbip-win2 0.9.8.1 answers `QueryBusTime` with `KeQueryInterruptTime() / 10000`, and a
    /// start frame of 0 would make all captured audio look days old (usbip-win2 issue #200).
    #[cfg_attr(not(windows), allow(dead_code))]
    InterruptTime = 1,
}

/// The frame clock of one connection: frame 0 starts when the connection does.
#[derive(Clone, Copy, Debug)]
struct FrameClock {
    epoch: Instant,
    frame: Duration,
}

impl FrameClock {
    /// The frame in progress at `t`.
    fn frame_at(&self, t: Instant) -> u64 {
        (t.saturating_duration_since(self.epoch).as_nanos() / self.frame.as_nanos()) as u64
    }

    /// When frame `n` starts.
    fn start_of(&self, n: u64) -> Instant {
        self.epoch + Duration::from_nanos((u128::from(n) * self.frame.as_nanos()).min(u128::from(u64::MAX)) as u64)
    }
}

/// A scheduled isochronous request.
#[derive(Debug)]
struct IsoUrb {
    seqnum: u32,
    endpoint: u8,
    /// Frame of the first packet, and frames from one packet to the next.
    start: u64,
    period: u64,
    /// When the last packet's frame is over: the request completes then.
    due: Instant,
    packets: Vec<IsoPacket>,
    /// OUT: the whole transfer buffer, `packets` index into it.
    data: Vec<u8>,
}

/// The reply to an isochronous request that is refused: every packet failed.
fn iso_error_reply(seqnum: u32, packets: &[IsoPacket]) -> Vec<u8> {
    let mut reply = vec![0u8; HEADER_LEN + packets.len() * ISO_DESCRIPTOR_LEN];
    let n = packets.len() as u32;
    proto::write_ret_submit_iso(&mut reply, seqnum, -errno::EPIPE, 0, 0, n, n);
    for (p, d) in packets.iter().zip(reply[HEADER_LEN..].chunks_exact_mut(ISO_DESCRIPTOR_LEN)) {
        IsoPacket { actual_length: 0, status: -errno::EPIPE, ..*p }.write(d);
    }
    reply
}

/// Milliseconds of the machine's interrupt time (what `KeQueryInterruptTime() / 10000` gives a
/// driver), truncated to 32 bits like a frame number.
#[cfg(windows)]
fn interrupt_time_ms() -> u32 {
    let mut t = 0u64;
    // SAFETY: a plain out-parameter call.
    unsafe { windows_sys::Win32::System::WindowsProgramming::QueryInterruptTime(&mut t) };
    (t / 10_000) as u32
}

/// Index of an endpoint address in per-endpoint tables: OUT 0..15, IN 16..31.
const fn endpoint_slot(address: u8) -> usize {
    ((address & 0x0F) | ((address & 0x80) >> 3)) as usize
}

#[derive(Default)]
struct Tx {
    /// Write half of the current connection; `None` while disconnected or after a write failed.
    stream: Option<Stream>,
    /// Identifies the connection `stream` belongs to; replies of older connections are dropped.
    generation: u64,
    /// Wakes the connection's reader; set while it reads, cleared before it closes its stream.
    waker: Option<ReadWaker>,
    pending: VecDeque<PendingIn>,
    /// Reply buffer for IN completions, grown to the largest request seen and reused.
    buf: Vec<u8>,
    /// Scheduled isochronous requests, by due time.
    iso: Vec<IsoUrb>,
    /// Per endpoint ([`endpoint_slot`]): the frame after the last one scheduled.
    iso_next: [Option<u64>; 32],
    /// Set while the connection's pacing thread should run.
    clock: Option<FrameClock>,
}

impl Tx {
    fn send(&mut self, bytes: &[u8]) {
        let Some(stream) = &self.stream else { return };
        let mut w = stream;
        if let Err(e) = w.write_all(bytes) {
            log::debug!("USB/IP send failed, dropping the connection: {e}");
            stream.shutdown();
            self.stream = None;
            // The reader may be blocked on a host that stopped reading; it must end too.
            if let Some(waker) = self.waker {
                waker.wake();
            }
        }
    }

    /// Completes pending IN requests of `endpoint`, oldest first, for as long as the device has
    /// data. Returns how many requests remain pending (all endpoints).
    fn complete<D: UsbDevice + ?Sized>(&mut self, dev: &D, endpoint: u8) -> usize {
        while let Some(at) = self.pending.iter().position(|p| p.endpoint == endpoint) {
            let p = self.pending[at];
            let need = HEADER_LEN + p.len as usize;
            if self.buf.len() < need {
                self.buf.resize(need, 0);
            }
            let Some(n) = dev.poll_in(endpoint, &mut self.buf[HEADER_LEN..need]) else {
                break;
            };
            let n = n.min(p.len as usize);
            self.pending.remove(at);
            proto::write_ret_submit(&mut self.buf, p.seqnum, 0, n as u32);
            let reply = std::mem::take(&mut self.buf);
            self.send(&reply[..HEADER_LEN + n]);
            self.buf = reply;
        }
        self.pending.len()
    }

    /// Schedules `urb` on the frames after its endpoint's previous request (or from the current
    /// frame when the endpoint is idle or the host fell behind). Returns the refusal to send instead
    /// when too much is scheduled already.
    fn schedule(&mut self, mut urb: IsoUrb, period: u64) -> Result<(), Vec<u8>> {
        let Some(clock) = self.clock else { return Err(iso_error_reply(urb.seqnum, &urb.packets)) };
        if self.iso.len() >= MAX_PENDING {
            log::warn!("too many isochronous requests, stalling seqnum {}", urb.seqnum);
            return Err(iso_error_reply(urb.seqnum, &urb.packets));
        }
        let now = clock.frame_at(Instant::now());
        let slot = endpoint_slot(urb.endpoint);
        let start = self.iso_next[slot].filter(|&next| next >= now).unwrap_or(now);
        let end = start + period * urb.packets.len() as u64;
        self.iso_next[slot] = Some(end);
        urb.start = start;
        urb.period = period;
        urb.due = clock.start_of(end);
        let at = self.iso.partition_point(|u| u.due <= urb.due);
        self.iso.insert(at, urb);
        Ok(())
    }

    /// Removes the scheduled request `seqnum`, if it is still there.
    fn unschedule(&mut self, seqnum: u32) -> bool {
        let Some(at) = self.iso.iter().position(|u| u.seqnum == seqnum) else { return false };
        let urb = self.iso.remove(at);
        // An endpoint left with nothing scheduled starts afresh with its next request.
        if !self.iso.iter().any(|u| u.endpoint == urb.endpoint) {
            self.iso_next[endpoint_slot(urb.endpoint)] = None;
        }
        true
    }

    /// Completes `urb`, whose last frame has passed: asks the device for its IN packets (or gives
    /// it the OUT packets) and sends the reply.
    fn complete_iso<D: UsbDevice + ?Sized>(&mut self, dev: &D, mut urb: IsoUrb, start_frame: StartFrame) {
        let dir_in = urb.endpoint & 0x80 != 0;
        let data: usize = if dir_in { urb.packets.iter().map(|p| p.length as usize).sum() } else { 0 };
        let need = HEADER_LEN + data + urb.packets.len() * ISO_DESCRIPTOR_LEN;
        if self.buf.len() < need {
            self.buf.resize(need, 0);
        }
        let (mut at, mut total) = (HEADER_LEN, 0usize);
        for (i, p) in urb.packets.iter_mut().enumerate() {
            let frame = urb.start + i as u64 * urb.period;
            let len = p.length as usize;
            p.actual_length = if dir_in {
                let n = dev.iso_in(urb.endpoint, frame, &mut self.buf[at..at + len]).min(len);
                at += n;
                n as u32
            } else {
                let from = p.offset as usize;
                dev.iso_out(urb.endpoint, frame, &urb.data[from..from + len]);
                p.length
            };
            p.status = 0;
            total += p.actual_length as usize;
        }
        for p in &urb.packets {
            p.write(&mut self.buf[at..at + ISO_DESCRIPTOR_LEN]);
            at += ISO_DESCRIPTOR_LEN;
        }
        let start = match start_frame {
            StartFrame::Zero => 0,
            #[cfg(windows)]
            StartFrame::InterruptTime => {
                let elapsed = self.clock.map_or(Duration::ZERO, |c| {
                    c.frame * (urb.period * urb.packets.len() as u64).min(u64::from(u32::MAX)) as u32
                });
                interrupt_time_ms().wrapping_sub(elapsed.as_millis() as u32)
            }
            #[cfg(not(windows))]
            StartFrame::InterruptTime => 0,
        };
        let n = urb.packets.len() as u32;
        proto::write_ret_submit_iso(&mut self.buf, urb.seqnum, 0, total as u32, start, n, 0);
        let reply = std::mem::take(&mut self.buf);
        self.send(&reply[..at]);
        self.buf = reply;
    }
}

/// Connection state of one device, see the module documentation.
#[derive(Default)]
pub(crate) struct Link {
    tx: Mutex<Tx>,
    /// Mirrors `tx.pending.len()` so [`Link::notify_in`] can skip the lock when nothing waits.
    pending: AtomicUsize,
    connected: AtomicBool,
    configuration: AtomicU8,
    /// Wakes the pacing thread: something was scheduled, or the connection ends.
    iso_wake: Condvar,
    /// [`StartFrame`], as set by the backend.
    start_frame: AtomicU8,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic in a device hook must not take the device down for good.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Link {
    pub(crate) fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub(crate) fn configuration(&self) -> u8 {
        self.configuration.load(Ordering::Acquire)
    }

    /// What isochronous replies report as their start frame (see [`StartFrame`]).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn set_start_frame(&self, start_frame: StartFrame) {
        self.start_frame.store(start_frame as u8, Ordering::Relaxed);
    }

    fn start_frame(&self) -> StartFrame {
        match self.start_frame.load(Ordering::Relaxed) {
            1 => StartFrame::InterruptTime,
            _ => StartFrame::Zero,
        }
    }

    /// Makes `stream` the device's connection. `None` when another connection holds the device
    /// (the import is then refused as busy).
    pub(crate) fn claim(&self, stream: &Stream) -> io::Result<Option<u64>> {
        let writer = stream.try_clone()?;
        writer.set_write_timeout(Some(WRITE_TIMEOUT))?;
        let mut tx = lock(&self.tx);
        if tx.stream.is_some() || self.is_connected() {
            return Ok(None);
        }
        tx.generation += 1;
        tx.stream = Some(writer);
        tx.pending.clear();
        tx.iso.clear();
        tx.iso_next = [None; 32];
        tx.clock = None;
        self.pending.store(0, Ordering::SeqCst);
        self.configuration.store(0, Ordering::Release);
        self.connected.store(true, Ordering::Release);
        Ok(Some(tx.generation))
    }

    /// Ends connection `generation` (no-op for an older one).
    pub(crate) fn release(&self, generation: u64) {
        let mut tx = lock(&self.tx);
        if tx.generation != generation {
            return;
        }
        if let Some(stream) = tx.stream.take() {
            stream.shutdown();
        }
        tx.waker = None;
        tx.pending.clear();
        tx.iso.clear();
        tx.clock = None;
        self.iso_wake.notify_all();
        self.pending.store(0, Ordering::SeqCst);
        self.configuration.store(0, Ordering::Release);
        self.connected.store(false, Ordering::Release);
    }

    /// Starts the frame clock of connection `generation`: from now on isochronous requests are
    /// scheduled, and [`pace`] completes them.
    fn start_pacing(&self, generation: u64, frame: Duration) {
        let mut tx = lock(&self.tx);
        if tx.generation == generation {
            tx.clock = Some(FrameClock { epoch: Instant::now(), frame });
        }
    }

    /// Ends [`pace`] for connection `generation`; what is still scheduled is dropped with it.
    fn stop_pacing(&self, generation: u64) {
        let mut tx = lock(&self.tx);
        if tx.generation == generation {
            tx.clock = None;
            tx.iso.clear();
        }
        self.iso_wake.notify_all();
    }

    /// Closes the current connection, if any. Its reader thread then ends and reports
    /// [`LinkEvent::Disconnected`].
    pub(crate) fn kick(&self) {
        let mut tx = lock(&self.tx);
        if let Some(stream) = tx.stream.take() {
            // Later reads fail at once; one already blocked is woken by the waker.
            stream.shutdown();
        }
        if let Some(waker) = tx.waker {
            waker.wake();
        }
    }

    fn set_waker(&self, generation: u64, waker: ReadWaker) {
        let mut tx = lock(&self.tx);
        if tx.generation == generation {
            tx.waker = Some(waker);
        }
    }

    /// See [`VirtualDevice::notify_in`](crate::usb::VirtualDevice::notify_in).
    pub(crate) fn notify_in<D: UsbDevice + ?Sized>(&self, dev: &D, endpoint: u8) {
        // Pairs with the fence in `submit_in`: either this load sees the new pending request, or
        // the reader's poll of the device sees the data written before this call.
        fence(Ordering::SeqCst);
        if self.pending.load(Ordering::Relaxed) == 0 {
            return;
        }
        let mut tx = lock(&self.tx);
        let left = tx.complete(dev, endpoint);
        self.pending.store(left, Ordering::Relaxed);
    }

    fn submit_in<D: UsbDevice + ?Sized>(&self, dev: &D, generation: u64, p: PendingIn) {
        let mut tx = lock(&self.tx);
        if tx.generation != generation {
            return;
        }
        if tx.pending.len() >= MAX_PENDING {
            log::warn!("too many pending IN requests, stalling seqnum {}", p.seqnum);
            let mut h = [0u8; HEADER_LEN];
            proto::write_ret_submit(&mut h, p.seqnum, -errno::EPIPE, 0);
            tx.send(&h);
            return;
        }
        tx.pending.push_back(p);
        self.pending.store(tx.pending.len(), Ordering::Relaxed);
        fence(Ordering::SeqCst);
        let left = tx.complete(dev, p.endpoint);
        self.pending.store(left, Ordering::Relaxed);
    }

    fn submit_iso(&self, generation: u64, urb: IsoUrb, period: u64) {
        let mut tx = lock(&self.tx);
        if tx.generation != generation {
            return;
        }
        match tx.schedule(urb, period) {
            Ok(()) => self.iso_wake.notify_one(),
            Err(refusal) => tx.send(&refusal),
        }
    }

    fn unlink(&self, generation: u64, seqnum: u32, victim: u32) {
        let mut tx = lock(&self.tx);
        if tx.generation != generation {
            return;
        }
        // -ECONNRESET: the victim was still pending and will never be answered. 0: its RET_SUBMIT
        // has already been sent (the reply crossed the unlink on the wire).
        let status = match tx.pending.iter().position(|p| p.seqnum == victim) {
            Some(at) => {
                tx.pending.remove(at);
                self.pending.store(tx.pending.len(), Ordering::Relaxed);
                -errno::ECONNRESET
            }
            None if tx.unschedule(victim) => -errno::ECONNRESET,
            None => 0,
        };
        let mut h = [0u8; HEADER_LEN];
        proto::write_ret_unlink(&mut h, seqnum, status);
        tx.send(&h);
    }

    fn send(&self, generation: u64, bytes: &[u8]) {
        let mut tx = lock(&self.tx);
        if tx.generation == generation {
            tx.send(bytes);
        }
    }

    fn set_configuration(&self, value: u8) {
        self.configuration.store(value, Ordering::Release);
    }
}

/// Serves connection `generation` (from [`Link::claim`]) until the host disconnects or the link
/// is kicked. Runs on the calling thread.
pub(crate) fn serve<D: UsbDevice + ?Sized>(core: &Core<D>, stream: Stream, generation: u64) -> io::Result<()> {
    /// Releases the link and reports the disconnect even if a device hook panics.
    struct Release<'a, D: UsbDevice + ?Sized>(&'a Core<D>, u64);
    impl<D: UsbDevice + ?Sized> Drop for Release<'_, D> {
        fn drop(&mut self) {
            self.0.link.release(self.1);
            self.0.dev.on_link(LinkEvent::Disconnected);
        }
    }

    stream.set_nodelay()?;
    stream.set_read_timeout(None)?;
    let waker = stream.read_waker();
    // Declared before the guard, so on every way out (panics included) the link is released,
    // and the waker cleared, before the connection's stream is closed.
    let mut connection = Connection {
        core,
        generation,
        rx: BufReader::with_capacity(RX_BUFFER, stream),
        reply: Vec::with_capacity(HEADER_LEN + 256),
        out: Vec::new(),
        alternates: [0; 32],
    };
    core.dev.on_link(LinkEvent::Connected);
    let _release = Release(core, generation);
    core.link.set_waker(generation, waker);
    if !core.dev.info().has_isochronous() {
        return connection.run();
    }
    core.link.start_pacing(generation, core.dev.info().speed().frame());
    thread::scope(|scope| {
        let pacer = thread::Builder::new()
            .name("ahd-usbip-iso".into())
            .stack_size(PACER_STACK)
            .spawn_scoped(scope, || pace(core, generation))?;
        let result = connection.run();
        core.link.stop_pacing(generation);
        if pacer.join().is_err() {
            log::warn!("the isochronous pacing thread panicked");
        }
        result
    })
}

/// The pacing thread of connection `generation`: completes isochronous requests when their last
/// frame has passed, until [`Link::stop_pacing`].
fn pace<D: UsbDevice + ?Sized>(core: &Core<D>, generation: u64) {
    let link = &core.link;
    let mut tx = lock(&link.tx);
    loop {
        if tx.generation != generation || tx.clock.is_none() {
            return;
        }
        let Some(due) = tx.iso.first().map(|u| u.due) else {
            tx = link.iso_wake.wait(tx).unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        let now = Instant::now();
        if due > now {
            // A plain sleep: high resolution on every platform (a condition variable's timeout is
            // only as fine as the system timer, 15.6 ms on Windows).
            drop(tx);
            thread::sleep((due - now).min(PACER_NAP));
            tx = lock(&link.tx);
            continue;
        }
        let urb = tx.iso.remove(0);
        tx.complete_iso(&core.dev, urb, link.start_frame());
    }
}

struct Connection<'a, D: UsbDevice + ?Sized> {
    core: &'a Core<D>,
    generation: u64,
    rx: BufReader<Stream>,
    /// Header plus data of control replies, reused.
    reply: Vec<u8>,
    /// OUT data of the current command, reused.
    out: Vec<u8>,
    /// Alternate setting selected for each interface.
    alternates: [u8; 32],
}

impl<D: UsbDevice + ?Sized> Connection<'_, D> {
    fn run(&mut self) -> io::Result<()> {
        let mut header = [0u8; HEADER_LEN];
        loop {
            match self.rx.read_exact(&mut header) {
                Ok(()) => {}
                // The host closed the connection: the normal way for it to end.
                Err(e) if is_disconnect(&e) => return Ok(()),
                Err(e) => return Err(e),
            }
            match proto::parse_command(&header)? {
                Command::Submit(s) => self.submit(&s)?,
                Command::Unlink { seqnum, victim } => self.core.link.unlink(self.generation, seqnum, victim),
            }
        }
    }

    fn submit(&mut self, s: &Submit) -> io::Result<()> {
        // OUT data, then isochronous packet descriptors, follow the header.
        self.out.resize(s.out_len(), 0);
        self.rx.read_exact(&mut self.out)?;
        if s.iso_packets() > 0 {
            let mut packets = Vec::with_capacity(s.iso_packets());
            let mut d = [0u8; ISO_DESCRIPTOR_LEN];
            for _ in 0..s.iso_packets() {
                self.rx.read_exact(&mut d)?;
                packets.push(IsoPacket::parse(&d));
            }
            self.submit_iso(s, packets);
            return Ok(());
        }

        if s.ep == 0 {
            self.control(s);
            return Ok(());
        }

        let address = s.endpoint_address();
        let usable = self
            .core
            .dev
            .info()
            .endpoint(address)
            .is_some_and(|e| matches!(e.kind, EndpointKind::Interrupt | EndpointKind::Bulk));
        if !usable {
            self.reply_status(s.seqnum, -errno::EPIPE, 0);
            return Ok(());
        }
        match s.direction {
            Direction::In => self.core.link.submit_in(
                &self.core.dev,
                self.generation,
                PendingIn { seqnum: s.seqnum, endpoint: address, len: s.transfer_buffer_length },
            ),
            Direction::Out => {
                let ok = self.core.dev.on_out(address, &self.out);
                let (status, actual) = if ok { (0, self.out.len() as u32) } else { (-errno::EPIPE, 0) };
                self.reply_status(s.seqnum, status, actual);
            }
        }
        Ok(())
    }

    /// An isochronous request: scheduled on its endpoint, or refused (unknown or not isochronous
    /// endpoint, packets outside the transfer buffer).
    fn submit_iso(&mut self, s: &Submit, packets: Vec<IsoPacket>) {
        let address = s.endpoint_address();
        let endpoint =
            self.core.dev.info().endpoint(address).filter(|e| s.ep != 0 && e.kind == EndpointKind::Isochronous);
        let fits =
            packets.iter().all(|p| u64::from(p.offset) + u64::from(p.length) <= u64::from(s.transfer_buffer_length));
        match endpoint {
            Some(e) if fits => {
                let data = if s.direction == Direction::Out { std::mem::take(&mut self.out) } else { Vec::new() };
                let urb = IsoUrb {
                    seqnum: s.seqnum,
                    endpoint: address,
                    start: 0,
                    period: 0,
                    due: Instant::now(),
                    packets,
                    data,
                };
                self.core.link.submit_iso(self.generation, urb, e.iso_period());
            }
            _ => {
                log::debug!("stalling isochronous request {} on endpoint {address:#04x}", s.seqnum);
                self.core.link.send(self.generation, &iso_error_reply(s.seqnum, &packets));
            }
        }
    }

    fn reply_status(&self, seqnum: u32, status: i32, actual: u32) {
        let mut h = [0u8; HEADER_LEN];
        proto::write_ret_submit(&mut h, seqnum, status, actual);
        self.core.link.send(self.generation, &h);
    }

    fn control(&mut self, s: &Submit) {
        let setup = SetupPacket::from_bytes(s.setup);
        let want = if setup.is_in() { usize::from(setup.length).min(s.transfer_buffer_length as usize) } else { 0 };
        self.reply.clear();
        self.reply.resize(HEADER_LEN + want, 0);

        let outcome = match self.core.dev.control(&setup, &self.out, &mut self.reply[HEADER_LEN..]) {
            ControlOutcome::NotHandled => self.standard(&setup, want),
            handled => handled,
        };
        let (status, actual) = match outcome {
            ControlOutcome::Data(n) if setup.is_in() => (0, n.min(want)),
            ControlOutcome::Data(_) | ControlOutcome::Ack => (0, if setup.is_in() { 0 } else { self.out.len() }),
            ControlOutcome::Stall | ControlOutcome::NotHandled => {
                log::trace!("stalling control request {setup:02x?}");
                (-errno::EPIPE, 0)
            }
        };
        proto::write_ret_submit(&mut self.reply, s.seqnum, status, actual as u32);
        // Only IN replies carry data; an OUT reply just says how much was taken.
        let data = if setup.is_in() { actual } else { 0 };
        self.core.link.send(self.generation, &self.reply[..HEADER_LEN + data]);
    }

    /// Copies `bytes` into the reply, truncated to what the host asked for.
    fn put(&mut self, bytes: &[u8], want: usize) -> ControlOutcome {
        let n = bytes.len().min(want);
        self.reply[HEADER_LEN..HEADER_LEN + n].copy_from_slice(&bytes[..n]);
        ControlOutcome::Data(n)
    }

    /// Standard requests the device left to the link, answered from its descriptors.
    fn standard(&mut self, setup: &SetupPacket, want: usize) -> ControlOutcome {
        let core = self.core;
        let info = core.dev.info();

        if setup.request_type == PORT_RESET_REQUEST_TYPE
            && setup.request == request::SET_FEATURE
            && setup.value == PORT_RESET_FEATURE
        {
            core.link.set_configuration(0);
            self.alternates = [0; 32];
            core.dev.on_link(LinkEvent::Reset);
            return ControlOutcome::Ack;
        }
        if setup.kind() != RequestKind::Standard {
            return ControlOutcome::Stall;
        }

        match (setup.request, setup.recipient(), setup.is_in()) {
            (request::GET_DESCRIPTOR, Recipient::Device, true) => match setup.value_high() {
                descriptor_type::DEVICE => self.put(info.device_descriptor(), want),
                descriptor_type::CONFIGURATION if setup.value_low() == 0 => self.put(info.config_descriptor(), want),
                descriptor_type::STRING => match info.string(setup.value_low()) {
                    Some(s) => self.put(s, want),
                    None => ControlOutcome::Stall,
                },
                descriptor_type::DEVICE_QUALIFIER if info.speed() == Speed::High => {
                    // Same device at full speed: the fields of the device descriptor that apply.
                    let d = info.device_descriptor();
                    let q = [10, descriptor_type::DEVICE_QUALIFIER, d[2], d[3], d[4], d[5], d[6], d[7], 1, 0];
                    self.put(&q, want)
                }
                // A full-speed-only device stalls DEVICE_QUALIFIER (USB 2.0 §9.6.2); no BOS below USB 2.1.
                _ => ControlOutcome::Stall,
            },
            (request::GET_DESCRIPTOR, Recipient::Interface, true) => {
                match info.interface_descriptor(setup.index as u8, setup.value_high()) {
                    Some(d) => self.put(d, want),
                    None => ControlOutcome::Stall,
                }
            }
            (request::SET_CONFIGURATION, Recipient::Device, false) => {
                let value = setup.value_low();
                if value != 0 && value != info.config_value() {
                    return ControlOutcome::Stall;
                }
                core.link.set_configuration(value);
                self.alternates = [0; 32];
                core.dev.on_link(LinkEvent::Configured(value));
                ControlOutcome::Ack
            }
            (request::GET_CONFIGURATION, Recipient::Device, true) => self.put(&[core.link.configuration()], want),
            (request::SET_INTERFACE, Recipient::Interface, false) => {
                let (interface, alternate) = (setup.index as u8, setup.value_low());
                if !info.has_alternate(interface, alternate) {
                    return ControlOutcome::Stall;
                }
                self.alternates[usize::from(interface & 31)] = alternate;
                core.dev.on_link(LinkEvent::AlternateSetting { interface, alternate });
                ControlOutcome::Ack
            }
            (request::GET_INTERFACE, Recipient::Interface, true) => {
                let interface = setup.index as u8;
                if !info.has_alternate(interface, 0) {
                    return ControlOutcome::Stall;
                }
                self.put(&[self.alternates[usize::from(interface & 31)]], want)
            }
            (request::GET_STATUS, recipient, true) => {
                let status = match recipient {
                    Recipient::Device => u8::from(info.self_powered()),
                    _ => 0,
                };
                self.put(&[status, 0], want)
            }
            // Remote wakeup and endpoint halt are accepted and have no effect: endpoints never halt.
            (request::CLEAR_FEATURE | request::SET_FEATURE, _, false) => ControlOutcome::Ack,
            // UDE / vhci-hcd assign the address themselves; accept it if one is forwarded anyway.
            (request::SET_ADDRESS, Recipient::Device, false) => ControlOutcome::Ack,
            _ => ControlOutcome::Stall,
        }
    }
}

fn is_disconnect(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
    )
}
