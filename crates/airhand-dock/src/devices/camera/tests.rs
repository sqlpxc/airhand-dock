use super::*;
use crate::usb::{ControlOutcome, EndpointKind, LinkEvent, SetupPacket, Speed, UsbDevice};

#[test]
fn descriptors_and_negotiation_match_the_source() {
    for (format, size) in
        [(VideoFormat::Mjpeg, 1_843_200u32), (VideoFormat::Nv12, 1_382_400), (VideoFormat::Yuy2, 1_843_200)]
    {
        let camera = Camera::with_config(CameraConfig::default().format(format).serial("TEST1")).unwrap();
        let dev = camera.device().device();
        let info = dev.info();
        assert_eq!(info.speed(), Speed::High);
        assert_eq!(info.interface_classes().collect::<Vec<_>>(), [(14, 1, 0), (14, 2, 0)]);
        assert!(!info.has_alternate(1, 1));
        let ep = info.endpoint(EP_IN).unwrap();
        assert_eq!((ep.kind, ep.interface, ep.max_packet_size), (EndpointKind::Bulk, 1, 512));
        assert_eq!(info.device_descriptor()[16], 3);
        let config = info.config_descriptor();
        let vc = &config[26..];
        assert_eq!(&vc[..5], &[13, 0x24, 1, 0x10, 1]);
        let vs = &vc[usize::from(u16::from_le_bytes([vc[5], vc[6]]))..];
        assert_eq!(&vs[..9], &[9, 4, 1, 0, 1, 14, 2, 0, 0]);
        let vs = &vs[9..];
        assert_eq!(usize::from(u16::from_le_bytes([vs[4], vs[5]])), vs.len() - 7);
        assert_eq!(vs[6], EP_IN);
        let fmt = &vs[14..];
        match format {
            VideoFormat::Mjpeg => assert_eq!(&fmt[..5], &[11, 0x24, 6, 1, 1]),
            VideoFormat::Nv12 => assert_eq!(&fmt[5..9], b"NV12"),
            VideoFormat::Yuy2 => assert_eq!(&fmt[5..9], b"YUY2"),
        }
        let frame = &fmt[usize::from(fmt[0])..];
        assert_eq!(&frame[5..9], &[0, 5, 0xd0, 2]);
        assert_eq!(&frame[17..21], &size.to_le_bytes());

        let mut mode = [0; 34];
        let setup = SetupPacket { request_type: 0xa1, request: 0x81, value: 0x100, index: 1, length: 34 };
        assert_eq!(dev.control(&setup, &[], &mut mode), ControlOutcome::Data(34));
        assert_eq!(&mode[4..8], &333333u32.to_le_bytes());
        assert_eq!(&mode[4..8], &frame[26..30]);
        assert_eq!(&mode[18..22], &size.to_le_bytes());
        assert_eq!(&mode[22..26], &(PAYLOAD as u32).to_le_bytes());
        let mut prefix = [0; 2];
        for (request, expected) in [(0x85, &[34, 0][..]), (0x86, &[3]), (0x87, &[1, 0])] {
            let outcome = dev.control(&SetupPacket { request, length: 2, ..setup }, &[], &mut prefix);
            assert_eq!(outcome, ControlOutcome::Data(expected.len()));
            assert_eq!(&prefix[..expected.len()], expected);
        }
        let set = SetupPacket { request_type: 0x21, request: 1, value: 0x200, ..setup };
        assert_eq!(dev.control(&set, &mode[..8], &mut []), ControlOutcome::Stall);
        let mut bad = mode;
        bad[3] = 2;
        assert_eq!(dev.control(&set, &bad, &mut []), ControlOutcome::Stall);
        assert_eq!(dev.control(&set, &mode, &mut []), ControlOutcome::Ack);
        assert!(!camera.is_streaming(), "only actual reads signal demand");
    }
}

#[test]
fn rejects_invalid_modes_and_mismatched_frames() {
    let c = CameraConfig::default;
    for bad in [
        c().size(0, 480),
        c().size(641, 480),
        c().size(4096, 4096),
        c().fps(0),
        c().fps(u32::MAX),
        c().size(3840, 2160).format(VideoFormat::Yuy2).fps(60),
        c().product(""),
        c().serial("bad!"),
    ] {
        assert_eq!(Camera::with_config(bad).unwrap_err().kind(), ErrorKind::InvalidArgument);
    }
    let camera = Camera::with_config(c().format(VideoFormat::Nv12).size(320, 240)).unwrap();
    assert!(camera.write(&[0; 40]).is_err());
    assert!(camera.write(&vec![0; 320 * 240 * 2]).is_err());
    let mut a = vec![1; 320 * 240 * 3 / 2];
    let first = a.as_ptr();
    camera.swap_frame(&mut a).unwrap();
    let mut b = vec![2; 320 * 240 * 3 / 2];
    camera.swap_frame(&mut b).unwrap();
    assert_eq!(first, b.as_ptr(), "the displaced frame is recycled, not copied");

    // A minimal SOF0 and SOS, with a thumbnail marker in an APP segment.
    let jpeg = [
        0xff, 0xd8, 0xff, 0xe1, 0, 4, 0xff, 0xd9, 0xff, 0xc0, 0, 11, 8, 2, 0xd0, 5, 0, 1, 1, 0x11, 0, 0xff, 0xda, 0, 8,
        1, 1, 0, 0, 63, 0, 42, 0xff, 0xd9,
    ];
    let camera = Camera::new();
    for len in 0..jpeg.len() {
        assert!(camera.write(&jpeg[..len]).is_err());
    }
    camera.write(&jpeg).unwrap();
    for (at, value) in [(9, 0xc2), (11, 1), (13, 1), (15, 4), (23, 255)] {
        let mut bad = jpeg.to_vec();
        bad[at] = value;
        let copy = bad.clone();
        assert!(camera.swap_frame(&mut bad).is_err());
        assert_eq!(bad, copy);
    }
}

#[test]
fn bulk_read_boundaries_and_frame_clock() {
    let mut s = Stream { committed: true, ready: true, next: vec![9; PAYLOAD - HEADER + 510], ..Stream::default() };
    let t = Instant::now();
    let period = Duration::from_millis(20);
    let mut buf = [0; 512];
    for i in 0..PAYLOAD / buf.len() {
        assert_eq!(s.read(&mut buf, t, period), Some(512));
        if i == 0 {
            assert_eq!(&buf[..2], &[2, 0x81]); // first payload, FID=1
        } else {
            assert_eq!(buf, [9; 512]); // no header on continuation reads
        }
    }
    assert_eq!(s.read(&mut buf, t, period), Some(512));
    assert_eq!(&buf[..2], &[2, 0x83]); // new payload, EOF, same FID
    assert_eq!(s.read(&mut buf, t, period), Some(0)); // exact read boundary, short payload
    assert_eq!(s.read(&mut buf, t + period / 2, period), None);
    assert_eq!(s.read(&mut buf, t + period + period / 2, period), Some(512));
    assert_eq!(&buf[..2], &[2, 0x80]); // repeated frame still toggles FID
    s.clear();
    assert_eq!(s.read(&mut buf, t, period), Some(0)); // terminate the aborted payload
    assert_eq!(s.read(&mut buf, t, period), None);
    s.next.resize(510, 1);
    s.ready = true;
    let mut large = [0; 1024];
    assert_eq!(s.read(&mut large, t, period), Some(512));
    assert_eq!(s.read(&mut large, t, period), None); // short read: no ZLP needed
    assert_eq!(s.read(&mut large, t + period * 20, period), Some(512));
    assert_eq!(s.read(&mut large, t + period * 20, period), None, "no catch-up burst");
}

#[test]
fn producer_jitter_is_absorbed_without_an_extra_frame_of_latency() {
    let mut s = Stream { committed: true, ..Stream::default() };
    let t = Instant::now();
    let period = Duration::from_millis(20);
    let mut buf = [0; 32];
    for (i, ms) in [0, 24, 35, 63, 76].into_iter().enumerate() {
        let now = t + Duration::from_millis(ms);
        // The previous image must not repeat while the new one is only slightly late.
        assert_eq!(s.read(&mut buf, now, period), None);
        s.next.resize(10, 0);
        s.next.fill(i as u8);
        s.ready = true;
        assert_eq!(s.read(&mut buf, now, period), Some(12));
        assert_eq!(buf[2], i as u8);
    }
    // Once the source goes still, return to the advertised cadence.
    for ms in [110, 120, 140, 160] {
        assert_eq!(s.read(&mut buf, t + Duration::from_millis(ms), period), Some(12));
        assert_eq!(buf[2], 4);
    }
}

#[test]
fn reset_and_disconnect_forget_pixels_and_stream_selection() {
    let camera = Camera::with_config(CameraConfig::default().format(VideoFormat::Yuy2).size(32, 16)).unwrap();
    let dev = camera.device().device();
    let commit = SetupPacket { request_type: 0x21, request: 1, index: 1, value: 0x200, length: 26 };
    let mut mode = [0; 26];
    mode[2..4].fill(1);
    for event in [LinkEvent::Reset, LinkEvent::Configured(0), LinkEvent::Disconnected] {
        camera.write(&[7; 1024]).unwrap();
        assert_eq!(dev.control(&commit, &mode, &mut []), ControlOutcome::Ack);
        assert_eq!(dev.poll_in(EP_IN, &mut [0; 512]), Some(512));
        assert!(camera.is_streaming());
        dev.on_link(event);
        assert!(!camera.is_streaming());
        assert_eq!(dev.poll_in(EP_IN, &mut [0; 512]), None);
        assert_eq!(dev.control(&commit, &mode, &mut []), ControlOutcome::Ack);
        assert_eq!(dev.poll_in(EP_IN, &mut [0; 512]), None, "old pixels were discarded");
    }
}
