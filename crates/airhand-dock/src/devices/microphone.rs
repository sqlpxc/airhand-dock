//! USB microphone (USB Audio Class 1.0).
//!
//! Every OS binds its built-in class driver (Windows `usbaudio.sys`, Linux `snd-usb-audio`), so the
//! microphone is a recording device for any program, named after its product string ("Microphone
//! (Airhand Microphone)" on Windows). The program writes PCM into it ([`Microphone::write`]); the
//! host reads it as a real microphone's isochronous stream.
//!
//! The descriptors follow the simplest real USB microphones, which every class driver handles:
//! a full-speed device with an AudioControl interface (input terminal "microphone", a feature unit
//! with mute and volume, a USB streaming output terminal) and an AudioStreaming interface whose
//! alternate setting 1 streams 16-bit PCM at one sample rate on isochronous IN endpoint 0x81. The
//! endpoint is synchronous: each 1 ms frame carries exactly the frame's share of samples, the link's
//! frame clock being the sample clock.
//!
//! # Buffering
//!
//! Written samples wait in a queue that empties in real time, `sample_rate` frames per second,
//! whether or not the host reads: while a program records, into its packets; while none does, into
//! nothing, as a real microphone's sound is lost when nobody records. So the latency is what the
//! writer keeps queued ([`Microphone::queued`]), at any moment a recording starts. When the queue
//! runs dry the host gets silence; when it is full, writes are cut short.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::error::{Error, ErrorKind, Result};
use crate::usb::{
    AnyDevice, ControlOutcome, DeviceInfo, LinkEvent, Pluggable, Recipient, RequestKind, SetupPacket, Speed, UsbDevice,
    VirtualDevice,
};

const EP_IN: u8 = 0x81;
const AUDIO_CONTROL: u8 = 0;
const AUDIO_STREAMING: u8 = 1;
const INPUT_TERMINAL: u8 = 1;
const FEATURE_UNIT: u8 = 2;
const OUTPUT_TERMINAL: u8 = 3;

/// UAC1 class requests (`bRequest`).
mod uac {
    pub const SET_CUR: u8 = 0x01;
    pub const GET_CUR: u8 = 0x81;
    pub const GET_MIN: u8 = 0x82;
    pub const GET_MAX: u8 = 0x83;
    pub const GET_RES: u8 = 0x84;
    /// Feature unit control selectors.
    pub const MUTE: u8 = 0x01;
    pub const VOLUME: u8 = 0x02;
    /// Endpoint control selector.
    pub const SAMPLING_FREQ: u8 = 0x01;
}

/// Volume range of the feature unit, in 1/256 dB: -48 dB to 0 dB in 1 dB steps.
const VOLUME_MIN: i16 = -48 * 256;
const VOLUME_MAX: i16 = 0;
const VOLUME_RES: i16 = 256;
/// "Minus infinity" in UAC1: silence.
const VOLUME_SILENCE: i16 = i16::MIN;

/// While the host streams, packets drain the queue. If none came for this long the host stopped
/// reading without saying so, and the queue drains by the clock again.
const STREAM_STALL: Duration = Duration::from_millis(100);

/// How a [`Microphone`] is set up. `Default`: 48 kHz mono, 200 ms of buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct MicrophoneConfig {
    /// Samples per second, 8000-96000; the microphone offers only this rate. Default 48000.
    pub sample_rate: u32,
    /// 1 (mono) or 2 (stereo). Default 1.
    pub channels: u8,
    /// How much audio the queue holds, 10 ms to 10 s. Default 200 ms.
    pub buffer: Duration,
    /// USB vendor and product id. Class drivers bind by class, so these only identify the device.
    /// Default 1D6B:0101, the id of Linux's USB audio gadget, the same kind of software device.
    pub vendor_id: u16,
    pub product_id: u16,
    pub manufacturer: String,
    /// The product name, which OSes show for the recording device. Default "Virtual Microphone".
    pub product: String,
    /// USB serial number (1-126 ASCII letters and digits), or none. With one, Windows recognizes
    /// the microphone wherever it is plugged, so programs and the default device setting find it
    /// again after it was unplugged; microphones plugged at the same time need different serials.
    pub serial: Option<String>,
}

impl Default for MicrophoneConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 1,
            buffer: Duration::from_millis(200),
            vendor_id: 0x1D6B,
            product_id: 0x0101,
            manufacturer: "airhand-dock".into(),
            product: "Virtual Microphone".into(),
            serial: None,
        }
    }
}

impl MicrophoneConfig {
    pub fn sample_rate(mut self, rate: u32) -> Self {
        self.sample_rate = rate;
        self
    }

    pub fn channels(mut self, channels: u8) -> Self {
        self.channels = channels;
        self
    }

    pub fn buffer(mut self, buffer: Duration) -> Self {
        self.buffer = buffer;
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

    fn validate(&self) -> Result<()> {
        let bad = |what: &str| Err(Error::new(ErrorKind::InvalidArgument, format!("microphone: {what}")));
        if !(8_000..=96_000).contains(&self.sample_rate) {
            return bad("the sample rate must be 8000-96000 Hz");
        }
        if !(1..=2).contains(&self.channels) {
            return bad("1 or 2 channels");
        }
        if !(Duration::from_millis(10)..=Duration::from_secs(10)).contains(&self.buffer) {
            return bad("the buffer must hold 10 ms to 10 s");
        }
        if self.manufacturer.is_empty() || self.product.is_empty() {
            return bad("the manufacturer and product names must not be empty");
        }
        let serial_ok = |s: &str| !s.is_empty() && s.len() <= 126 && s.bytes().all(|b| b.is_ascii_alphanumeric());
        if !self.serial.as_deref().is_none_or(serial_ok) {
            return bad("the serial must be 1-126 ASCII letters and digits");
        }
        Ok(())
    }

    /// Bytes of one frame (a sample of every channel).
    fn frame_bytes(&self) -> usize {
        usize::from(self.channels) * 2
    }

    /// The largest packet: one 1 ms frame's worth of samples, rounded up.
    fn max_packet(&self) -> u16 {
        (self.sample_rate.div_ceil(1000) as usize * self.frame_bytes()) as u16
    }

    fn descriptors(&self) -> ([u8; 18], Vec<u8>) {
        let [vid_lo, vid_hi] = self.vendor_id.to_le_bytes();
        let [pid_lo, pid_hi] = self.product_id.to_le_bytes();
        #[rustfmt::skip]
        let device = [
            18,
            0x01, // DEVICE
            0x00,
            0x02, // bcdUSB 2.00
            0x00,
            0x00,
            0x00, // class per interface
            64,   // bMaxPacketSize0
            vid_lo,
            vid_hi,
            pid_lo,
            pid_hi,
            0x00,
            0x01, // bcdDevice 1.00
            1,
            2,
            u8::from(self.serial.is_some()) * 3, // iManufacturer, iProduct, iSerialNumber
            1,                                   // bNumConfigurations
        ];

        let ch = self.channels;
        // Left and right, or mono without a position (Windows makes that front center).
        let channel_config: u16 = if ch == 2 { 0x0003 } else { 0x0000 };
        let [cc_lo, cc_hi] = channel_config.to_le_bytes();
        let [rate0, rate1, rate2, _] = self.sample_rate.to_le_bytes();
        let [mps_lo, mps_hi] = self.max_packet().to_le_bytes();

        // Class-specific AudioControl descriptors, after the header.
        #[rustfmt::skip]
        let mut units = vec![
            // Input terminal: microphone
            12, 0x24, 0x02, INPUT_TERMINAL, 0x01, 0x02, 0, ch, cc_lo, cc_hi, 0, 0,
        ];
        // Feature unit: mute and volume on the master channel, nothing per channel.
        units.extend_from_slice(&[7 + ch + 1, 0x24, 0x06, FEATURE_UNIT, INPUT_TERMINAL, 1, 0x03]);
        units.extend(std::iter::repeat_n(0x00, usize::from(ch)));
        units.push(0); // iFeature
        // Output terminal: USB streaming
        units.extend_from_slice(&[9, 0x24, 0x03, OUTPUT_TERMINAL, 0x01, 0x01, 0, FEATURE_UNIT, 0]);
        let [ac_lo, ac_hi] = (9 + units.len() as u16).to_le_bytes();

        #[rustfmt::skip]
        let mut config = vec![
            // Configuration (total length patched below): 2 interfaces, bus powered, 100 mA
            9, 0x02, 0, 0, 2, 1, 0, 0x80, 50,
            // Interface 0: AudioControl
            9, 0x04, AUDIO_CONTROL, 0, 0, 0x01, 0x01, 0x00, 0,
            // AC header: UAC 1.00, one streaming interface (1)
            9, 0x24, 0x01, 0x00, 0x01, ac_lo, ac_hi, 1, AUDIO_STREAMING,
        ];
        config.extend_from_slice(&units);
        #[rustfmt::skip]
        config.extend_from_slice(&[
            // Interface 1, alternate 0: no bandwidth
            9, 0x04, AUDIO_STREAMING, 0, 0, 0x01, 0x02, 0x00, 0,
            // Interface 1, alternate 1: streaming
            9, 0x04, AUDIO_STREAMING, 1, 1, 0x01, 0x02, 0x00, 0,
            // AS general: from the output terminal, 1 frame of delay, PCM
            7, 0x24, 0x01, OUTPUT_TERMINAL, 1, 0x01, 0x00,
            // Format type I: channels, 2-byte subframes, 16 bits, one discrete rate
            11, 0x24, 0x02, 0x01, ch, 2, 16, 1, rate0, rate1, rate2,
            // Endpoint 0x81: isochronous, synchronous, one packet per frame
            9, 0x05, EP_IN, 0x0D, mps_lo, mps_hi, 1, 0, 0,
            // Class-specific endpoint: no sampling frequency or pitch control
            7, 0x25, 0x01, 0x00, 0, 0, 0,
        ]);
        let [total_lo, total_hi] = (config.len() as u16).to_le_bytes();
        config[2] = total_lo;
        config[3] = total_hi;
        (device, config)
    }
}

/// The host's settings of the microphone's feature unit (Windows: "Levels" in the device's
/// properties). Already applied to what the host receives.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MicrophoneControls {
    pub muted: bool,
    /// Gain in dB, -48 to 0 (`f32::NEG_INFINITY`: silenced).
    pub volume_db: f32,
}

struct Stream {
    /// Interleaved samples waiting for the host.
    queue: VecDeque<i16>,
    /// Most samples the queue holds.
    capacity: usize,
    /// The host selected the streaming alternate setting.
    streaming: bool,
    /// When the host last took a packet.
    last_packet: Instant,
    /// The queue has been drained up to here: by the clock while the host takes no packets, by
    /// packets (this is then when the last one was taken) while it does.
    drained_to: Instant,
    /// Frame of the last packet sent in this stream.
    last_frame: Option<u64>,
    muted: bool,
    volume: i16,
    /// Linear gain of `muted` and `volume`.
    gain: f32,
}

impl Stream {
    fn new(capacity: usize) -> Self {
        let now = Instant::now();
        Self {
            queue: VecDeque::with_capacity(capacity),
            capacity,
            streaming: false,
            last_packet: now,
            drained_to: now,
            last_frame: None,
            muted: false,
            volume: 0,
            gain: 1.0,
        }
    }

    fn set_controls(&mut self, muted: bool, volume: i16) {
        self.muted = muted;
        self.volume = volume;
        self.gain = if muted || volume == VOLUME_SILENCE { 0.0 } else { 10f32.powf(f32::from(volume) / 256.0 / 20.0) };
    }

    /// Whether the host is taking packets right now.
    fn live(&self, now: Instant) -> bool {
        self.streaming && now.saturating_duration_since(self.last_packet) < STREAM_STALL
    }

    /// Drops what the clock has consumed since `drained_to` while nobody took packets. A host that
    /// stopped taking packets without a word stopped at its last one, so the clock takes over from
    /// there, not from when that was noticed.
    fn settle(&mut self, now: Instant, rate: u32, channels: usize) {
        if self.live(now) {
            return;
        }
        let elapsed = now.saturating_duration_since(self.drained_to);
        let frames = (elapsed.as_nanos() * u128::from(rate) / 1_000_000_000) as u64;
        if frames == 0 {
            return;
        }
        // Advance by exactly those frames, so fractions of a frame carry over.
        self.drained_to += Duration::from_nanos((u128::from(frames) * 1_000_000_000 / u128::from(rate)) as u64);
        let samples = (frames as usize).saturating_mul(channels).min(self.queue.len());
        self.queue.drain(..samples);
    }

    /// Starts or stops streaming (alternate setting 1 or not, connection events).
    fn set_streaming(&mut self, on: bool, rate: u32, channels: usize) {
        let now = Instant::now();
        self.settle(now, rate, channels);
        self.streaming = on;
        self.last_packet = now;
        self.drained_to = now;
        self.last_frame = None;
    }
}

/// The device behind [`Microphone`].
pub struct Mic {
    info: DeviceInfo,
    config: MicrophoneConfig,
    channels: usize,
    stream: Mutex<Stream>,
}

impl fmt::Debug for Mic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mic")
            .field("sample_rate", &self.config.sample_rate)
            .field("channels", &self.config.channels)
            .finish_non_exhaustive()
    }
}

/// Samples of frames `from..to` (1 ms frames) at `rate`: fractional rates (44.1 kHz) spread
/// evenly, 44 or 45 per frame.
fn frames_between(rate: u32, from: u64, to: u64) -> u64 {
    let at = |frame: u64| (u128::from(frame) * u128::from(rate) / 1000) as u64;
    at(to) - at(from)
}

impl Mic {
    fn new(config: MicrophoneConfig) -> Result<Self> {
        config.validate()?;
        let (device, descriptor) = config.descriptors();
        let mut info = DeviceInfo::new(Speed::Full, device, descriptor)?
            .with_string(1, &config.manufacturer)
            .with_string(2, &config.product);
        if let Some(serial) = &config.serial {
            info = info.with_string(3, serial);
        }
        let channels = usize::from(config.channels);
        let frames = (config.buffer.as_nanos() * u128::from(config.sample_rate) / 1_000_000_000) as usize;
        Ok(Self { info, channels, stream: Mutex::new(Stream::new(frames.max(1) * channels)), config })
    }

    fn stream(&self) -> MutexGuard<'_, Stream> {
        self.stream.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A request to the feature unit: (outcome).
    fn feature_unit(&self, setup: &SetupPacket, data: &[u8], reply: &mut [u8]) -> ControlOutcome {
        let (selector, channel) = (setup.value_high(), setup.value_low());
        if channel != 0 {
            return ControlOutcome::Stall;
        }
        let mut s = self.stream();
        let put = |reply: &mut [u8], bytes: &[u8]| {
            let n = bytes.len().min(reply.len());
            reply[..n].copy_from_slice(&bytes[..n]);
            ControlOutcome::Data(n)
        };
        match (selector, setup.request) {
            (uac::MUTE, uac::GET_CUR) => put(reply, &[u8::from(s.muted)]),
            (uac::MUTE, uac::SET_CUR) => match data.first() {
                Some(&m) => {
                    let volume = s.volume;
                    s.set_controls(m != 0, volume);
                    ControlOutcome::Ack
                }
                None => ControlOutcome::Stall,
            },
            (uac::VOLUME, uac::GET_CUR) => put(reply, &s.volume.to_le_bytes()),
            (uac::VOLUME, uac::GET_MIN) => put(reply, &VOLUME_MIN.to_le_bytes()),
            (uac::VOLUME, uac::GET_MAX) => put(reply, &VOLUME_MAX.to_le_bytes()),
            (uac::VOLUME, uac::GET_RES) => put(reply, &VOLUME_RES.to_le_bytes()),
            (uac::VOLUME, uac::SET_CUR) => match data {
                [lo, hi, ..] => {
                    let v = i16::from_le_bytes([*lo, *hi]);
                    let v = if v == VOLUME_SILENCE { v } else { v.clamp(VOLUME_MIN, VOLUME_MAX) };
                    let muted = s.muted;
                    s.set_controls(muted, v);
                    ControlOutcome::Ack
                }
                _ => ControlOutcome::Stall,
            },
            _ => ControlOutcome::Stall,
        }
    }

    /// A request to the streaming endpoint: only its (fixed) sampling frequency.
    fn endpoint(&self, setup: &SetupPacket, reply: &mut [u8]) -> ControlOutcome {
        if setup.value_high() != uac::SAMPLING_FREQ {
            return ControlOutcome::Stall;
        }
        match setup.request {
            // The one rate there is; hosts that set it anyway set that one.
            uac::SET_CUR => ControlOutcome::Ack,
            uac::GET_CUR => {
                let rate = self.config.sample_rate.to_le_bytes();
                let n = reply.len().min(3);
                reply[..n].copy_from_slice(&rate[..n]);
                ControlOutcome::Data(n)
            }
            _ => ControlOutcome::Stall,
        }
    }
}

impl UsbDevice for Mic {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn control(&self, setup: &SetupPacket, data: &[u8], reply: &mut [u8]) -> ControlOutcome {
        if setup.kind() != RequestKind::Class {
            return ControlOutcome::NotHandled;
        }
        let [target, entity] = setup.index.to_le_bytes();
        match setup.recipient() {
            Recipient::Interface if target == AUDIO_CONTROL && entity == FEATURE_UNIT => {
                self.feature_unit(setup, data, reply)
            }
            Recipient::Endpoint if target == EP_IN => self.endpoint(setup, reply),
            _ => ControlOutcome::Stall,
        }
    }

    fn iso_in(&self, endpoint: u8, frame: u64, buf: &mut [u8]) -> usize {
        if endpoint != EP_IN {
            return 0;
        }
        let rate = self.config.sample_rate;
        let mut s = self.stream();
        // Frames the host skipped: their sound is gone, as on a real bus.
        if let Some(last) = s.last_frame.filter(|&last| frame > last + 1) {
            let lost = (frames_between(rate, last + 1, frame) as usize).saturating_mul(self.channels);
            let n = lost.min(s.queue.len());
            s.queue.drain(..n);
        }
        s.last_frame = Some(frame);
        let now = Instant::now();
        s.last_packet = now;
        s.drained_to = now;
        let frames = (frames_between(rate, frame, frame + 1) as usize).min(buf.len() / self.config.frame_bytes());
        let samples = frames * self.channels;
        let gain = s.gain;
        let available = samples.min(s.queue.len());
        for (i, out) in buf[..samples * 2].chunks_exact_mut(2).enumerate() {
            let v = if i < available {
                let v = s.queue.pop_front().unwrap_or(0);
                if gain == 1.0 { v } else { (f32::from(v) * gain).round().clamp(-32768.0, 32767.0) as i16 }
            } else {
                0
            };
            out.copy_from_slice(&v.to_le_bytes());
        }
        if available < samples {
            log::trace!("microphone ran dry: {} of {samples} samples were silence", samples - available);
        }
        samples * 2
    }

    fn on_link(&self, event: LinkEvent) {
        let rate = self.config.sample_rate;
        match event {
            LinkEvent::AlternateSetting { interface: AUDIO_STREAMING, alternate } => {
                self.stream().set_streaming(alternate == 1, rate, self.channels)
            }
            LinkEvent::Connected | LinkEvent::Configured(_) | LinkEvent::Reset | LinkEvent::Disconnected => {
                self.stream().set_streaming(false, rate, self.channels)
            }
            _ => {}
        }
    }
}

/// A virtual USB microphone. Cheap to clone; clones feed the same microphone.
///
/// ```no_run
/// use airhand_dock::{Dock, Microphone, MicrophoneConfig};
///
/// let dock = Dock::new()?;
/// let mic = Microphone::with_config(MicrophoneConfig::default().product("My Microphone"))?;
/// let _plugged = dock.plug(&mic)?; // unplugged again when dropped
/// let tone: Vec<i16> = (0..960).map(|i| ((i as f32 * 0.13).sin() * 8000.0) as i16).collect();
/// mic.write(&tone); // 20 ms at 48 kHz mono; keep it topped up from your audio source
/// # Ok::<(), airhand_dock::Error>(())
/// ```
#[derive(Clone)]
pub struct Microphone {
    device: VirtualDevice<Mic>,
}

impl Microphone {
    /// A 48 kHz mono microphone with the default names and no serial number.
    pub fn new() -> Self {
        Self::with_config(MicrophoneConfig::default()).expect("the default configuration is valid")
    }

    pub fn with_config(config: MicrophoneConfig) -> Result<Self> {
        Ok(Self { device: VirtualDevice::new(Mic::new(config)?) })
    }

    pub fn config(&self) -> &MicrophoneConfig {
        &self.device.device().config
    }

    /// Queues interleaved 16-bit samples (whole frames; a partial frame at the end is ignored).
    /// Returns how many frames were taken: fewer than given when the queue is full.
    pub fn write(&self, samples: &[i16]) -> usize {
        self.push(samples.len(), |out, i| out.push_back(samples[i]))
    }

    /// Like [`write`](Self::write), with samples from -1.0 to 1.0 (clipped beyond).
    pub fn write_f32(&self, samples: &[f32]) -> usize {
        self.push(samples.len(), |out, i| out.push_back((samples[i].clamp(-1.0, 1.0) * 32767.0).round() as i16))
    }

    fn push(&self, len: usize, mut put: impl FnMut(&mut VecDeque<i16>, usize)) -> usize {
        let dev = self.device.device();
        let mut s = dev.stream();
        s.settle(Instant::now(), dev.config.sample_rate, dev.channels);
        let room = (s.capacity - s.queue.len()) / dev.channels;
        let frames = (len / dev.channels).min(room);
        for i in 0..frames * dev.channels {
            put(&mut s.queue, i);
        }
        frames
    }

    /// Frames waiting in the queue (it empties in real time, see the module documentation).
    pub fn queued(&self) -> usize {
        let dev = self.device.device();
        let mut s = dev.stream();
        s.settle(Instant::now(), dev.config.sample_rate, dev.channels);
        s.queue.len() / dev.channels
    }

    /// Frames the queue holds at most.
    pub fn capacity(&self) -> usize {
        let dev = self.device.device();
        dev.stream().capacity / dev.channels
    }

    /// Drops everything queued.
    pub fn clear(&self) {
        self.device.device().stream().queue.clear();
    }

    /// Whether the host is reading the microphone right now (a program is recording from it).
    pub fn is_streaming(&self) -> bool {
        self.device.device().stream().live(Instant::now())
    }

    /// Mute and volume as the host set them.
    pub fn controls(&self) -> MicrophoneControls {
        let s = self.device.device().stream();
        MicrophoneControls {
            muted: s.muted,
            volume_db: if s.volume == VOLUME_SILENCE { f32::NEG_INFINITY } else { f32::from(s.volume) / 256.0 },
        }
    }

    /// Whether a host has imported the microphone.
    pub fn is_connected(&self) -> bool {
        self.device.is_connected()
    }

    /// The generic device, for code that works with any [`UsbDevice`].
    pub fn device(&self) -> &VirtualDevice<Mic> {
        &self.device
    }
}

impl Default for Microphone {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Microphone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let c = self.config();
        f.debug_struct("Microphone")
            .field("product", &c.product)
            .field("sample_rate", &c.sample_rate)
            .field("channels", &c.channels)
            .field("connected", &self.is_connected())
            .field("queued", &self.queued())
            .finish()
    }
}

impl Pluggable for Microphone {
    fn as_any_device(&self) -> AnyDevice {
        self.device.as_any_device()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usb::EndpointKind;

    fn packet(dev: &Mic, frame: u64) -> Vec<i16> {
        let mut buf = [0u8; 400];
        let n = dev.iso_in(EP_IN, frame, &mut buf);
        buf[..n].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect()
    }

    #[test]
    fn descriptors_describe_a_uac1_microphone() {
        let mic = Microphone::with_config(MicrophoneConfig::default().serial("AH1").product("Test Mic")).unwrap();
        let info = mic.device().device().info();
        assert_eq!((info.vendor_id(), info.product_id(), info.class()), (0x1D6B, 0x0101, (0, 0, 0)));
        assert_eq!((info.num_interfaces(), info.speed()), (2, Speed::Full));
        assert_eq!(info.interface_classes().collect::<Vec<_>>(), [(1, 1, 0), (1, 2, 0)]);
        assert!(info.has_alternate(1, 0) && info.has_alternate(1, 1) && !info.has_alternate(0, 1));
        let ep = info.endpoint(EP_IN).unwrap();
        assert_eq!((ep.kind, ep.max_packet_size, ep.interval, ep.interface), (EndpointKind::Isochronous, 96, 1, 1));
        assert!(info.has_isochronous());
        let config = info.config_descriptor();
        assert_eq!(config.len(), 109);
        // The AC header's wTotalLength covers header, input terminal, feature unit, output terminal.
        assert_eq!(&config[18..27], &[9, 0x24, 0x01, 0x00, 0x01, 39, 0, 1, 1]);
        // 48 kHz in the format type descriptor.
        assert!(config.windows(4).any(|w| w == [1, 0x80, 0xBB, 0x00]));
        assert_eq!(info.device_descriptor()[16], 3);
        assert_eq!(info.string(2).unwrap()[2..4], [b'T', 0]);

        let stereo = Microphone::with_config(MicrophoneConfig::default().channels(2).sample_rate(44_100)).unwrap();
        let info = stereo.device().device().info();
        assert_eq!(info.endpoint(EP_IN).unwrap().max_packet_size, 180);
        assert_eq!(info.config_descriptor().len(), 110);
        assert_eq!(info.device_descriptor()[16], 0, "no serial unless asked");
    }

    #[test]
    fn rejects_bad_configurations() {
        let c = MicrophoneConfig::default;
        for bad in [
            c().sample_rate(4_000),
            c().channels(3),
            c().buffer(Duration::from_millis(1)),
            c().serial("not ok!"),
            c().product(""),
        ] {
            assert_eq!(Microphone::with_config(bad).unwrap_err().kind(), ErrorKind::InvalidArgument);
        }
    }

    #[test]
    fn packets_carry_a_frame_of_samples_and_silence_when_dry() {
        let mic = Microphone::new();
        let dev = mic.device().device();
        dev.on_link(LinkEvent::AlternateSetting { interface: AUDIO_STREAMING, alternate: 1 });
        let samples: Vec<i16> = (1..=100).collect();
        assert_eq!(mic.write(&samples), 100);
        assert_eq!(packet(dev, 0), (1..=48).collect::<Vec<_>>());
        assert_eq!(packet(dev, 1), (49..=96).collect::<Vec<_>>());
        let last = packet(dev, 2);
        assert_eq!((&last[..4], last[4..].iter().all(|&v| v == 0)), (&[97, 98, 99, 100][..], true));
        assert_eq!(last.len(), 48, "a dry queue still sends a full packet of silence");
        assert!(mic.is_streaming());

        // A skipped frame loses its samples.
        mic.write(&(0..200).collect::<Vec<_>>());
        packet(dev, 3);
        assert_eq!(packet(dev, 5)[0], 96, "frame 4 (samples 48-95) was skipped");
    }

    #[test]
    fn fractional_rates_spread_samples_over_frames() {
        assert_eq!(
            (0..10).map(|f| frames_between(44_100, f, f + 1)).collect::<Vec<_>>(),
            [44, 44, 44, 44, 44, 44, 44, 44, 44, 45]
        );
        assert_eq!(frames_between(44_100, 0, 1000), 44_100);
        let mic = Microphone::with_config(MicrophoneConfig::default().sample_rate(44_100).channels(2)).unwrap();
        let dev = mic.device().device();
        assert_eq!(packet(dev, 9).len(), 90, "45 stereo frames");
    }

    #[test]
    fn the_queue_drains_in_real_time_while_nobody_records() {
        let mic = Microphone::with_config(MicrophoneConfig::default().sample_rate(8_000)).unwrap();
        assert_eq!(mic.capacity(), 1600);
        assert_eq!(mic.write(&[1; 2000]), 1600, "cut short when full");
        std::thread::sleep(Duration::from_millis(50));
        let left = mic.queued();
        assert!((1100..1600).contains(&left), "{left} frames left after 50 ms");
        // While the host streams, only its packets take samples.
        let dev = mic.device().device();
        dev.on_link(LinkEvent::AlternateSetting { interface: AUDIO_STREAMING, alternate: 1 });
        let before = mic.queued();
        std::thread::sleep(Duration::from_millis(30));
        packet(dev, 0);
        assert_eq!(mic.queued(), before - 8);
        // A host that stops taking packets without a word: the clock takes over again.
        std::thread::sleep(STREAM_STALL + Duration::from_millis(30));
        assert!(mic.queued() < before - 8 - 500);
        mic.clear();
        assert_eq!(mic.queued(), 0);
    }

    #[test]
    fn a_host_that_stops_reading_lets_the_clock_drain_from_its_last_packet() {
        let config = MicrophoneConfig::default().sample_rate(8_000).buffer(Duration::from_secs(2));
        let mic = Microphone::with_config(config).unwrap();
        let dev = mic.device().device();
        dev.on_link(LinkEvent::AlternateSetting { interface: AUDIO_STREAMING, alternate: 1 });
        assert_eq!(mic.write(&[1; 16_000]), 16_000);
        packet(dev, 0);
        let last_packet = Instant::now();
        std::thread::sleep(STREAM_STALL / 2);
        assert_eq!(mic.queued(), 16_000 - 8, "still streaming: only packets take samples");
        std::thread::sleep(STREAM_STALL);
        // Everything since the last packet, not just since the stall was noticed (8 frames per ms).
        let drained = 16_000 - 8 - mic.queued();
        let most = (last_packet.elapsed().as_millis() as usize + 1) * 8;
        assert!((1_200..=most).contains(&drained), "{drained} frames drained, at most {most}");
    }

    #[test]
    fn the_feature_unit_controls_mute_and_volume() {
        let mic = Microphone::new();
        let dev = mic.device().device();
        let request = |rt: u8, req: u8, cs: u8, data: &[u8], len: u16| {
            let setup =
                SetupPacket { request_type: rt, request: req, value: u16::from(cs) << 8, index: 0x0200, length: len };
            let mut reply = vec![0u8; usize::from(len)];
            let outcome = dev.control(&setup, data, &mut reply);
            (outcome, reply)
        };
        assert_eq!(request(0xA1, uac::GET_MIN, uac::VOLUME, &[], 2), (ControlOutcome::Data(2), vec![0x00, 0xD0]));
        assert_eq!(request(0xA1, uac::GET_MAX, uac::VOLUME, &[], 2), (ControlOutcome::Data(2), vec![0, 0]));
        assert_eq!(request(0xA1, uac::GET_RES, uac::VOLUME, &[], 2), (ControlOutcome::Data(2), vec![0, 1]));
        assert_eq!(request(0x21, uac::SET_CUR, uac::VOLUME, &(-6i16 * 256).to_le_bytes(), 2).0, ControlOutcome::Ack);
        assert_eq!(request(0xA1, uac::GET_CUR, uac::VOLUME, &[], 2).1, (-6i16 * 256).to_le_bytes());
        assert_eq!(mic.controls(), MicrophoneControls { muted: false, volume_db: -6.0 });
        dev.on_link(LinkEvent::AlternateSetting { interface: AUDIO_STREAMING, alternate: 1 });
        mic.write(&[10_000; 48]);
        assert_eq!(packet(dev, 0)[0], 5012, "-6 dB");
        assert_eq!(request(0x21, uac::SET_CUR, uac::MUTE, &[1], 1).0, ControlOutcome::Ack);
        assert_eq!(request(0xA1, uac::GET_CUR, uac::MUTE, &[], 1).1, [1]);
        mic.write(&[10_000; 48]);
        assert!(packet(dev, 1).iter().all(|&v| v == 0), "muted");
        assert_eq!(request(0xA1, uac::GET_MIN, uac::MUTE, &[], 1).0, ControlOutcome::Stall);
        // Other entities, channels and the endpoint's one sampling rate.
        let other = SetupPacket { request_type: 0xA1, request: uac::GET_CUR, value: 0x0201, index: 0x0200, length: 2 };
        assert_eq!(dev.control(&other, &[], &mut [0; 2]), ControlOutcome::Stall);
        let freq = SetupPacket { request_type: 0xA2, request: uac::GET_CUR, value: 0x0100, index: 0x0081, length: 3 };
        let mut reply = [0u8; 3];
        assert_eq!(dev.control(&freq, &[], &mut reply), ControlOutcome::Data(3));
        assert_eq!(reply, [0x80, 0xBB, 0x00]);
        let standard = SetupPacket { request_type: 0x80, request: 6, value: 0x0100, index: 0, length: 18 };
        assert_eq!(dev.control(&standard, &[], &mut [0; 18]), ControlOutcome::NotHandled);
    }
}
