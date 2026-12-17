//! USB Video Class 1.1 descriptors and class requests. Bulk video uses alternate setting zero:
//! the host negotiates the single mode with PROBE, selects it with COMMIT, then submits reads.

use std::time::Instant;

use super::{CameraConfig, EP_IN, PAYLOAD, Uvc, VideoFormat};
use crate::error::Result;
use crate::usb::{ControlOutcome, DeviceInfo, LinkEvent, SetupPacket, Speed, UsbDevice, request};

const VC: u8 = 0;
const VS: u8 = 1;
const CLOCK: u32 = 48_000_000;
const PROBE: u16 = 0x0100;
const COMMIT: u16 = 0x0200;
const CONTROL_LEN: usize = 34;

impl CameraConfig {
    /// Frame interval in units of 100 ns.
    fn interval(&self) -> u32 {
        10_000_000 / self.fps
    }

    pub(super) fn descriptors(&self) -> Result<DeviceInfo> {
        let [vl, vh] = self.vendor_id.to_le_bytes();
        let [pl, ph] = self.product_id.to_le_bytes();
        let serial = if self.serial.is_some() { 3 } else { 0 };
        // Miscellaneous class, common subclass, IAD protocol: VC and VS form one function.
        let device = [18, 1, 0, 2, 0xef, 2, 1, 64, vl, vh, pl, ph, 0, 1, 1, 2, serial, 1];
        let [a, b, c, d] = CLOCK.to_le_bytes();
        #[rustfmt::skip]
        let mut config = vec![
            9, 2, 0, 0, 2, 1, 0, 0x80, 50, // configuration, length patched below
            8, 0x0b, VC, 2, 0x0e, 3, 0, 2, // interface association: Video Interface Collection
            9, 4, VC, 0, 0, 0x0e, 1, 0, 2, // VideoControl, no status endpoint
            13, 0x24, 1, 0x10, 1, 52, 0, a, b, c, d, 1, VS, // VC header, UVC 1.10
            18, 0x24, 2, 1, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, // camera terminal 1
            12, 0x24, 5, 2, 1, 0, 0, 2, 0, 0, 0, 0, // processing unit 2, no controls
            9, 0x24, 3, 3, 1, 1, 0, 2, 0, // USB streaming output terminal 3
            9, 4, VS, 0, 1, 0x0e, 2, 0, 0, // VideoStreaming
        ];
        let vs = config.len();
        config.extend_from_slice(&[14, 0x24, 1, 1, 0, 0, EP_IN, 0, 3, 0, 0, 0, 1, 0]);
        let mjpeg = self.format == VideoFormat::Mjpeg;
        if mjpeg {
            config.extend_from_slice(&[11, 0x24, 6, 1, 1, 0, 1, 0, 0, 0, 0]);
        } else {
            let (fourcc, bits) = if self.format == VideoFormat::Nv12 { (b"NV12", 12) } else { (b"YUY2", 16) };
            config.extend_from_slice(&[27, 0x24, 4, 1, 1]);
            config.extend_from_slice(fourcc);
            config.extend_from_slice(&[0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
            config.extend_from_slice(&[bits, 1, 0, 0, 0, 0]);
        }
        // One frame descriptor with one discrete interval.
        let size = self.max_frame_bytes() as u32;
        let bitrate = size * 8 * self.fps;
        config.extend_from_slice(&[30, 0x24, if mjpeg { 7 } else { 5 }, 1, 0]);
        config.extend_from_slice(&self.width.to_le_bytes());
        config.extend_from_slice(&self.height.to_le_bytes());
        config.extend_from_slice(&if mjpeg { self.fps * 8 } else { bitrate }.to_le_bytes());
        config.extend_from_slice(&bitrate.to_le_bytes());
        config.extend_from_slice(&size.to_le_bytes());
        config.extend_from_slice(&self.interval().to_le_bytes());
        config.push(1);
        config.extend_from_slice(&self.interval().to_le_bytes());
        // BT.709 primaries and transfer; JPEG uses a BT.601 matrix.
        config.extend_from_slice(&[6, 0x24, 0x0d, 1, 1, if mjpeg { 4 } else { 1 }]);
        let vs_len = (config.len() - vs) as u16;
        config[vs + 4..vs + 6].copy_from_slice(&vs_len.to_le_bytes());
        config.extend_from_slice(&[7, 5, EP_IN, 2, 0, 2, 0]); // high-speed bulk IN, 512 bytes
        let total = config.len() as u16;
        config[2..4].copy_from_slice(&total.to_le_bytes());
        let mut info = DeviceInfo::new(Speed::High, device, config)?
            .with_string(1, &self.manufacturer)
            .with_string(2, &self.product);
        if let Some(serial) = &self.serial {
            info = info.with_string(3, serial);
        }
        Ok(info)
    }

    /// The fixed mode is also the minimum, maximum and default. Never use host-provided lengths
    /// or intervals for packetization or allocation.
    fn mode(&self) -> [u8; CONTROL_LEN] {
        let mut mode = [0; CONTROL_LEN];
        mode[..4].copy_from_slice(&[1, 0, 1, 1]); // fixed interval, format 1, frame 1
        mode[4..8].copy_from_slice(&self.interval().to_le_bytes());
        mode[18..22].copy_from_slice(&(self.max_frame_bytes() as u32).to_le_bytes());
        mode[22..26].copy_from_slice(&(PAYLOAD as u32).to_le_bytes());
        mode[26..30].copy_from_slice(&CLOCK.to_le_bytes());
        mode[30..].copy_from_slice(&[3, 1, 1, 1]); // FID and EOF, payload version 1
        mode
    }
}

impl UsbDevice for Uvc {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn control(&self, setup: &SetupPacket, data: &[u8], reply: &mut [u8]) -> ControlOutcome {
        // Windows and Linux signal a bulk stream stop by clearing the endpoint halt feature.
        if setup.request_type == 2
            && setup.request == request::CLEAR_FEATURE
            && setup.index == u16::from(EP_IN)
            && setup.value == 0
        {
            self.stream().stop();
            return ControlOutcome::Ack;
        }
        if !matches!(setup.request_type, 0x21 | 0xa1) {
            return ControlOutcome::NotHandled;
        }
        let mut put = |bytes: &[u8]| {
            let n = reply.len().min(bytes.len());
            reply[..n].copy_from_slice(&bytes[..n]);
            ControlOutcome::Data(n)
        };
        let mut s = self.stream();
        match (setup.index, setup.value, setup.request_type, setup.request) {
            // VC_REQUEST_ERROR_CODE_CONTROL and VS_STREAM_ERROR_CODE_CONTROL (read-only).
            (0, 0x0200, 0xa1, 0x81) => return put(&[std::mem::take(&mut s.error)]),
            (1, 0x0600, 0xa1, 0x81) => return put(&[0]),
            (0, 0x0200, 0xa1, 0x86) | (1, 0x0600, 0xa1, 0x86) => return put(&[1]),
            (1, PROBE | COMMIT, 0xa1, 0x85) => return put(&(CONTROL_LEN as u16).to_le_bytes()), // GET_LEN
            (1, PROBE | COMMIT, 0xa1, 0x86) => return put(&[3]),                                // GET_INFO: GET and SET
            (1, PROBE | COMMIT, 0xa1, 0x84) => return put(&[0; CONTROL_LEN]),                   // GET_RES
            (1, PROBE | COMMIT, 0xa1, 0x81..=0x83 | 0x87) => return put(&self.config.mode()),
            (1, PROBE | COMMIT, 0x21, 1) => {
                // Accept the UVC 1.0 prefix too; a PROBE is rounded to the only available mode.
                if !matches!(data.len(), 26 | CONTROL_LEN)
                    || data.len() != usize::from(setup.length)
                    || (setup.value == COMMIT && (data[2] != 1 || data[3] != 1))
                {
                    s.error = 4; // out of range
                    return ControlOutcome::Stall;
                }
                if setup.value == COMMIT {
                    s.stop();
                    s.committed = true;
                    log::debug!(
                        "camera: committed {:?} {}x{} @ {}",
                        self.config.format,
                        self.config.width,
                        self.config.height,
                        self.config.fps
                    );
                }
                return ControlOutcome::Ack;
            }
            _ => s.error = 6, // invalid control
        }
        ControlOutcome::Stall
    }

    fn poll_in(&self, endpoint: u8, buf: &mut [u8]) -> Option<usize> {
        if endpoint != EP_IN {
            return None;
        }
        let mut s = self.stream();
        let result = s.read(buf, Instant::now(), self.period);
        let waiting = result.is_none() && s.committed;
        if waiting && !s.waiting && s.has_frame() {
            self.wake.notify_one();
        }
        s.waiting = waiting;
        result
    }

    fn on_link(&self, event: LinkEvent) {
        let mut s = self.stream();
        match event {
            LinkEvent::Reset | LinkEvent::Disconnected | LinkEvent::Configured(0) => {
                s.stop();
                s.clear();
                s.error = 0;
            }
            LinkEvent::Connected | LinkEvent::Configured(_) => s.stop(),
            _ => {}
        }
    }
}
