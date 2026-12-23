//! One test per bound in the security-review read-ops table (docs/security-review-read-ops.md),
//! against the real daemon on a private TMPDIR and a seeded temp history DB. The bounds below
//! hardened — STATUS cwd NUL/UTF-8/length, RECENT and COMPLETION prefix NUL, COMPLETION
//! UTF-8 — are asserted as typed errors. Never touches the live socket or database.
mod support;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use flazsh::framing::{encode, Frame, Parser};
use flazsh::transport::MAX_FRAME;
use flazsh_history::{Event, EventKind, History};

const SESSION: &str = "hardening-seed";

struct Fixture {
    child: Child,
    dir: PathBuf,
    socket: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `count` occurrences of each command (raw bytes), oldest first, as completed successful commands.
fn seed(database: &Path, commands: &[(Vec<u8>, u32)]) {
    let mut history = History::open(database).unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let mut sequence = 0;
    let mut events = Vec::new();
    let mut tick = 0;
    for (command, count) in commands {
        for _ in 0..*count {
            tick += 1;
            sequence += 1;
            events.push(Event {
                session: SESSION.into(),
                sequence,
                kind: EventKind::Begin {
                    command: command.clone(),
                    host: b"host".to_vec(),
                    directory: b"/project".to_vec(),
                    started: now_ms - 3_600_000 + tick,
                },
            });
            sequence += 1;
            events.push(Event {
                session: SESSION.into(),
                sequence,
                kind: EventKind::End {
                    begin_sequence: sequence - 1,
                    exit_status: 0,
                    finished: now_ms - 3_600_000 + tick,
                },
            });
        }
    }
    for batch in events.chunks(128) {
        history.commit(batch).unwrap();
    }
}

impl Fixture {
    fn start(commands: &[(Vec<u8>, u32)]) -> Self {
        // Short path: sun_path is limited to 104 bytes.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("fz-roh-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("history.db");
        seed(&database, commands);
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let socket = dir.join(format!("flazsh-{uid}.sock"));
        let child = Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &dir)
            .env("FLAZSH_LOCK", dir.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &database)
            .env("FLAZSH_STATUS", "on")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let fixture = Self { child, dir, socket };
        support::wait_for_listener(&fixture.socket, Duration::from_secs(10));
        fixture
    }
}

struct Client {
    stream: UnixStream,
    parser: Parser,
    token: Vec<u8>,
    next: u64,
}

impl Client {
    /// One session: HELLO as the shell with `pid`, token `token`.
    fn connect(socket: &Path, token: &[u8], pid: u32) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut client = Self {
            stream,
            parser: Parser::new(MAX_FRAME),
            token: token.to_vec(),
            next: 1,
        };
        let pid = pid.to_string();
        let ack = client.call("HELLO", &[b"1", b"prompt", pid.as_bytes(), b"/fixture"]);
        assert_eq!(ack.op, "HELLO_ACK", "{ack:?}");
        client
    }

    fn call(&mut self, op: &str, fields: &[&[u8]]) -> Frame {
        let mut all: Vec<&[u8]> = vec![&self.token, b"0", b"0", b"0"];
        all.extend_from_slice(fields);
        let mut out = Vec::new();
        encode(&mut out, self.next, op, &all);
        self.next += 1;
        self.stream.write_all(&out).unwrap();
        let mut frames = Vec::new();
        let mut bytes = [0; 16384];
        while frames.is_empty() {
            let n = self.stream.read(&mut bytes).expect("no reply in time");
            assert!(n > 0, "daemon closed the connection");
            self.parser
                .feed(&bytes[..n], |frame| frames.push(frame))
                .unwrap();
        }
        frames.swap_remove(0)
    }

    /// RECENT or COMPLETION: the raw candidate rows (field 4 is the count).
    fn rows(&mut self, op: &str, prefix: &[u8], limit: &str) -> Vec<Vec<u8>> {
        let reply = self.call(op, &[prefix, limit.as_bytes()]);
        assert_eq!(reply.op, "COMPLETION_RESULT", "{reply:?}");
        let count: usize = reply.field_str(4).unwrap().parse().unwrap();
        assert_eq!(reply.fields.len(), 5 + count, "count matches rows");
        reply.fields[5..].to_vec()
    }

    /// The reply must be an ERROR whose message contains `needle`.
    fn assert_error(&mut self, op: &str, fields: &[&[u8]], needle: &str) {
        let reply = self.call(op, fields);
        assert_eq!(reply.op, "ERROR", "{reply:?}");
        let message = reply.field_str(0).unwrap_or("");
        assert!(
            message.contains(needle),
            "ERROR {message:?} does not mention {needle:?}"
        );
    }
}

/// The index builds in the background after the daemon starts: wait for the first answer.
fn ready(client: &mut Client) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while client.rows("RECENT", b"git", "5").is_empty() {
        assert!(Instant::now() < deadline, "history never became ready");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn corpus() -> Vec<(Vec<u8>, u32)> {
    let mut commands: Vec<(Vec<u8>, u32)> = vec![
        (b"git status".to_vec(), 9),
        (b"git stash".to_vec(), 3),
        (b"git switch main".to_vec(), 2),
        (b"cargo test -p flazsh".to_vec(), 4),
        // Stored as UTF-8; matched below by a truncated (non-UTF-8) byte prefix.
        (b"caf\xc3\xa9-run".to_vec(), 2),
    ];
    for i in 0..40 {
        commands.push((format!("bulk-tool-{i}").into_bytes(), 3));
    }
    commands
}

/// Bound 1: RECENT/COMPLETION field count — exactly 6, else the frame is not parsed.
#[test]
fn field_count_must_be_exactly_six() {
    let fixture = Fixture::start(&corpus());
    let mut client = Client::connect(&fixture.socket, b"hardening-token", 1);
    ready(&mut client);
    client.assert_error("COMPLETION", &[b"git s"], "invalid history request");
    client.assert_error(
        "RECENT",
        &[b"git", b"5", b"extra"],
        "invalid history request",
    );
    // The connection survives a miscounted frame.
    assert!(!client.rows("RECENT", b"git", "5").is_empty());
}

/// Bound 2: prefix at most 512 bytes, a typed error above.
#[test]
fn prefix_is_capped_at_512_bytes() {
    let fixture = Fixture::start(&corpus());
    let mut client = Client::connect(&fixture.socket, b"hardening-token", 1);
    ready(&mut client);
    let over = vec![b'x'; 513];
    client.assert_error("COMPLETION", &[over.as_slice(), b"5"], "prefix size");
    client.assert_error("RECENT", &[over.as_slice(), b"5"], "prefix size");
    // Exactly 512 is accepted: an empty result, never an error.
    let at = vec![b'x'; 512];
    assert!(client.rows("COMPLETION", &at, "5").is_empty());
    assert!(client.rows("RECENT", &at, "5").is_empty());
}

/// Bound 3: limit parsed as usize, clamped to 32 (RECENT) and 16 (COMPLETION); 0 returns nothing.
#[test]
fn limit_is_clamped_and_zero_returns_nothing() {
    let fixture = Fixture::start(&corpus());
    let mut client = Client::connect(&fixture.socket, b"hardening-token", 1);
    ready(&mut client);
    // 0 asks for nothing, for both ops.
    assert!(client.rows("RECENT", b"bulk", "0").is_empty());
    assert!(client.rows("COMPLETION", b"bulk", "0").is_empty());
    // An oversized limit is clamped: 40 matches come back as at most 32 (RECENT) and 16 (COMPLETION).
    assert_eq!(
        client.rows("RECENT", b"bulk", "1000").len(),
        32,
        "RECENT clamps to 32"
    );
    let completion = client.rows("COMPLETION", b"bulk", "1000");
    assert!(!completion.is_empty(), "bulk candidates exist");
    assert!(
        completion.len() <= 16,
        "COMPLETION clamps to 16, got {}",
        completion.len()
    );
}

/// Bound 4: COMPLETION prefix — empty returns nothing; must be UTF-8, a typed error since the hardening pass.
#[test]
fn completion_prefix_must_be_utf8() {
    let fixture = Fixture::start(&corpus());
    let mut client = Client::connect(&fixture.socket, b"hardening-token", 1);
    ready(&mut client);
    // Empty is an empty list, never an error.
    assert!(client.rows("COMPLETION", b"", "5").is_empty());
    // Non-UTF-8 is a typed error (hardened), not a silent empty list.
    client.assert_error("COMPLETION", &[b"\xff\xfe", b"5"], "must be UTF-8");
    // The connection survives; a valid prefix still works.
    assert!(!client.rows("RECENT", b"git", "5").is_empty());
}

/// Bound 5: RECENT prefix — empty allowed; raw bytes with no UTF-8 requirement; NUL refused (hardened).
#[test]
fn recent_prefix_is_raw_bytes_but_not_nul() {
    let fixture = Fixture::start(&corpus());
    let mut client = Client::connect(&fixture.socket, b"hardening-token", 1);
    ready(&mut client);
    // A truncated multi-byte prefix (invalid UTF-8 alone) still matches "café-run".
    assert_eq!(
        client.rows("RECENT", b"caf\xc3", "5"),
        vec![b"caf\xc3\xa9-run".to_vec()],
        "raw-byte prefix matches"
    );
    // Empty prefix: the newest of everything.
    assert_eq!(client.rows("RECENT", b"", "5").len(), 5);
    // NUL is a typed error (hardened), as VISIT refuses it in directories.
    client.assert_error("RECENT", &[b"caf\x00", b"5"], "contains NUL");
}

/// Bound 6: STATUS cwd — absolute; NUL, non-UTF-8 and over-long are typed errors (hardened).
#[test]
fn status_cwd_is_validated_with_typed_errors() {
    let fixture = Fixture::start(&[]);
    let mut client = Client::connect(&fixture.socket, b"hardening-token", 1);
    // A relative cwd is refused (the documented bound).
    client.assert_error("STATUS", &[b"relative"], "must be absolute");
    // Input hardening: NUL, non-UTF-8 and over-long cwds are typed errors, not silent fallbacks.
    client.assert_error("STATUS", &[b"/proj\x00ect"], "contains NUL");
    client.assert_error("STATUS", &[b"/proj\xffect"], "must be UTF-8");
    let long = format!("/{}", "a".repeat(4096));
    client.assert_error("STATUS", &[long.as_bytes()], "too long");
    // A valid absolute cwd is served and echoed.
    let reply = client.call("STATUS", &[b"/project"]);
    assert_eq!(reply.op, "STATUS_RESULT", "{reply:?}");
    assert_eq!(reply.field_str(4), Some("/project"));
    // An empty cwd means the session's own cwd.
    let reply = client.call("STATUS", &[b""]);
    assert_eq!(reply.op, "STATUS_RESULT", "{reply:?}");
    assert_eq!(reply.field_str(4), Some("/fixture"));
}

/// Bound 7: STATUS shell_pid — parsed u32, nonzero; anything else is treated as absent.
#[test]
fn status_shell_pid_must_be_a_nonzero_u32() {
    let fixture = Fixture::start(&[]);
    // The pane's shell registers exit 3 and 70000 jobs.
    let mut shell = Client::connect(&fixture.socket, b"shell-token", 4242);
    let _ = shell.call(
        "PROMPT_CONTEXT",
        &[b"/project", b"80", b"3", b"0", b"70000", b"0"],
    );
    let mut ctl = Client::connect(&fixture.socket, b"ctl-token", 99);
    // A valid pid reports that shell's jobs and exit.
    let reply = ctl.call("STATUS", &[b"/project", b"4242"]);
    assert_eq!(reply.op, "STATUS_RESULT", "{reply:?}");
    assert_eq!(reply.field_str(15), Some("70000"));
    assert_eq!(reply.field_str(16), Some("3"));
    // Zero, non-numeric and out-of-u32 values are treated as absent: this connection's own state.
    for pid in ["0", "abc", "4294967296"] {
        let reply = ctl.call("STATUS", &[b"/project", pid.as_bytes()]);
        assert_eq!(reply.op, "STATUS_RESULT", "{reply:?}");
        assert_eq!(
            reply.field_str(15),
            Some("0"),
            "pid {pid}: no jobs of another session"
        );
        assert_eq!(
            reply.field_str(16),
            Some(""),
            "pid {pid}: no exit of another session"
        );
    }
}
