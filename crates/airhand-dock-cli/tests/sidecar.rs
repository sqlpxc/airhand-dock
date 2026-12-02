//! Runs `airhand-dock serve` as another program would, and plays the USB/IP client against the
//! device it plugs: `set` must reach the host, and rumble from the host must come back as an event.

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
    assert!(hello.starts_with("ok 1 ") && hello.ends_with(" export"), "{hello}");

    // ok <id> <busid> <port> <address>
    let plug = sidecar.ask("plug x360");
    let fields: Vec<&str> = plug.split(' ').collect();
    assert_eq!((fields[0], fields[1], fields[3]), ("ok", "1", "-"), "{plug}");
    let (busid, address) = (fields[2].to_owned(), fields[4].to_owned());

    let mut s = TcpStream::connect(&address).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut import = vec![0x01, 0x11, 0x80, 0x03, 0, 0, 0, 0];
    let mut id = [0u8; 32];
    id[..busid.len()].copy_from_slice(busid.as_bytes());
    import.extend_from_slice(&id);
    s.write_all(&import).unwrap();
    let mut rep = [0u8; 8 + 312];
    s.read_exact(&mut rep).unwrap();
    assert_eq!(be32(&rep, 4), 0, "import accepted");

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
