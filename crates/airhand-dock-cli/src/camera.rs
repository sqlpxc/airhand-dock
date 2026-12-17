//! Live video pipe: no text encoding or per-frame command/response round trips.

use std::io::{self, BufRead, BufReader, Read};
use std::time::{Duration, Instant};

use airhand_dock::{Camera, Dock, Error, VideoFormat};

use crate::args::Args;

pub(crate) fn run(args: &Args, demo: bool) -> Result<(), Error> {
    let mut config = args.camera.clone();
    if demo {
        config.format = VideoFormat::Nv12;
        config.product = "airhand-dock Demo Camera".into();
    }
    let camera = Camera::with_config(config)?;
    let c = camera.config();
    let dock = Dock::with_options(args.options.clone())?;
    let plugged = dock.plug(&camera)?;
    eprintln!("plugged {:?} ({}x{} {:?} @ {} fps): {plugged:?}", c.product, c.width, c.height, c.format, c.fps);
    if demo {
        bars(&camera, args.seconds)?;
    } else {
        let mut input = BufReader::with_capacity(128 * 1024, io::stdin().lock());
        let mut frame = Vec::new();
        while !input.fill_buf()?.is_empty() {
            if c.format == VideoFormat::Mjpeg {
                read_jpeg(&mut input, &mut frame, c.max_frame_bytes())?;
            } else {
                frame.resize(c.max_frame_bytes(), 0);
                input.read_exact(&mut frame)?;
            }
            camera.swap_frame(&mut frame)?;
        }
    }
    plugged.unplug();
    Ok(())
}

/// Read a single baseline JPEG from a concatenated stream such as `ffmpeg -f mjpeg -`.
/// Skip metadata by length (an embedded thumbnail can contain its own EOI). Only scan for
/// FF D9 inside the entropy-coded data, where FF bytes are escaped.
fn read_jpeg(input: &mut impl BufRead, frame: &mut Vec<u8>, limit: usize) -> io::Result<()> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "invalid, incomplete or oversized MJPEG frame");
    let mut input = input.take(limit as u64);
    frame.resize(2, 0);
    input.read_exact(frame)?;
    if frame[..] != [0xff, 0xd8] {
        return Err(bad());
    }
    loop {
        let mut header = [0; 4];
        input.read_exact(&mut header)?;
        if header[0] != 0xff {
            return Err(bad());
        }
        let len = u16::from_be_bytes([header[2], header[3]]).checked_sub(2).ok_or_else(bad)?;
        frame.extend_from_slice(&header);
        let at = frame.len();
        frame.resize(at + usize::from(len), 0);
        input.read_exact(&mut frame[at..])?;
        if header[1] == 0xda {
            break;
        }
    }
    let scan = frame.len();
    loop {
        if input.read_until(0xd9, frame)? == 0 {
            return Err(bad());
        }
        if frame[scan..].ends_with(&[0xff, 0xd9]) {
            return Ok(());
        }
    }
}

/// Eight vertical color bars and a moving white stripe in the luma plane.
fn bars(camera: &Camera, seconds: u64) -> Result<(), Error> {
    let c = camera.config();
    let (w, h) = (usize::from(c.width), usize::from(c.height));
    let colors = [
        (180, 128, 128),
        (168, 44, 136),
        (145, 147, 44),
        (133, 63, 52),
        (63, 193, 204),
        (51, 109, 212),
        (28, 212, 120),
        (16, 128, 128),
    ];
    let mut pattern = vec![0u8; c.max_frame_bytes()];
    let (y, uv) = pattern.split_at_mut(w * h);
    for x in (0..w).step_by(2) {
        let (l, u, v) = colors[x * 8 / w];
        y[x..x + 2].fill(l);
        uv[x..x + 2].copy_from_slice(&[u, v]);
    }
    for plane in [y, uv] {
        for row in 1..plane.len() / w {
            plane.copy_within(..w, row * w);
        }
    }
    let start = Instant::now();
    let mut frame = Vec::new();
    while start.elapsed() < Duration::from_secs(seconds) {
        frame.clear();
        frame.extend_from_slice(&pattern);
        let row = start.elapsed().as_millis() as usize % 2000 * h / 2000;
        frame[row * w..(row + 8).min(h) * w].fill(235);
        camera.swap_frame(&mut frame)?;
        std::thread::sleep(Duration::from_secs(1) / c.fps);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mjpeg_framing_skips_embedded_thumbnails_and_limits_incomplete_frames() {
        let jpeg = [
            0xff, 0xd8, 0xff, 0xe1, 0, 4, 0xff, 0xd9, // embedded EOI
            0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0, // SOS
            0xd9, 0xff, 0, 0xd9, 0xff, 0xd9,
        ];
        let two = jpeg.repeat(2);
        let mut input = BufReader::with_capacity(1, two.as_slice());
        let mut frame = Vec::new();
        for _ in 0..2 {
            read_jpeg(&mut input, &mut frame, jpeg.len()).unwrap();
            assert_eq!(frame, jpeg);
        }
        assert!(input.fill_buf().unwrap().is_empty());
        assert!(read_jpeg(&mut jpeg.as_slice(), &mut frame, jpeg.len() - 1).is_err());
        assert!(read_jpeg(&mut &jpeg[..jpeg.len() - 1], &mut frame, 1024).is_err());
        assert!(read_jpeg(&mut &[0xff, 0xd8, 0xff, 0xe1, 0, 1][..], &mut frame, 1024).is_err());
    }
}
