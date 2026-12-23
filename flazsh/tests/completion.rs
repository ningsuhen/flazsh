//! The COMPLETION op against the real daemon on a private TMPDIR and a seeded temp history DB:
//! capability, ranking, bounds, malformed frames, and the Tab-time latency budget (interactive targets,
//! 20x in debug builds). Never touches the live socket or database.
mod support;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use flazsh::framing::{encode, Frame, Parser};
use flazsh::transport::MAX_FRAME;
use flazsh_history::{Event, EventKind, History};

const TOKEN: &[u8] = b"completion-token";
const SESSION: &str = "completion-seed";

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

/// `count` occurrences of each command, oldest first, as completed successful commands.
fn seed(database: &Path, commands: &[(String, u32)]) {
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
                    command: command.clone().into_bytes(),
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
    fn start(commands: &[(String, u32)]) -> Self {
        // Short path: sun_path is limited to 104 bytes.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("fz-comp-{}-{n}", std::process::id()));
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
    next: u64,
    welcome: Frame,
}

impl Client {
    fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut client = Self {
            stream,
            parser: Parser::new(MAX_FRAME),
            next: 1,
            welcome: Frame {
                reqid: 0,
                op: String::new(),
                fields: Vec::new(),
            },
        };
        client.welcome = client.call("HELLO", &[b"1", b"prompt", b"1", b"/fixture"]);
        assert_eq!(client.welcome.op, "HELLO_ACK");
        client
    }

    fn call(&mut self, op: &str, fields: &[&[u8]]) -> Frame {
        let mut all: Vec<&[u8]> = vec![TOKEN, b"0", b"0", b"0"];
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

    fn complete(&mut self, prefix: &str, limit: &str) -> Vec<String> {
        let reply = self.call("COMPLETION", &[prefix.as_bytes(), limit.as_bytes()]);
        assert_eq!(reply.op, "COMPLETION_RESULT", "{reply:?}");
        let count: usize = reply.field_str(4).unwrap().parse().unwrap();
        assert_eq!(reply.fields.len(), 5 + count, "count matches candidates");
        reply.fields[5..]
            .iter()
            .map(|field| String::from_utf8(field.clone()).unwrap())
            .collect()
    }
}

fn corpus() -> Vec<(String, u32)> {
    let mut commands = vec![
        ("git status".to_string(), 9),
        ("git stash".to_string(), 3),
        ("git switch main".to_string(), 2),
        ("cargo test -p flazsh".to_string(), 4),
    ];
    for i in 0..1500 {
        commands.push((format!("cargo build --package crate{i}"), 2));
        commands.push((format!("ssh host{i} uptime"), 2));
    }
    commands
}

/// The index builds in the background after the daemon starts: wait for the first answer.
fn ready(client: &mut Client) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while client.complete("git s", "5").is_empty() {
        assert!(Instant::now() < deadline, "completion never became ready");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn percentile(sorted: &[Duration], percent: usize) -> Duration {
    sorted[(sorted.len() - 1) * percent / 100]
}

#[test]
fn completion_ranks_history_and_stays_within_its_bounds() {
    let fixture = Fixture::start(&corpus());
    let mut client = Client::connect(&fixture.socket);
    let caps = client.welcome.field_str(5).unwrap().to_string();
    assert!(caps.split(',').any(|cap| cap == "completion"), "{caps}");
    ready(&mut client);

    let candidates = client.complete("git s", "5");
    assert_eq!(candidates[0], "git status", "most used and recent first");
    assert!(candidates
        .iter()
        .all(|c| c.starts_with("git s") && c.len() > 5));
    assert!(candidates.contains(&"git stash".to_string()));
    assert!(candidates.contains(&"git switch main".to_string()));
    // The limit bounds the list; an oversized limit is clamped to 16.
    assert_eq!(client.complete("git s", "2").len(), 2);
    assert!(client.complete("cargo build", "1000").len() <= 16);
    // Nothing to offer is an empty list, never an error; so is an empty or exact-only prefix.
    assert!(client.complete("zzz-no-such", "5").is_empty());
    assert!(client.complete("", "5").is_empty());
    assert!(client.complete("git status", "5").is_empty());
    assert!(client.complete("git s", "0").is_empty());
    // A malformed request is an ERROR and the connection survives.
    let bad = client.call("COMPLETION", &[b"git s"]);
    assert_eq!(bad.op, "ERROR");
    assert_eq!(client.complete("git s", "1"), ["git status"]);
}

#[test]
fn completion_latency_meets_the_suggestion_budget() {
    let fixture = Fixture::start(&corpus());
    let mut client = Client::connect(&fixture.socket);
    ready(&mut client);
    let scale: u32 = if cfg!(debug_assertions) { 20 } else { 1 };
    let mut samples = Vec::new();
    for round in 0..300 {
        let prefix = ["git s", "cargo b", "ssh host1", "cargo test"][round % 4];
        let started = Instant::now();
        let found = client.complete(prefix, "8");
        samples.push(started.elapsed());
        assert!(!found.is_empty(), "{prefix}");
    }
    samples.sort();
    let (p50, p99) = (percentile(&samples, 50), percentile(&samples, 99));
    // A median with headroom; the p99 of 300 samples is the third-worst, so a busy host's
    // scheduler hiccup lands in it: allow three times the budget.
    assert!(p50 < Duration::from_millis(2) * scale, "p50 {p50:?}");
    assert!(p99 < Duration::from_millis(15) * scale, "p99 {p99:?}");
}
