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

use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering, fence};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::usb::{
    ControlOutcome, EndpointKind, LinkEvent, Recipient, RequestKind, SetupPacket, Speed, UsbDevice, descriptor_type,
    request,
};
use crate::usbip::proto::{self, Command, Direction, HEADER_LEN, ISO_DESCRIPTOR_LEN, Submit, errno};
use crate::usbip::stream::{ReadWaker, Stream};

/// A host that stops reading must not block the threads feeding the device for long.
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
/// Receive buffer: back-to-back commands are read with one system call.
const RX_BUFFER: usize = 16 * 1024;
/// Pending IN requests one connection may hold; more is a misbehaving host.
const MAX_PENDING: usize = 256;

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
}

/// Connection state of one device, see the module documentation.
#[derive(Default)]
pub(crate) struct Link {
    tx: Mutex<Tx>,
    /// Mirrors `tx.pending.len()` so [`Link::notify_in`] can skip the lock when nothing waits.
    pending: AtomicUsize,
    connected: AtomicBool,
    configuration: AtomicU8,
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
        self.pending.store(0, Ordering::SeqCst);
        self.configuration.store(0, Ordering::Release);
        self.connected.store(false, Ordering::Release);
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
    connection.run()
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
            // No isochronous endpoints yet: consume the descriptors to stay in sync, then stall.
            io::copy(&mut (&mut self.rx).take((s.iso_packets() * ISO_DESCRIPTOR_LEN) as u64), &mut io::sink())?;
            self.reply_status(s.seqnum, -errno::EPIPE, 0);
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
        self.core.link.send(self.generation, &self.reply[..HEADER_LEN + actual]);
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
