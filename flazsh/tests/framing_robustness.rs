//! Framing and protocol robustness. Part 1 drives the parser with seeded pseudo-random
//! and mutated input (no new dependency: a fixed xorshift stream, so failures reproduce).
//! Part 2 sends malformed frames to the real daemon on a private TMPDIR and proves it never
//! dies and every connection either gets a frame back or is closed cleanly.
mod support;

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use flazsh::framing::{encode, Frame, FramingError, Parser};
use flazsh::transport::MAX_FRAME;

/// xorshift64*: deterministic, good enough to spray bytes.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn valid_frame(rng: &mut Rng) -> (Vec<u8>, u64, Vec<Vec<u8>>) {
    let reqid = rng.next() >> 1;
    let fields: Vec<Vec<u8>> = (0..rng.below(6))
        .map(|_| {
            let n = rng.below(40);
            rng.bytes(n)
        })
        .collect();
    let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    let mut out = Vec::new();
    encode(&mut out, reqid, "OP", &refs);
    (out, reqid, fields)
}

/// Feed `data` in `chunk`-sized reads; a parser error ends the stream like the daemon's would.
fn feed_chunked(
    parser: &mut Parser,
    data: &[u8],
    chunk: usize,
) -> (Vec<Frame>, Option<FramingError>) {
    let mut frames = Vec::new();
    for piece in data.chunks(chunk.max(1)) {
        if let Err(e) = parser.feed(piece, |f| frames.push(f)) {
            return (frames, Some(e));
        }
    }
    (frames, None)
}

#[test]
fn random_bytes_never_panic_and_stay_bounded() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..2000 {
        let n = rng.below(600);
        let data = rng.bytes(n);
        let mut parser = Parser::new(512);
        let (_, _) = feed_chunked(&mut parser, &data, 1 + rng.below(64));
        assert!(parser.pending() <= 512, "buffer exceeded the frame bound");
    }
}

#[test]
fn random_digit_and_tab_soup_never_panics() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let alphabet = b"0123456789\t\n-+ xX";
    for _ in 0..2000 {
        let data: Vec<u8> = (0..rng.below(200))
            .map(|_| alphabet[rng.below(alphabet.len())])
            .collect();
        let mut parser = Parser::new(256);
        let _ = feed_chunked(&mut parser, &data, 1 + rng.below(16));
        assert!(parser.pending() <= 256);
    }
}

#[test]
fn valid_frames_round_trip_under_any_chunking() {
    let mut rng = Rng(0xA076_1D64_78BD_642F);
    for _ in 0..500 {
        let (bytes, reqid, fields) = valid_frame(&mut rng);
        let mut parser = Parser::new(MAX_FRAME);
        let (frames, err) = feed_chunked(&mut parser, &bytes, 1 + rng.below(9));
        assert_eq!(err, None);
        assert_eq!(frames.len(), 1, "exactly one frame per encoding");
        assert_eq!(frames[0].reqid, reqid);
        assert_eq!(frames[0].op, "OP");
        assert_eq!(frames[0].fields, fields);
        assert_eq!(parser.pending(), 0);
    }
}

#[test]
fn truncated_frames_wait_for_more_and_never_emit() {
    let mut rng = Rng(0xE703_7ED1_A0B4_28DB);
    for _ in 0..500 {
        let (bytes, _, _) = valid_frame(&mut rng);
        let cut = rng.below(bytes.len());
        let mut parser = Parser::new(MAX_FRAME);
        let mut emitted = 0;
        let result = parser.feed(&bytes[..cut], |_| emitted += 1);
        assert_eq!(result, Ok(()), "a clean prefix is not an error");
        assert_eq!(emitted, 0, "a truncated frame must not be emitted");
        assert_eq!(parser.pending(), cut);
    }
}

#[test]
fn mutated_frames_never_panic_and_error_clears_the_buffer() {
    let mut rng = Rng(0x8EBC_6AF0_9C88_C6E3);
    for _ in 0..3000 {
        let (mut bytes, _, _) = valid_frame(&mut rng);
        for _ in 0..1 + rng.below(4) {
            let i = rng.below(bytes.len());
            match rng.below(3) {
                0 => bytes[i] = rng.next() as u8,
                1 => {
                    bytes.remove(i);
                }
                _ => bytes.insert(i, rng.next() as u8),
            }
        }
        let mut parser = Parser::new(MAX_FRAME);
        let (_, err) = feed_chunked(&mut parser, &bytes, 1 + rng.below(12));
        if err.is_some() {
            assert_eq!(parser.pending(), 0, "an error drops the buffered tail");
        }
    }
}

#[test]
fn oversize_and_overflow_lengths_are_typed_errors() {
    for header in [
        &b"99999999999999999999999\t1\tOP\n"[..],
        b"18446744073709551616\t1\tOP\n",
        b"-1\t1\tOP\n",
        b"\t\t\n",
        b"\n",
        b"4096\t1\n",
    ] {
        let mut parser = Parser::new(1024);
        let result = parser.feed(header, |_| panic!("invalid frame emitted"));
        assert!(
            matches!(
                result,
                Err(FramingError::Malformed | FramingError::Oversized)
            ),
            "{header:?} -> {result:?}"
        );
        assert_eq!(parser.pending(), 0);
    }
}

// ---- daemon ------------------------------------------------------------------------------

struct Daemon {
    child: Child,
    dir: PathBuf,
    socket: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Daemon {
    fn start() -> Self {
        // Short path: sun_path is limited to 104 bytes.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("fz-frb-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let socket = dir.join(format!("flazsh-{uid}.sock"));
        let child = Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &dir)
            .env("FLAZSH_LOCK", dir.join("daemon.lock"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self { child, dir, socket };
        support::wait_for_listener(&daemon.socket, Duration::from_secs(30));
        daemon
    }

    fn connect(&self) -> UnixStream {
        let stream = UnixStream::connect(&self.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    }

    /// A fresh well-formed HELLO must be acknowledged: the daemon is alive and serving.
    fn assert_serving(&mut self) {
        assert!(self.child.try_wait().unwrap().is_none(), "daemon exited");
        let mut stream = self.connect();
        let mut out = Vec::new();
        encode(
            &mut out,
            1,
            "HELLO",
            &[b"tok", b"0", b"0", b"0", b"1", b"prompt", b"1", b"/"],
        );
        stream.write_all(&out).unwrap();
        let reply = read_frames(&mut stream, true).expect("HELLO got no reply");
        assert_eq!(reply[0].op, "HELLO_ACK", "{:?}", reply[0]);
    }
}

/// Read until at least one frame arrives (`need`), or the peer closes / times out.
/// `None` means a clean close or silence; both are acceptable for a rejected frame.
fn read_frames(stream: &mut UnixStream, need: bool) -> Option<Vec<Frame>> {
    let mut parser = Parser::new(MAX_FRAME);
    let mut frames = Vec::new();
    let mut buf = [0; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if parser.feed(&buf[..n], |f| frames.push(f)).is_err() {
                    panic!("daemon sent a malformed frame");
                }
                if !frames.is_empty() {
                    break;
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                assert!(!need, "no reply in time");
                break;
            }
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe) => {
                break
            }
            Err(e) => panic!("read failed: {e}"),
        }
    }
    (!frames.is_empty()).then_some(frames)
}

#[test]
fn daemon_survives_malformed_and_hostile_frames() {
    let mut daemon = Daemon::start();
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);

    let mut unknown_op = Vec::new();
    encode(
        &mut unknown_op,
        7,
        "NO_SUCH_OP",
        &[b"tok", b"0", b"0", b"0"],
    );
    let mut bad_types = Vec::new();
    encode(
        &mut bad_types,
        8,
        "HELLO",
        &[
            b"tok",
            b"x",
            b"y",
            b"z",
            b"not-a-version",
            b"\xff\xfe",
            b"-5",
            b"\x00",
        ],
    );
    let mut empty_fields = Vec::new();
    encode(&mut empty_fields, 9, "COMPLETION", &[]);
    let mut huge_field = Vec::new();
    let big = vec![b'a'; MAX_FRAME * 2];
    encode(
        &mut huge_field,
        10,
        "STATUS",
        &[b"tok", b"0", b"0", b"0", &big],
    );

    let mut cases: Vec<(&str, Vec<u8>)> = vec![
        ("unknown op", unknown_op),
        ("bad field types", bad_types),
        ("op with no fields", empty_fields),
        ("large field", huge_field),
        (
            "oversize header",
            format!("{}\t1\tHELLO\n", MAX_FRAME * 4).into_bytes(),
        ),
        (
            "u64 overflow length",
            b"18446744073709551615\t1\tHELLO\n".to_vec(),
        ),
        ("truncated header", b"22\t1\tHEL".to_vec()),
        ("lone newline", b"\n".to_vec()),
        ("NUL soup", vec![0; 4096]),
    ];
    for i in 0..40 {
        let n = 1 + rng.below(2000);
        cases.push(("random bytes", {
            let _ = i;
            rng.bytes(n)
        }));
    }

    for (name, bytes) in cases {
        let mut stream = daemon.connect();
        // The peer may close before we finish writing a large hostile frame.
        let _ = stream.write_all(&bytes);
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let _ = read_frames(&mut stream, false);
        daemon.assert_serving();
        eprintln!("ok: {name}");
    }
}

#[test]
fn daemon_handles_a_half_open_and_an_instant_close() {
    let mut daemon = Daemon::start();
    drop(daemon.connect());
    {
        let mut stream = daemon.connect();
        stream.write_all(b"12\t1\tHE").unwrap();
    }
    daemon.assert_serving();
}
