//! A USB Video Class 1.1 camera. Each camera offers one mode, chosen to match the source:
//! no decoding, scaling, color conversion or re-encoding in the dock. The USB host can read the
//! video through its normal capture APIs (e.g. DirectShow or V4L2).
//!
//! Submit complete frames, not USB packets. A new frame replaces the one waiting, never one
//! already being sent. While a program captures, the last frame repeats at the advertised rate
//! (a static remote desktop is still a live camera). No video is sent before the first frame.

#[cfg(test)]
mod tests;
mod uvc;

use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{Error, ErrorKind, Result};
use crate::usb::{AnyDevice, DeviceInfo, Pluggable, VirtualDevice};

const EP_IN: u8 = 0x81;
/// One UVC payload, possibly split across several USB bulk reads.
const PAYLOAD: usize = 64 * 1024;
const HEADER: usize = 2;

/// The bytes in each frame, in top-to-bottom order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoFormat {
    /// One standalone baseline JPEG, SOI through EOI. Useful for passing through webcam MJPEG.
    Mjpeg,
    /// Tightly packed 4:2:0: Y plane, then interleaved U,V. Typical hardware decoder output.
    Nv12,
    /// Tightly packed 4:2:2: Y0,U,Y1,V (also called YUYV).
    Yuy2,
}

/// The one mode offered to the OS. Default: 1280×720 MJPEG at 30 fps.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CameraConfig {
    pub format: VideoFormat,
    pub width: u16,
    pub height: u16,
    pub fps: u32,
    /// Default 1D6B:0102, like Linux's webcam gadget.
    pub vendor_id: u16,
    pub product_id: u16,
    pub manufacturer: String,
    pub product: String,
    /// 1-126 ASCII letters and digits. Use distinct serials for simultaneous cameras.
    pub serial: Option<String>,
}

impl Default for CameraConfig {
    fn default() -> Self {
        Self {
            format: VideoFormat::Mjpeg,
            width: 1280,
            height: 720,
            fps: 30,
            vendor_id: 0x1d6b,
            product_id: 0x0102,
            manufacturer: "airhand-dock".into(),
            product: "Virtual Camera".into(),
            serial: None,
        }
    }
}

fn invalid(what: &str) -> Error {
    Error::new(ErrorKind::InvalidArgument, format!("camera: {what}"))
}

impl CameraConfig {
    /// Upper bound across all modes, also the binary sidecar frame limit.
    pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

    pub fn format(mut self, format: VideoFormat) -> Self {
        self.format = format;
        self
    }

    pub fn size(mut self, width: u16, height: u16) -> Self {
        self.width = width;
        self.height = height;
        self
    }

    pub fn fps(mut self, fps: u32) -> Self {
        self.fps = fps;
        self
    }

    pub fn ids(mut self, vendor_id: u16, product_id: u16) -> Self {
        self.vendor_id = vendor_id;
        self.product_id = product_id;
        self
    }

    pub fn manufacturer(mut self, name: impl Into<String>) -> Self {
        self.manufacturer = name.into();
        self
    }

    pub fn product(mut self, name: impl Into<String>) -> Self {
        self.product = name.into();
        self
    }

    pub fn serial(mut self, serial: impl Into<String>) -> Self {
        self.serial = Some(serial.into());
        self
    }

    /// Exact byte count for raw formats; the largest allowed JPEG for MJPEG.
    pub fn max_frame_bytes(&self) -> usize {
        let pixels = usize::from(self.width) * usize::from(self.height);
        match self.format {
            VideoFormat::Mjpeg => pixels.saturating_mul(2).max(65536),
            VideoFormat::Nv12 => pixels.saturating_add(pixels / 2),
            VideoFormat::Yuy2 => pixels.saturating_mul(2),
        }
    }

    fn validate(&self) -> Result<()> {
        let dimension = |v| (16..=4096).contains(&v) && v % 2 == 0;
        if !dimension(self.width) || !dimension(self.height) || self.max_frame_bytes() > Self::MAX_FRAME_BYTES {
            return Err(invalid("width and height must be even, 16-4096, at most 16 MiB per frame"));
        }
        if !(1..=120).contains(&self.fps)
            || self.max_frame_bytes() as u64 * 8 * u64::from(self.fps) > u64::from(u32::MAX)
        {
            return Err(invalid("use 1-120 fps and a mode whose maximum bitrate fits in 32 bits"));
        }
        if self.manufacturer.is_empty() || self.product.is_empty() {
            return Err(invalid("the manufacturer and product names must not be empty"));
        }
        if self
            .serial
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 126 || !s.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return Err(invalid("the serial must be 1-126 ASCII letters and digits"));
        }
        Ok(())
    }

    fn check_frame(&self, frame: &[u8]) -> Result<()> {
        let size = self.max_frame_bytes();
        if self.format == VideoFormat::Mjpeg {
            if frame.len() > size || jpeg_size(frame) != Some((self.width, self.height)) {
                return Err(invalid("expected a baseline JPEG matching the camera size and buffer limit"));
            }
        } else if frame.len() != size {
            return Err(invalid("wrong raw frame length (expected tightly packed pixels)"));
        }
        Ok(())
    }
}

/// Check the envelope and SOF0 dimensions, not the compressed pixels. Skip length-delimited
/// segments (including thumbnails); never search the entire frame for a marker.
fn jpeg_size(frame: &[u8]) -> Option<(u16, u16)> {
    let mut data = frame.strip_prefix(&[0xff, 0xd8])?.strip_suffix(&[0xff, 0xd9])?;
    let mut size = None;
    loop {
        data = data.strip_prefix(&[0xff])?;
        while data.first() == Some(&0xff) {
            data = &data[1..];
        }
        let (&marker, rest) = data.split_first()?;
        let len = usize::from(u16::from_be_bytes(rest.get(..2)?.try_into().ok()?));
        let segment = rest.get(2..len)?;
        match marker {
            0xc0 if size.is_none()
                && segment.len() >= 6
                && segment[0] == 8
                && matches!(segment[5], 1 | 3)
                && segment.len() == 6 + 3 * usize::from(segment[5]) =>
            {
                let h = u16::from_be_bytes([segment[1], segment[2]]);
                let w = u16::from_be_bytes([segment[3], segment[4]]);
                size = Some((w, h));
            }
            0xda if len < rest.len() && segment.len() >= 6 && segment.len() == 4 + 2 * usize::from(segment[0]) => {
                return size;
            }
            0xe0..=0xef | 0xfe | 0xdb | 0xc4 | 0xdd => {}
            _ => return None,
        }
        data = &rest[len..];
    }
}

#[derive(Default)]
struct Stream {
    committed: bool,
    error: u8,
    /// Only the producer writes `next`. Only the host advances through `current`.
    current: Vec<u8>,
    next: Vec<u8>,
    ready: bool,
    offset: usize,
    fid: u8,
    /// Last short payload ended exactly on a read boundary: terminate it with a zero-length read.
    zlp: bool,
    due: Option<Instant>,
    last_fresh: bool,
    fresh: u64,
    repeated: u64,
    last_read: Option<Instant>,
    /// A read is waiting for the next frame (or the first write).
    waiting: bool,
    shutdown: bool,
}

impl Stream {
    fn stop(&mut self) {
        if self.fresh != 0 {
            log::debug!("camera: {} new frames, {} repeats", self.fresh, self.repeated);
        }
        self.fresh = 0;
        self.repeated = 0;
        self.committed = false;
        self.offset = 0;
        self.zlp = false;
        self.waiting = false;
        self.last_read = None;
        self.due = None;
        self.last_fresh = false;
    }

    fn clear(&mut self) {
        // A subsequent frame always starts with a new header. Terminate any partial payload
        // before that header, or the host would append it to the previous frame's data.
        self.zlp |= self.offset % (PAYLOAD - HEADER) != 0;
        self.current.clear();
        self.next.clear();
        self.ready = false;
        self.offset = 0;
        self.due = None;
        self.last_fresh = false;
    }

    fn has_frame(&self) -> bool {
        self.ready || !self.current.is_empty()
    }

    /// Follow a live producer within half a frame of the nominal clock. Otherwise clocks with
    /// the same frequency but slightly different phases can repeatedly miss one another: a
    /// duplicate frame followed by a dropped one. A still image uses the normal periodic timer.
    fn deadline(&self, period: Duration) -> Option<Instant> {
        let due = self.due?;
        Some(if !self.last_fresh {
            due
        } else if self.ready {
            due - period / 2
        } else {
            due + period / 2
        })
    }

    fn read(&mut self, buf: &mut [u8], now: Instant, period: Duration) -> Option<usize> {
        if buf.len() <= HEADER {
            return Some(0);
        }
        if !self.committed {
            return None;
        }
        self.last_read = Some(now);
        if std::mem::take(&mut self.zlp) {
            return Some(0);
        }
        if self.offset == 0 {
            if !self.has_frame() || self.deadline(period).is_some_and(|due| now < due) {
                return None;
            }
            self.last_fresh = self.ready;
            if self.ready {
                std::mem::swap(&mut self.current, &mut self.next);
                self.ready = false;
                self.fresh += 1;
            } else {
                self.repeated += 1;
            }
            self.fid ^= 1;
            // Preserve cadence through small scheduling delays, but never catch up with a burst.
            let next = self.due.unwrap_or(now) + period;
            self.due = Some(if next <= now { now + period } else { next });
        }

        // A bulk payload ends at dwMaxPayloadTransferSize or a short read. Smaller host URBs
        // (e.g. 16 KiB on Linux) continue the same payload without another UVC header.
        let body = PAYLOAD - HEADER;
        let within = self.offset % body;
        let remaining = &self.current[self.offset..];
        let header = if within == 0 {
            let eof = if remaining.len() <= body { 2 } else { 0 };
            buf[..HEADER].copy_from_slice(&[HEADER as u8, 0x80 | eof | self.fid]);
            HEADER
        } else {
            0
        };
        let n = remaining.len().min(body - within).min(buf.len() - header);
        buf[header..header + n].copy_from_slice(&remaining[..n]);
        self.offset += n;
        if self.offset == self.current.len() {
            self.zlp = header + n == buf.len() && within + n < body;
            self.offset = 0;
        }
        Some(header + n)
    }
}

/// The device behind [`Camera`].
pub struct Uvc {
    info: DeviceInfo,
    config: CameraConfig,
    period: Duration,
    stream: Mutex<Stream>,
    wake: Condvar,
}

impl fmt::Debug for Uvc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Uvc").field("config", &self.config).finish_non_exhaustive()
    }
}

impl Uvc {
    fn stream(&self) -> MutexGuard<'_, Stream> {
        self.stream.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Only wake the link for a waiting read. Once a frame starts the connection thread can
    /// drain it at full bulk speed. Neither thread ever holds the stream lock over socket I/O.
    fn pace(device: VirtualDevice<Self>) {
        let dev = device.device();
        let mut s = dev.stream();
        while !s.shutdown {
            if !s.waiting || !s.has_frame() {
                s = dev.wake.wait(s).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            let delay =
                s.deadline(dev.period).map_or(Duration::ZERO, |due| due.saturating_duration_since(Instant::now()));
            if delay.is_zero() {
                s.waiting = false;
                drop(s);
                device.notify_in(EP_IN);
            } else if s.last_fresh && !s.ready {
                // A new image can move the deadline earlier: let the producer wake us.
                s = dev.wake.wait_timeout(s, delay).unwrap_or_else(PoisonError::into_inner).0;
                continue;
            } else {
                // Unlike a condvar timeout, sleep uses the high-resolution timer on Windows.
                drop(s);
                thread::sleep(delay.min(Duration::from_millis(20)));
            }
            s = dev.stream();
        }
    }
}

struct Producer {
    device: VirtualDevice<Uvc>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for Producer {
    fn drop(&mut self) {
        let dev = self.device.device();
        {
            let mut s = dev.stream();
            s.shutdown = true;
            s.clear();
        }
        dev.wake.notify_one();
        // In particular, no camera worker can outlive the library when used through the C ABI.
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// A virtual USB camera. Clones share a single stream. Keep a handle for as long as you feed it.
///
/// ```no_run
/// use airhand_dock::{Camera, CameraConfig, Dock, VideoFormat};
///
/// let camera = Camera::with_config(CameraConfig::default()
///     .format(VideoFormat::Nv12).product("Airhand Screen").serial("SCREEN1"))?;
/// let _plugged = Dock::new()?.plug(&camera)?;
/// let mut frame = vec![128; camera.config().max_frame_bytes()];
/// camera.swap_frame(&mut frame)?; // next time, reuse the buffer returned in `frame`
/// # Ok::<(), airhand_dock::Error>(())
/// ```
#[derive(Clone)]
pub struct Camera {
    producer: Arc<Producer>,
}

impl Camera {
    /// The default 720p30 MJPEG camera.
    pub fn new() -> Self {
        Self::with_config(CameraConfig::default()).expect("could not create the default camera")
    }

    pub fn with_config(config: CameraConfig) -> Result<Self> {
        config.validate()?;
        let device = VirtualDevice::new(Uvc {
            info: config.descriptors()?,
            period: Duration::from_secs(1) / config.fps,
            config,
            stream: Mutex::default(),
            wake: Condvar::new(),
        });
        let link = device.clone();
        let worker =
            thread::Builder::new().name("ahd-camera".into()).stack_size(256 * 1024).spawn(move || Uvc::pace(link))?;
        Ok(Self { producer: Arc::new(Producer { device, worker: Some(worker) }) })
    }

    pub fn config(&self) -> &CameraConfig {
        &self.device().device().config
    }

    /// Publishes one complete frame, copying it into a reusable buffer. Never waits for USB I/O.
    pub fn write(&self, frame: &[u8]) -> Result<()> {
        self.config().check_frame(frame)?;
        self.publish(|next| {
            next.clear();
            next.extend_from_slice(frame);
        });
        Ok(())
    }

    /// Like [`write`](Self::write), but transfers ownership without copying the pixels. On success
    /// `frame` receives a reusable buffer (possibly empty); on error it is untouched.
    pub fn swap_frame(&self, frame: &mut Vec<u8>) -> Result<()> {
        self.config().check_frame(frame)?;
        self.publish(|next| std::mem::swap(next, frame));
        Ok(())
    }

    fn publish(&self, put: impl FnOnce(&mut Vec<u8>)) {
        let dev = self.device().device();
        let mut s = dev.stream();
        put(&mut s.next);
        s.ready = true;
        if s.waiting {
            dev.wake.notify_one();
        }
    }

    /// Forget captured frames. No more video until the next write. This cannot erase a frame
    /// already delivered to a viewer; unplug on session end.
    pub fn clear(&self) {
        self.device().device().stream().clear();
    }

    /// Whether the host has been requesting video, not merely enumerating the camera.
    pub fn is_streaming(&self) -> bool {
        let dev = self.device().device();
        let s = dev.stream();
        (s.waiting && self.device().has_pending_in())
            || s.last_read.is_some_and(|t| t.elapsed() < (dev.period * 3).max(Duration::from_millis(250)))
    }

    pub fn is_connected(&self) -> bool {
        self.device().is_connected()
    }

    pub fn device(&self) -> &VirtualDevice<Uvc> {
        &self.producer.device
    }
}

impl Default for Camera {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Camera {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Camera").field("device", self.device()).finish()
    }
}

impl Pluggable for Camera {
    fn as_any_device(&self) -> AnyDevice {
        self.device().as_any_device()
    }
}
