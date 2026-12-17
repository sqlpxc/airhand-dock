//! Runs `airhand-dock serve` as another program would, and plays the USB/IP client against the
//! devices it plugs: `set` must reach the host, rumble from the host must come back as an event, and
//! samples given with `pcm` must come out of the microphone's isochronous stream.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

struct Sidecar {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Sidecar {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_airhand-dock"))
            .args(["serve", "--backend", "export", "--listen", "127.0.0.1:0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, stdout }
    }

    fn send(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        assert!(self.stdout.read_line(&mut line).unwrap() > 0, "the sidecar closed stdout");
        line.trim_end().to_owned()
    }

    fn ask(&mut self, line: &str) -> String {
        self.send(line);
        self.line()
    }
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

/// CMD_SUBMIT for `ep` with `out` data (`len` for IN).
fn submit(s: &mut TcpStream, seq: u32, ep: u32, dir_in: bool, len: u32, setup: [u8; 8], out: &[u8]) {
    let mut h = vec![0u8; 48];
    h[0..4].copy_from_slice(&1u32.to_be_bytes());
    h[4..8].copy_from_slice(&seq.to_be_bytes());
    h[12..16].copy_from_slice(&u32::from(dir_in).to_be_bytes());
    h[16..20].copy_from_slice(&ep.to_be_bytes());
    h[24..28].copy_from_slice(&len.to_be_bytes());
    h[40..48].copy_from_slice(&setup);
    h.extend_from_slice(out);
    s.write_all(&h).unwrap();
}

/// Imports `busid` from the USB/IP server at `address`.
fn import(address: &str, busid: &str) -> TcpStream {
    let mut s = TcpStream::connect(address).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut import = vec![0x01, 0x11, 0x80, 0x03, 0, 0, 0, 0];
    let mut id = [0u8; 32];
    id[..busid.len()].copy_from_slice(busid.as_bytes());
    import.extend_from_slice(&id);
    s.write_all(&import).unwrap();
    let mut rep = [0u8; 8 + 312];
    s.read_exact(&mut rep).unwrap();
    assert_eq!(be32(&rep, 4), 0, "import accepted");
    s
}

/// RET_SUBMIT: (seqnum, data).
fn reply(s: &mut TcpStream, with_data: bool) -> (u32, Vec<u8>) {
    let mut h = [0u8; 48];
    s.read_exact(&mut h).unwrap();
    assert_eq!((be32(&h, 0), be32(&h, 20)), (3, 0), "RET_SUBMIT, success");
    let mut data = vec![0u8; if with_data { be32(&h, 24) as usize } else { 0 }];
    s.read_exact(&mut data).unwrap();
    (be32(&h, 4), data)
}

#[test]
fn drives_a_pad_through_stdin_and_stdout() {
    let mut sidecar = Sidecar::start();
    let hello = sidecar.ask("hello");
    assert!(hello.starts_with("ok 3 ") && hello.ends_with(" export"), "{hello}");

    // ok <id> <busid> <port> <address>
    let plug = sidecar.ask("plug x360");
    let fields: Vec<&str> = plug.split(' ').collect();
    assert_eq!((fields[0], fields[1], fields[3]), ("ok", "1", "-"), "{plug}");
    let mut s = import(fields[4], fields[2]);

    submit(&mut s, 2, 0, false, 0, [0x00, 0x09, 1, 0, 0, 0, 0, 0], &[]);
    reply(&mut s, false);
    submit(&mut s, 4, 1, true, 32, [0; 8], &[]);
    assert_eq!(reply(&mut s, true).0, 4, "initial state");

    // A pending read, completed by a `set` line.
    submit(&mut s, 6, 1, true, 32, [0; 8], &[]);
    sidecar.send("set 1 0x1000 0 255 0 32767 0 0");
    let (seq, report) = reply(&mut s, true);
    assert_eq!(seq, 6);
    assert_eq!(&report[2..10], &[0x00, 0x10, 0, 255, 0, 0, 0xFF, 0x7F]);

    // Rumble from the host comes back as an event.
    submit(&mut s, 8, 1, false, 8, [0; 8], &[0x00, 0x08, 0x00, 0x20, 0x30, 0, 0, 0]);
    reply(&mut s, false);
    assert_eq!(sidecar.line(), "event output 1 32 48 0 0");
    assert_eq!(sidecar.ask("get 1"), "ok 32 48 0 0 1");

    // A bad `set` answers with an event, not a response.
    sidecar.send("set 1 nope");
    assert!(sidecar.line().starts_with("event error 1 invalid-argument"));

    // End of input unplugs everything and exits cleanly.
    drop(sidecar.stdin);
    let status = sidecar.child.wait().unwrap();
    assert!(status.success());
    let mut rest = Vec::new();
    assert_eq!(s.read_to_end(&mut rest).unwrap(), 0, "the device went away");
}

#[test]
fn feeds_a_microphone_through_stdin() {
    let mut sidecar = Sidecar::start();
    let plug = sidecar.ask("plug mic rate=8000 serial=SC1 name=Sidecar Microphone");
    let fields: Vec<&str> = plug.split(' ').collect();
    assert_eq!((fields[0], fields[1]), ("ok", "1"), "{plug}");
    let mut s = import(fields[4], fields[2]);
    submit(&mut s, 2, 0, false, 0, [0x00, 0x09, 1, 0, 0, 0, 0, 0], &[]);
    reply(&mut s, false);
    // Streaming on, then 8 ms of a ramp (8 kHz: 8 samples per 1 ms packet).
    submit(&mut s, 4, 0, false, 0, [0x01, 0x0B, 1, 0, 1, 0, 0, 0], &[]);
    reply(&mut s, false);
    let hex: String = (1..=64i16).flat_map(|v| v.to_le_bytes()).map(|b| format!("{b:02x}")).collect();
    sidecar.send(&format!("pcm 1 {hex}"));
    assert!(sidecar.ask("get 1").starts_with("ok "), "pcm answers nothing; get answers once");

    // One isochronous request of 8 packets of 16 bytes.
    let mut h = vec![0u8; 48];
    h[0..4].copy_from_slice(&1u32.to_be_bytes());
    h[4..8].copy_from_slice(&6u32.to_be_bytes());
    h[12..16].copy_from_slice(&1u32.to_be_bytes());
    h[16..20].copy_from_slice(&1u32.to_be_bytes());
    h[24..28].copy_from_slice(&128u32.to_be_bytes());
    h[32..36].copy_from_slice(&8u32.to_be_bytes());
    for i in 0..8u32 {
        h.extend_from_slice(&(i * 16).to_be_bytes());
        h.extend_from_slice(&16u32.to_be_bytes());
        h.extend_from_slice(&[0; 8]);
    }
    s.write_all(&h).unwrap();
    let mut head = [0u8; 48];
    s.read_exact(&mut head).unwrap();
    assert_eq!((be32(&head, 4), be32(&head, 24), be32(&head, 32)), (6, 128, 8));
    let mut data = vec![0u8; 128 + 8 * 16];
    s.read_exact(&mut data).unwrap();
    let samples: Vec<i16> = data[..128].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    assert_eq!(samples, (1..=64).collect::<Vec<i16>>());

    assert_eq!(sidecar.ask("quit"), "ok");
    assert!(sidecar.child.wait().unwrap().success());
}

#[test]
fn binary_frames_do_not_interfere_with_commands() {
    let mut sidecar = Sidecar::start();
    let plug = sidecar.ask("plug camera format=yuy2 size=160x120 fps=60 serial=S1 name=Sidecar Camera");
    let fields: Vec<&str> = plug.split(' ').collect();
    assert_eq!((fields[0], fields[1]), ("ok", "1"), "{plug}");
    let mut s = import(fields[4], fields[2]);
    submit(&mut s, 1, 0, false, 0, [0, 9, 1, 0, 0, 0, 0, 0], &[]);
    reply(&mut s, false);
    submit(&mut s, 2, 0, true, 34, [0xa1, 0x81, 0, 1, 1, 0, 34, 0], &[]);
    let (_, mode) = reply(&mut s, true);
    submit(&mut s, 3, 0, false, 34, [0x21, 1, 0, 2, 1, 0, 34, 0], &mode);
    reply(&mut s, false);
    submit(&mut s, 4, 1, true, 65536, [0; 8], &[]);

    for id in [1, 9] {
        sidecar.send(&format!("frame {id} 5"));
        sidecar.stdin.write_all(b"quit\n").unwrap();
        assert!(sidecar.line().starts_with(&format!("event error {id} invalid-argument")));
    }
    let frame: Vec<_> = (0..38400).map(|i| i as u8).collect();
    sidecar.send("frame 1 38400");
    sidecar.stdin.write_all(&frame).unwrap();
    let (seq, packet) = reply(&mut s, true);
    assert_eq!(seq, 4);
    assert_eq!(&packet[..2], &[2, 0x83]);
    assert_eq!(packet[2..], frame);
    assert_eq!(sidecar.ask("get 1"), "ok 1 1");
    assert_eq!(sidecar.ask("quit"), "ok");
    assert!(sidecar.child.wait().unwrap().success());
}

#[test]
fn broken_binary_framing_closes_the_sidecar() {
    for bad in ["frame 1 16777217", "frame 1 -1", "frame 1 1024"] {
        let mut sidecar = Sidecar::start();
        sidecar.send(bad);
        drop(sidecar.stdin);
        assert!(!sidecar.child.wait().unwrap().success());
    }
}
