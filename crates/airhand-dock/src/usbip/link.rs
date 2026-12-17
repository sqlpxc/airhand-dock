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
//! takes the same lock, so unlinks work the same way. It lives exactly as long as the reader: a
//! device hook that panics on either thread ends the connection, and frees the device for the next.

use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering, fence};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::usb::{
    ControlOutcome, EndpointKind, LinkEvent, Recipient, RequestKind, SetupPacket, Speed, UsbDevice, descriptor_type,
    endpoint_slot, request,
};
use crate::usbip::proto::{self, Command, Direction, HEADER_LEN, ISO_DESCRIPTOR_LEN, IsoPacket, Submit, errno};
use crate::usbip::stream::{ReadWaker, Stream};

/// A host that stops reading must not block the threads feeding the device for long.
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
/// Receive buffer: back-to-back commands are read with one system call.
const RX_BUFFER: usize = 16 * 1024;
/// Pending IN requests one connection may hold; more is a misbehaving host.
const MAX_PENDING: usize = 256;
/// Isochronous requests one connection may have scheduled, and the OUT data they may hold
/// together; more is a misbehaving host.
const MAX_ISO_SCHEDULED: usize = 256;
const MAX_ISO_OUT_DATA: usize = proto::MAX_TRANSFER as usize;
/// The pacing thread sleeps until the earliest request is due, but looks at least this often
/// whether the connection is over.
const PACER_NAP: Duration = Duration::from_millis(20);
/// With one isochronous endpoint, requests come due in the order they are scheduled, so the
/// earliest one cannot change while the pacing thread sleeps for it. With several, a request on
/// another endpoint can come due first: the thread then looks this often, which bounds how late a
/// request completes.
const PACER_NAP_SHARED: Duration = Duration::from_millis(1);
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
    /// The client machine's interrupt time in milliseconds when the request's first frame began:
    /// usbip-win2 0.9.8.1 answers `QueryBusTime` with `KeQueryInterruptTime() / 10000`, and a
    /// start frame of 0 would make all captured audio look days old (usbip-win2 issue #200).
    InterruptTime = 1,
}

/// The [`StartFrame`] of a server's connections. Its backend sets it, and may only learn the right
/// one while attaching (which driver release answers), so every completion reads it afresh.
#[derive(Debug, Default)]
pub(crate) struct StartFrameSource(AtomicU8);

impl StartFrameSource {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn set(&self, start_frame: StartFrame) {
        self.0.store(start_frame as u8, Ordering::Relaxed);
    }

    fn get(&self) -> StartFrame {
        match self.0.load(Ordering::Relaxed) {
            1 => StartFrame::InterruptTime,
            _ => StartFrame::Zero,
        }
    }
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

/// An isochronous request as the host submitted it.
#[derive(Debug)]
struct IsoRequest {
    seqnum: u32,
    endpoint: u8,
    /// Frames from one packet to the next: the endpoint's service interval.
    period: u64,
    packets: Vec<IsoPacket>,
    /// OUT: the whole transfer buffer, which `packets` index into. Empty for IN.
    data: Vec<u8>,
}

/// A scheduled isochronous request.
#[derive(Debug)]
struct IsoUrb {
    req: IsoRequest,
    /// Frame of the first packet.
    start: u64,
    /// When the last packet's frame is over: the request completes then.
    due: Instant,
}

/// The isochronous requests of one connection, on its frame clock.
#[derive(Debug, Default)]
struct IsoSchedule {
    /// Set while the connection's pacing thread should run.
    clock: Option<FrameClock>,
    /// Scheduled requests, by due time.
    urbs: Vec<IsoUrb>,
    /// Per endpoint ([`endpoint_slot`]): the frame after the last one scheduled.
    next: [Option<u64>; 32],
    /// OUT bytes `urbs` hold.
    out_data: usize,
}

impl IsoSchedule {
    /// Drops everything scheduled, and starts (`Some`) or stops (`None`) the clock.
    fn reset(&mut self, clock: Option<FrameClock>) {
        *self = Self { clock, ..Self::default() };
    }

    /// Schedules `req` on the frames after its endpoint's previous request (completed, pending or
    /// unlinked alike), or from the current frame once those have passed (the endpoint is idle, or
    /// the host fell behind). So one endpoint's requests come due in the order they are scheduled.
    /// Hands `req` back when it cannot be scheduled: the connection is ending, or the host has too
    /// much scheduled already.
    fn schedule(&mut self, req: IsoRequest) -> Result<(), IsoRequest> {
        let Some(clock) = self.clock else { return Err(req) };
        if self.urbs.len() >= MAX_ISO_SCHEDULED || self.out_data + req.data.len() > MAX_ISO_OUT_DATA {
            log::warn!("too many isochronous requests, stalling seqnum {}", req.seqnum);
            return Err(req);
        }
        let now = clock.frame_at(Instant::now());
        let slot = endpoint_slot(req.endpoint);
        let start = self.next[slot].filter(|&next| next >= now).unwrap_or(now);
        let end = start + req.period * req.packets.len() as u64;
        self.next[slot] = Some(end);
        self.out_data += req.data.len();
        let due = clock.start_of(end);
        let at = self.urbs.partition_point(|u| u.due <= due);
        self.urbs.insert(at, IsoUrb { req, start, due });
        Ok(())
    }

    /// Removes the scheduled request `seqnum`, if it is still there. Its frames stay taken, as
    /// they would on a bus: the endpoint's next request goes after them (or from the current frame,
    /// once they have passed).
    fn unschedule(&mut self, seqnum: u32) -> bool {
        let Some(at) = self.urbs.iter().position(|u| u.req.seqnum == seqnum) else { return false };
        self.take(at);
        true
    }

    /// When the earliest request is due, if anything is scheduled.
    fn next_due(&self) -> Option<Instant> {
        self.urbs.first().map(|u| u.due)
    }

    /// Takes the earliest request if it is due at `now`.
    fn take_due(&mut self, now: Instant) -> Option<IsoUrb> {
        (self.next_due()? <= now).then(|| self.take(0))
    }

    fn take(&mut self, at: usize) -> IsoUrb {
        let urb = self.urbs.remove(at);
        self.out_data -= urb.req.data.len();
        urb
    }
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

/// The machine's interrupt time at `t` in milliseconds, truncated to 32 bits like a frame number:
/// what `KeQueryInterruptTime() / 10000` gave a driver then.
#[cfg(windows)]
fn interrupt_time_ms_at(t: Instant) -> u32 {
    let mut now = 0u64;
    // SAFETY: a plain out-parameter call.
    unsafe { windows_sys::Win32::System::WindowsProgramming::QueryInterruptTime(&mut now) };
    // Both clocks run in real time: carry the distance from `t` over, in 100 ns units.
    let ago = (Instant::now().saturating_duration_since(t).as_nanos() / 100) as u64;
    (now.saturating_sub(ago) / 10_000) as u32
}

/// Only usbip-win2 on Windows reports bus time from the interrupt time.
#[cfg(not(windows))]
fn interrupt_time_ms_at(_: Instant) -> u32 {
    0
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
    iso: IsoSchedule,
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

    /// Completes `urb`, whose last frame has passed: asks the device for its IN packets (or gives
    /// it the OUT packets) and sends the reply.
    fn complete_iso<D: UsbDevice + ?Sized>(&mut self, dev: &D, urb: IsoUrb, start_frame: StartFrame) {
        let IsoUrb { req: IsoRequest { seqnum, endpoint, period, mut packets, data }, start, .. } = urb;
        let dir_in = endpoint & 0x80 != 0;
        // No more than the transfer buffer: requests whose packets add up to more are refused.
        let room: usize = if dir_in { packets.iter().map(|p| p.length as usize).sum() } else { 0 };
        let need = HEADER_LEN + room + packets.len() * ISO_DESCRIPTOR_LEN;
        if self.buf.len() < need {
            self.buf.resize(need, 0);
        }
        let (mut at, mut total) = (HEADER_LEN, 0usize);
        for (i, p) in packets.iter_mut().enumerate() {
            let frame = start + i as u64 * period;
            let len = p.length as usize;
            p.actual_length = if dir_in {
                let n = dev.iso_in(endpoint, frame, &mut self.buf[at..at + len]).min(len);
                at += n;
                n as u32
            } else {
                let from = p.offset as usize;
                dev.iso_out(endpoint, frame, &data[from..from + len]);
                p.length
            };
            p.status = 0;
            total += p.actual_length as usize;
        }
        for p in &packets {
            p.write(&mut self.buf[at..at + ISO_DESCRIPTOR_LEN]);
            at += ISO_DESCRIPTOR_LEN;
        }
        let start_frame = match start_frame {
            StartFrame::Zero => 0,
            StartFrame::InterruptTime => self.iso.clock.map_or(0, |c| interrupt_time_ms_at(c.start_of(start))),
        };
        let n = packets.len() as u32;
        proto::write_ret_submit_iso(&mut self.buf, seqnum, 0, total as u32, start_frame, n, 0);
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
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic in a device hook must not take the device down for good.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Link {
    pub(crate) fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub(crate) fn has_pending_in(&self) -> bool {
        self.pending.load(Ordering::Relaxed) != 0
    }

    pub(crate) fn configuration(&self) -> u8 {
        self.configuration.load(Ordering::Acquire)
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
        tx.iso.reset(None);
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
        tx.iso.reset(None);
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
            tx.iso.reset(Some(FrameClock { epoch: Instant::now(), frame }));
        }
    }

    /// Ends [`pace`] for connection `generation`; what is still scheduled is dropped with it.
    fn stop_pacing(&self, generation: u64) {
        let mut tx = lock(&self.tx);
        if tx.generation == generation {
            tx.iso.reset(None);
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
        if !self.has_pending_in() {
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

    fn submit_iso(&self, generation: u64, req: IsoRequest) {
        let mut tx = lock(&self.tx);
        if tx.generation != generation {
            return;
        }
        match tx.iso.schedule(req) {
            Ok(()) => self.iso_wake.notify_one(),
            Err(req) => tx.send(&iso_error_reply(req.seqnum, &req.packets)),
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
            None if tx.iso.unschedule(victim) => -errno::ECONNRESET,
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
/// is kicked. Runs on the calling thread. `start_frames`: what isochronous replies report as their
/// start frame (`None`: 0, for clients that do not look at it).
pub(crate) fn serve<D: UsbDevice + ?Sized>(
    core: &Core<D>,
    stream: Stream,
    generation: u64,
    start_frames: Option<&StartFrameSource>,
) -> io::Result<()> {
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
    let info = core.dev.info();
    let nap = match info.isochronous_endpoints() {
        0 => return connection.run(),
        1 => PACER_NAP,
        _ => PACER_NAP_SHARED,
    };
    core.link.start_pacing(generation, info.speed().frame());
    thread::scope(|scope| {
        // Ends the pacing thread on every way out of the reader, panics included: the scope waits
        // for the thread before it returns or unwinds.
        let stop = StopPacing(&core.link, generation);
        let pacer = thread::Builder::new()
            .name("ahd-usbip-iso".into())
            .stack_size(PACER_STACK)
            .spawn_scoped(scope, || pace(core, generation, start_frames, nap))?;
        let result = connection.run();
        drop(stop);
        if pacer.join().is_err() {
            log::warn!("a device hook panicked on the isochronous pacing thread; the connection was closed");
        }
        result
    })
}

/// Ends the pacing thread of a connection when dropped.
struct StopPacing<'a>(&'a Link, u64);

impl Drop for StopPacing<'_> {
    fn drop(&mut self) {
        self.0.stop_pacing(self.1);
    }
}

/// Closes the connection when dropped during a panic: a device hook that panics on the pacing
/// thread must not leave the host with a stream that silently stops. The reader then ends, and
/// with it the connection.
struct KickOnPanic<'a>(&'a Link);

impl Drop for KickOnPanic<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.kick();
        }
    }
}

/// The pacing thread of connection `generation`: completes isochronous requests when their last
/// frame has passed, until [`Link::stop_pacing`]. Sleeps at most `nap` at a time.
fn pace<D: UsbDevice + ?Sized>(
    core: &Core<D>,
    generation: u64,
    start_frames: Option<&StartFrameSource>,
    nap: Duration,
) {
    let link = &core.link;
    // Declared before the lock guard, so that on a panic it runs once the lock is released.
    let _kick = KickOnPanic(link);
    let mut tx = lock(&link.tx);
    loop {
        if tx.generation != generation || tx.iso.clock.is_none() {
            return;
        }
        let now = Instant::now();
        if let Some(urb) = tx.iso.take_due(now) {
            let start_frame = start_frames.map_or(StartFrame::Zero, StartFrameSource::get);
            tx.complete_iso(&core.dev, urb, start_frame);
            continue;
        }
        match tx.iso.next_due() {
            None => tx = link.iso_wake.wait(tx).unwrap_or_else(PoisonError::into_inner),
            Some(due) => {
                // A plain sleep: high resolution on every platform (a condition variable's timeout
                // is only as fine as the system timer, 15.6 ms on Windows).
                drop(tx);
                thread::sleep(due.saturating_duration_since(now).min(nap));
                tx = lock(&link.tx);
            }
        }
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
    /// endpoint, packets outside the transfer buffer or longer than it together, which would also
    /// make a hostile host's IN reply far larger than its buffer).
    fn submit_iso(&mut self, s: &Submit, packets: Vec<IsoPacket>) {
        let address = s.endpoint_address();
        let endpoint =
            self.core.dev.info().endpoint(address).filter(|e| s.ep != 0 && e.kind == EndpointKind::Isochronous);
        let room = u64::from(s.transfer_buffer_length);
        let fits = packets.iter().all(|p| u64::from(p.offset) + u64::from(p.length) <= room)
            && packets.iter().map(|p| u64::from(p.length)).sum::<u64>() <= room;
        match endpoint {
            Some(e) if fits => {
                let data = if s.direction == Direction::Out { std::mem::take(&mut self.out) } else { Vec::new() };
                let req = IsoRequest { seqnum: s.seqnum, endpoint: address, period: e.iso_period(), packets, data };
                self.core.link.submit_iso(self.generation, req);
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
