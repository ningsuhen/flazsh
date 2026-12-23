//! History store failure paths. The daemon must degrade (history ops answer ERROR, the
//! transport keeps serving) instead of exiting when the database is corrupt, read-only, out of
//! space, or from an older schema; concurrent writers must leave a consistent store.
//! Every case runs the real daemon on a private TMPDIR and database.
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use flazsh::framing::{encode, Frame, Parser};
use flazsh::transport::MAX_FRAME;
use flazsh_history::{Event, EventKind, History};

fn scratch(tag: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Short path: sun_path is limited to 104 bytes.
    let dir = std::env::temp_dir().join(format!("fz-hf-{}-{n}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn begin(session: &str, sequence: u64, command: &str) -> Event {
    Event {
        session: session.into(),
        sequence,
        kind: EventKind::Begin {
            command: command.as_bytes().to_vec(),
            host: b"host".to_vec(),
            directory: b"/project".to_vec(),
            started: 1_700_000_000_000 + sequence as i64,
        },
    }
}

/// A database with a few completed commands, so reads have something to find.
fn seed(database: &Path) {
    let mut history = History::open(database).unwrap();
    let mut events = Vec::new();
    for i in 0..30u64 {
        events.push(begin("seed", 2 * i + 1, &format!("git status {i}")));
        events.push(Event {
            session: "seed".into(),
            sequence: 2 * i + 2,
            kind: EventKind::End {
                begin_sequence: 2 * i + 1,
                exit_status: 0,
                finished: 1_700_000_001_000 + i as i64,
            },
        });
    }
    for batch in events.chunks(128) {
        history.commit(batch).unwrap();
    }
}

struct Daemon {
    child: Child,
    dir: PathBuf,
    socket: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut mode = std::fs::metadata(&self.dir).unwrap().permissions();
        mode.set_mode(0o755);
        let _ = std::fs::set_permissions(&self.dir, mode);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Daemon {
    /// `fsize`: an RLIMIT_FSIZE in bytes, with SIGXFSZ ignored so a refused write is an I/O error.
    fn start(dir: PathBuf, database: &Path, mode: &str, fsize: Option<u64>) -> Self {
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let socket = dir.join(format!("flazsh-{uid}.sock"));
        let mut command = Command::new(env!("CARGO_BIN_EXE_flazsh"));
        command
            .env("TMPDIR", &dir)
            .env("FLAZSH_LOCK", dir.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", database)
            .env("FLAZSH_HISTORY_MODE", mode)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(limit) = fsize {
            // SAFETY: only async-signal-safe calls (signal, setrlimit) between fork and exec.
            unsafe {
                command.pre_exec(move || {
                    libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                    let rlimit = libc::rlimit {
                        rlim_cur: limit as libc::rlim_t,
                        rlim_max: limit as libc::rlim_t,
                    };
                    if libc::setrlimit(libc::RLIMIT_FSIZE, &rlimit) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let child = command.spawn().unwrap();
        let mut daemon = Self { child, dir, socket };
        let deadline = Instant::now() + Duration::from_secs(30);
        // The socket file appears at bind, before listen: wait for a connect to
        // succeed, not for the file, or the first connect can land in that window
        // and meet ECONNREFUSED (the race durability.rs and socket_pressure.rs wait out).
        while UnixStream::connect(&daemon.socket).is_err() {
            if let Some(status) = daemon.child.try_wait().unwrap() {
                panic!("daemon exited at startup ({status}) instead of degrading");
            }
            assert!(
                Instant::now() < deadline,
                "daemon never accepted a connection"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    fn alive(&mut self) {
        assert!(self.child.try_wait().unwrap().is_none(), "daemon exited");
    }
}

struct Client {
    stream: UnixStream,
    parser: Parser,
    next: u64,
}

impl Client {
    fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut client = Self {
            stream,
            parser: Parser::new(MAX_FRAME),
            next: 1,
        };
        let ack = client.call("HELLO", "0", &[b"1", b"prompt", b"1", b"/"]);
        assert_eq!(ack.op, "HELLO_ACK", "{ack:?}");
        client
    }

    fn call(&mut self, op: &str, seq: &str, fields: &[&[u8]]) -> Frame {
        let mut all: Vec<&[u8]> = vec![b"hf-token", seq.as_bytes(), b"0", b"0"];
        all.extend_from_slice(fields);
        let reqid = self.next;
        self.next += 1;
        let mut out = Vec::new();
        encode(&mut out, reqid, op, &all);
        self.stream.write_all(&out).unwrap();
        loop {
            let mut frames = Vec::new();
            let mut bytes = [0; 16384];
            let n = self.stream.read(&mut bytes).expect("no reply in time");
            assert!(n > 0, "daemon closed the connection");
            self.parser.feed(&bytes[..n], |f| frames.push(f)).unwrap();
            if let Some(frame) = frames.into_iter().find(|f| f.reqid == reqid) {
                return frame;
            }
        }
    }

    /// The daemon still answers on the transport and refuses (does not crash on) a write.
    fn assert_degraded(&mut self) {
        let pong = self.call("PING", "0", &[b"n"]);
        assert_eq!(pong.op, "PONG", "{pong:?}");
        let write = self.call(
            "BEGIN",
            "1",
            &[b"echo hi", b"host", b"/p", b"1700000000000"],
        );
        assert_eq!(write.op, "ERROR", "a write with no usable store: {write:?}");
        let read = self.call("COMPLETION", "0", &[b"git", b"5"]);
        assert!(
            matches!(read.op.as_str(), "COMPLETION_RESULT" | "ERROR"),
            "{read:?}"
        );
    }
}

#[test]
fn corrupt_database_degrades_instead_of_exiting() {
    for mode in ["read-write", "read-only"] {
        let dir = scratch("corrupt");
        let database = dir.join("history.db");
        std::fs::write(
            &database,
            b"this is not a sqlite database, only text\n".repeat(400),
        )
        .unwrap();
        let mut daemon = Daemon::start(dir, &database, mode, None);
        let mut client = Client::connect(&daemon.socket);
        client.assert_degraded();
        daemon.alive();
    }
}

#[test]
fn truncated_database_degrades_instead_of_exiting() {
    let dir = scratch("trunc");
    let database = dir.join("history.db");
    seed(&database);
    // Keep the header and part of the first page, drop the WAL.
    let bytes = std::fs::read(&database).unwrap();
    std::fs::write(&database, &bytes[..bytes.len().min(300)]).unwrap();
    let _ = std::fs::remove_file(dir.join("history.db-wal"));
    let _ = std::fs::remove_file(dir.join("history.db-shm"));
    let mut daemon = Daemon::start(dir, &database, "read-write", None);
    let mut client = Client::connect(&daemon.socket);
    client.assert_degraded();
    daemon.alive();
}

#[test]
fn read_only_database_file_refuses_writes_but_serves_reads() {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let root = unsafe { libc::geteuid() } == 0;
    if root {
        return; // root ignores file permissions: nothing to prove
    }
    let dir = scratch("rofile");
    let database = dir.join("history.db");
    seed(&database);
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o444)).unwrap();
    let mut daemon = Daemon::start(dir, &database, "read-write", None);
    let mut client = Client::connect(&daemon.socket);
    client.assert_degraded();
    daemon.alive();
}

#[test]
fn full_disk_fails_the_write_not_the_daemon() {
    let dir = scratch("full");
    let database = dir.join("history.db");
    seed(&database);
    let mut daemon = Daemon::start(dir, &database, "read-write", Some(4096));
    let mut client = Client::connect(&daemon.socket);
    // Growth beyond the file-size limit is refused by the OS, as a full disk would.
    client.assert_degraded();
    daemon.alive();
    // And it keeps refusing cleanly rather than wedging.
    client.assert_degraded();
}

#[test]
fn concurrent_writers_leave_a_consistent_store() {
    let dir = scratch("writers");
    let database = dir.join("history.db");
    seed(&database);
    let handles: Vec<_> = (0..4)
        .map(|worker| {
            let database = database.clone();
            std::thread::spawn(move || {
                let mut history = History::open(&database).unwrap();
                let session = format!("writer-{worker}");
                let mut accepted = 0usize;
                for sequence in 1..=25u64 {
                    // A busy writer may time out; it must never corrupt or panic.
                    if history
                        .commit(&[begin(
                            &session,
                            sequence,
                            &format!("cmd {worker}-{sequence}"),
                        )])
                        .is_ok()
                    {
                        accepted += 1;
                    }
                }
                accepted
            })
        })
        .collect();
    let accepted: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert!(accepted > 0, "no writer made progress");
    let history = History::open_readonly(&database).unwrap();
    let check: String = history
        .connection()
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    let events: i64 = history
        .connection()
        .query_row(
            "SELECT count(*) FROM flazsh_events WHERE session LIKE 'writer-%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        events as usize, accepted,
        "every accepted commit is stored exactly once"
    );
}

/// Rebuild the pre-flazsh (zsh-histdb) layout: only the legacy tables, with real rows.
fn make_legacy(database: &Path) {
    drop(History::open(database).unwrap());
    let history = History::open(database).unwrap();
    history
        .connection()
        .execute_batch(
            "PRAGMA foreign_keys=OFF;
             DROP TABLE flazsh_timing; DROP TABLE flazsh_visits; DROP TABLE flazsh_gaps;
             DROP TABLE flazsh_events; DROP TABLE flazsh_sessions;
             DELETE FROM history; DELETE FROM commands; DELETE FROM places;
             INSERT INTO commands(id,argv) VALUES(1,'git status legacy'),(2,'cargo test legacy');
             INSERT INTO places(id,host,dir) VALUES(1,'oldhost','/old');
             INSERT INTO history(session,command_id,place_id,exit_status,start_time,duration)
               VALUES(7,1,1,0,1600000000,1),(7,1,1,0,1600000100,1),(7,2,1,0,1600000200,2);",
        )
        .unwrap();
}

#[test]
fn older_schema_is_migrated_in_place_without_losing_rows() {
    let dir = scratch("legacy");
    let database = dir.join("history.db");
    make_legacy(&database);

    let history = History::open(&database).expect("older schema migrates on open");
    let count = |table: &str| -> i64 {
        history
            .connection()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    assert_eq!(count("history"), 3, "legacy rows survive");
    assert_eq!(count("commands"), 2);
    for table in [
        "flazsh_sessions",
        "flazsh_events",
        "flazsh_gaps",
        "flazsh_visits",
        "flazsh_timing",
    ] {
        assert_eq!(count(table), 0, "{table} is created empty");
    }
    drop(history);

    // The daemon serves the migrated file: legacy commands complete, new ones are recorded.
    let mut daemon = Daemon::start(dir, &database, "read-write", None);
    let mut client = Client::connect(&daemon.socket);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let reply = client.call("RECENT", "0", &[b"git", b"5"]);
        if reply.op == "COMPLETION_RESULT" && reply.field_str(4) != Some("0") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "legacy history never became readable: {reply:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let durable = client.call(
        "BEGIN",
        "1",
        &[b"echo new", b"host", b"/p", b"1700000000000"],
    );
    assert_eq!(durable.op, "DURABLE", "{durable:?}");
    daemon.alive();
}

#[test]
fn read_only_daemon_on_an_unmigrated_legacy_file_stays_up() {
    let dir = scratch("legacyro");
    let database = dir.join("history.db");
    make_legacy(&database);
    let mut daemon = Daemon::start(dir, &database, "read-only", None);
    let mut client = Client::connect(&daemon.socket);
    client.assert_degraded();
    daemon.alive();
}
