//! CLI coverage: every `flazsh-ctl` subcommand against a real daemon on a private TMPDIR and socket:
//! success, daemon-down and bad-argument paths. `history-picker` needs a terminal (its pty
//! regressions are the ignored tests in `src/history_picker.rs`), so here it is checked for the
//! argument and no-terminal failures only; `forget`'s erase path needs a terminal too (its
//! confirm reads `/dev/tty`), so only the cancelled pick is checked. Never touches the live
//! socket or database.
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use flazsh::framing::{encode, Parser};
use flazsh_history::{Event, EventKind, History};

const CTL: &str = env!("CARGO_BIN_EXE_flazsh-ctl");

fn scratch(tag: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Short path: sun_path is limited to 104 bytes.
    let dir = std::env::temp_dir().join(format!("fz-ctl-{}-{n}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The daemon binary sits beside `flazsh-ctl`; build it once if a `-p flazsh-ctl` run skipped it.
fn daemon_binary() -> PathBuf {
    let beside = Path::new(CTL).with_file_name("flazsh");
    if !beside.exists() {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let status = Command::new(cargo)
            .args(["build", "--locked", "-p", "flazsh", "--bin", "flazsh"])
            .status()
            .unwrap();
        assert!(status.success(), "building the flazsh daemon failed");
    }
    assert!(
        beside.exists(),
        "daemon binary missing: {}",
        beside.display()
    );
    beside
}

fn seed(database: &Path) {
    let mut history = History::open(database).unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        - 3_600_000;
    let mut events = Vec::new();
    for (i, command) in [("git status", 9u64), ("git stash", 3), ("cargo test", 4)]
        .iter()
        .flat_map(|(command, count)| (0..*count).map(move |_| *command))
        .enumerate()
    {
        let begin = 2 * i as u64 + 1;
        events.push(Event {
            session: "ctl-seed".into(),
            sequence: begin,
            kind: EventKind::Begin {
                command: command.as_bytes().to_vec(),
                host: b"host".to_vec(),
                directory: b"/project".to_vec(),
                started: now_ms + i as i64,
            },
        });
        events.push(Event {
            session: "ctl-seed".into(),
            sequence: begin + 1,
            kind: EventKind::End {
                begin_sequence: begin,
                exit_status: 0,
                finished: now_ms + 500 + i as i64,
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
    database: PathBuf,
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
        let dir = scratch("daemon");
        let database = dir.join("history.db");
        seed(&database);
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let socket = dir.join(format!("flazsh-{uid}.sock"));
        let child = Command::new(daemon_binary())
            .env("TMPDIR", &dir)
            .env("FLAZSH_LOCK", dir.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &database)
            .env("FLAZSH_HISTORY_MODE", "read-write")
            .env("FLAZSH_STATUS", "on")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self {
            child,
            dir,
            database,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while UnixStream::connect(&socket).is_err() {
            assert!(Instant::now() < deadline, "daemon socket never appeared");
            std::thread::sleep(Duration::from_millis(20));
        }
        // The index builds in the background: wait until RECENT answers.
        let deadline = Instant::now() + Duration::from_secs(30);
        while daemon.ctl(&["complete", "git"]).status.code() != Some(0) {
            assert!(Instant::now() < deadline, "history never became ready");
            std::thread::sleep(Duration::from_millis(100));
        }
        daemon.visit(b"/project/flazsh");
        daemon
    }

    /// Record a directory visit over the wire, as the shell module does.
    fn visit(&self, directory: &[u8]) {
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let mut stream = UnixStream::connect(self.dir.join(format!("flazsh-{uid}.sock"))).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut parser = Parser::new(64 * 1024);
        for (reqid, op, fields) in [
            (1u64, "HELLO", vec![&b"1"[..], b"prompt", b"1", b"/"]),
            (2, "VISIT", vec![directory, b"1700000000000"]),
        ] {
            let mut all: Vec<&[u8]> = vec![b"ctl-visit", b"0", b"0", b"0"];
            all.extend(fields);
            let mut out = Vec::new();
            encode(&mut out, reqid, op, &all);
            stream.write_all(&out).unwrap();
            let mut got = false;
            let mut bytes = [0; 4096];
            while !got {
                // A read with a timeout is not restarted after a signal, so it is retried here.
                let n = match stream.read(&mut bytes) {
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    read => read.unwrap(),
                };
                assert!(n > 0, "daemon closed during {op}");
                parser
                    .feed(&bytes[..n], |f| got |= f.reqid == reqid)
                    .unwrap();
            }
        }
    }

    fn ctl(&self, args: &[&str]) -> Output {
        ctl_in(&self.dir, &self.database, args)
    }
}

/// Run `flazsh-ctl` with TMPDIR (so the socket path) and HOME confined to `dir`.
fn ctl_in(dir: &Path, database: &Path, args: &[&str]) -> Output {
    Command::new(CTL)
        .args(args)
        .env_remove("FLAZSH_SOCKET")
        .env("TMPDIR", dir)
        .env("HOME", dir)
        .env("FLAZSH_HISTORY_DB", database)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// A TMPDIR with no daemon: every socket subcommand must fail cleanly (exit 2 / error), not hang.
fn down() -> (PathBuf, PathBuf) {
    let dir = scratch("down");
    let database = dir.join("history.db");
    (dir, database)
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn complete_and_recent_succeed_report_nothing_and_reject_bad_arguments() {
    let daemon = Daemon::start();
    let found = daemon.ctl(&["complete", "git", "s"]);
    assert_eq!(found.status.code(), Some(0), "{}", stderr(&found));
    let text = stdout(&found);
    let candidates: Vec<&str> = text.split('\0').filter(|c| !c.is_empty()).collect();
    assert!(
        candidates.iter().all(|c| c.starts_with("git s")),
        "{candidates:?}"
    );
    assert!(stdout(&found).ends_with('\0'), "NUL-terminated");

    let none = daemon.ctl(&["complete", "zzz-no-such-command"]);
    assert_eq!(none.status.code(), Some(1), "no match is exit 1");
    assert!(none.stdout.is_empty());

    let empty = daemon.ctl(&["complete"]);
    assert_eq!(empty.status.code(), Some(2));
    assert!(
        stderr(&empty).starts_with("usage: flazsh-ctl complete <prefix...>"),
        "{}",
        stderr(&empty)
    );
    let long = "x".repeat(513);
    assert_eq!(daemon.ctl(&["complete", &long]).status.code(), Some(2));

    let recent = daemon.ctl(&["recent"]);
    assert_eq!(
        recent.status.code(),
        Some(0),
        "an empty prefix lists recent commands"
    );
    assert!(stdout(&recent).contains("git status"));
}

#[test]
fn jump_finds_a_visited_directory_and_reports_misses_and_bad_arguments() {
    let daemon = Daemon::start();
    // `/project/flazsh` (visited in start) does not exist here: it is never returned.
    let keep = daemon.dir.join("work/flazsh-keep");
    let gone = daemon.dir.join("work/flazsh-gone");
    std::fs::create_dir_all(&keep).unwrap();
    std::fs::create_dir_all(&gone).unwrap();
    for directory in [&gone, &gone, &keep] {
        daemon.visit(directory.as_os_str().as_bytes());
    }
    let found = daemon.ctl(&["jump", "flazsh"]);
    assert_eq!(found.status.code(), Some(0), "{}", stderr(&found));
    assert_eq!(found.stdout, [gone.as_os_str().as_bytes(), b"\0"].concat());
    // A removed directory (a deleted worktree) yields the next match, not a failing cd.
    std::fs::remove_dir(&gone).unwrap();
    let found = daemon.ctl(&["jump", "flazsh"]);
    assert_eq!(found.status.code(), Some(0), "{}", stderr(&found));
    assert_eq!(found.stdout, [keep.as_os_str().as_bytes(), b"\0"].concat());
    let only_gone = daemon.ctl(&["jump", "flazsh-gone"]);
    assert_eq!(only_gone.status.code(), Some(1), "{}", stderr(&only_gone));
    let miss = daemon.ctl(&["jump", "no-such-directory-anywhere"]);
    assert_eq!(miss.status.code(), Some(1));
    assert!(miss.stdout.is_empty());
    let long = "d".repeat(4097);
    let bad = daemon.ctl(&["jump", &long]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(stderr(&bad).contains("query too long"), "{}", stderr(&bad));
}

#[test]
fn status_line_prints_the_daemons_cached_state() {
    let daemon = Daemon::start();
    let line = daemon.ctl(&["status-line", "/project/flazsh"]);
    assert_eq!(line.status.code(), Some(0), "{}", stderr(&line));
    assert!(stdout(&line).starts_with("flazsh"), "{}", stdout(&line));
}

#[test]
fn hello_ping_and_path_work_against_the_daemon() {
    let daemon = Daemon::start();
    let hello = daemon.ctl(&["hello"]);
    assert_eq!(hello.status.code(), Some(0));
    assert!(stdout(&hello).contains("caps="), "{}", stdout(&hello));
    let ping = daemon.ctl(&["ping", "n42"]);
    assert!(
        stdout(&ping).contains("PONG nonce=n42"),
        "{}",
        stdout(&ping)
    );
    let path = daemon.ctl(&["path"]);
    assert!(stdout(&path).trim().ends_with(".sock"));
    assert!(stdout(&path).starts_with(daemon.dir.to_str().unwrap()));
}

/// Override: `FLAZSH_SOCKET` is the one override. A daemon given it (and `FLAZSH_LOCK`) listens
/// there, `flazsh-ctl path` prints it, and a connect with it reaches that daemon — while the
/// daemon's default `$TMPDIR` socket is never created.
#[test]
fn socket_override_path_and_connect_follow_the_override() {
    // The daemon's default TMPDIR (where the default socket would land) and the override dir.
    let home = scratch("ovh");
    let override_dir = scratch("ovs");
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let socket = override_dir.join("custom.sock");
    let mut child = Command::new(daemon_binary())
        .env("TMPDIR", &home)
        .env("FLAZSH_SOCKET", &socket)
        .env("FLAZSH_LOCK", override_dir.join("daemon.lock"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while UnixStream::connect(&socket).is_err() {
        assert!(Instant::now() < deadline, "override socket never appeared");
        std::thread::sleep(Duration::from_millis(20));
    }

    let run = |args: &[&str]| -> Output {
        Command::new(CTL)
            .args(args)
            .env("FLAZSH_SOCKET", &socket)
            .env("TMPDIR", &home)
            .env("HOME", &home)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let path = run(&["path"]);
    assert_eq!(
        stdout(&path).trim(),
        socket.to_str().unwrap(),
        "path must print the override"
    );
    let ping = run(&["ping", "ov42"]);
    assert!(
        stdout(&ping).contains("PONG nonce=ov42"),
        "connect must reach the override: {}",
        stdout(&ping)
    );
    assert!(
        !home.join(format!("flazsh-{uid}.sock")).exists(),
        "daemon touched the default socket path"
    );

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&override_dir);
}

#[test]
fn socket_subcommands_fail_cleanly_when_the_daemon_is_down() {
    let (dir, database) = down();
    for args in [
        vec!["complete", "git"],
        vec!["recent"],
        vec!["jump", "proj"],
    ] {
        let output = ctl_in(&dir, &database, &args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            stderr(&output).contains("is the daemon running?"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    for args in [vec!["status-line", "/p"], vec!["hello"], vec!["ping"]] {
        let output = ctl_in(&dir, &database, &args);
        assert!(!output.status.success(), "{args:?}");
        assert!(
            stderr(&output).contains("is the daemon running?"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn dashboard_serves_a_page_and_rejects_bad_arguments() {
    let daemon = Daemon::start();
    let bad = daemon.ctl(&["dashboard", "--nope"]);
    assert!(!bad.status.success());
    assert!(
        stderr(&bad).contains("usage: flazsh-ctl dashboard"),
        "{}",
        stderr(&bad)
    );

    let mut child = Command::new(CTL)
        .arg("dashboard")
        .env("TMPDIR", &daemon.dir)
        .env("HOME", &daemon.dir)
        .env("FLAZSH_HISTORY_DB", &daemon.database)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    let mut url = String::new();
    lines.read_line(&mut url).unwrap();
    let url = url.trim().to_string();
    let rest = url.strip_prefix("http://127.0.0.1:").expect(&url);
    let (port, path) = rest.split_once('/').unwrap();
    let mut stream = std::net::TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "GET /{path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "{}",
        &response[..response.len().min(200)]
    );
    assert!(response.to_lowercase().contains("<html"), "an HTML page");
}

#[test]
fn dashboard_without_a_history_database_fails() {
    let (dir, _) = down();
    let output = Command::new(CTL)
        .arg("dashboard")
        .env("TMPDIR", &dir)
        .env("HOME", &dir)
        .env_remove("FLAZSH_HISTORY_DB")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("no history database"),
        "{}",
        stderr(&output)
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A stand-in `fzf` that answers like a user pressing ESC (cancelling): it exits 130
/// without reading stdin, so the loader's write meets a closed pipe. `forget` must
/// swallow that (SIGPIPE ignored for the write) and still exit 1.
fn fake_fzf(dir: &Path) -> PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let path = bin.join("fzf");
    std::fs::write(&path, "#!/bin/sh\nexit 130\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn forget_with_path(dir: &Path, database: &Path, path: &str) -> Output {
    Command::new(CTL)
        .arg("forget")
        .env("TMPDIR", dir)
        .env("HOME", dir)
        .env("FLAZSH_HISTORY_DB", database)
        .env("PATH", path)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn forget_reports_missing_database_missing_fzf_and_a_cancelled_pick() {
    let dir = scratch("forget");
    let missing = dir.join("absent.db");
    let output = forget_with_path(&dir, &missing, "/usr/bin:/bin");
    assert!(!output.status.success());
    assert!(stderr(&output).contains("open"), "{}", stderr(&output));

    let database = dir.join("history.db");
    seed(&database);
    let nofzf = forget_with_path(&dir, &database, &dir.join("empty").to_string_lossy());
    assert!(!nofzf.status.success());
    assert!(
        stderr(&nofzf).contains("forget needs fzf"),
        "{}",
        stderr(&nofzf)
    );

    let cancelled = forget_with_path(&dir, &database, &fake_fzf(&dir).to_string_lossy());
    assert_eq!(cancelled.status.code(), Some(1), "ESC forgets nothing");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn history_picker_rejects_bad_arguments_and_needs_a_terminal() {
    let (dir, database) = down();
    let usage = ctl_in(&dir, &database, &["history-picker", "--bogus"]);
    assert!(!usage.status.success());
    assert!(
        stderr(&usage).contains("usage: flazsh-ctl history-picker"),
        "{}",
        stderr(&usage)
    );
    let long = "q".repeat(4097);
    let too_long = ctl_in(&dir, &database, &["history-picker", "--query", &long]);
    assert!(!too_long.status.success());
    assert!(
        stderr(&too_long).contains("exceeds 4096"),
        "{}",
        stderr(&too_long)
    );
    // No controlling terminal, no picker: an error, never a hang or a half-drawn screen.
    let no_tty = ctl_in(&dir, &database, &["history-picker"]);
    assert!(!no_tty.status.success());
    assert!(no_tty.stdout.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// CLI contract: help exits 0 on stdout, errors name their subcommand, `send` prints text and the
/// daemon's reason, and a closed pipe ends the process quietly instead of panicking.
#[test]
fn help_send_errors_and_closed_pipes_are_polished() {
    let daemon = Daemon::start();
    for flag in ["--help", "-h", "help"] {
        let help = daemon.ctl(&[flag]);
        assert_eq!(help.status.code(), Some(0), "{flag}");
        for name in ["history-picker", "detail", "send"] {
            assert!(stdout(&help).contains(name), "{flag}: {}", stdout(&help));
        }
    }
    let stats = daemon.ctl(&["send", "STATS"]);
    assert_eq!(stats.status.code(), Some(0), "{}", stderr(&stats));
    assert!(
        stdout(&stats).starts_with("op=STATS_RESULT fields=[\""),
        "{}",
        stdout(&stats)
    );
    let refused = daemon.ctl(&["send", "NOSUCHOP"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).starts_with("flazsh-ctl send: daemon refused NOSUCHOP: "),
        "{}",
        stderr(&refused)
    );
    let recent = daemon.ctl(&["recent", "--bogus-flag-that-fails", "x"]);
    assert!(
        !stderr(&recent).contains("flazsh complete:"),
        "{}",
        stderr(&recent)
    );
    let mut child = Command::new(CTL)
        .arg("metrics")
        .env_remove("FLAZSH_SOCKET")
        .env("TMPDIR", &daemon.dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let status = child.wait().unwrap();
    assert_ne!(
        status.code(),
        Some(101),
        "metrics panicked on a closed pipe"
    );
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert!(!err.contains("panicked"), "{err}");
}

#[test]
fn version_and_usage_errors_share_one_form_without_a_daemon() {
    let dir = scratch("usage");
    let database = dir.join("history.db");
    let version = ctl_in(&dir, &database, &["--version"]);
    assert_eq!(version.status.code(), Some(0));
    assert_eq!(
        stdout(&version).trim(),
        format!("flazsh-ctl {}", env!("CARGO_PKG_VERSION"))
    );
    for (args, form) in [
        (vec!["jump"], "usage: flazsh-ctl jump <term...>"),
        (vec!["complete"], "usage: flazsh-ctl complete <prefix...>"),
        (vec!["detail"], "usage: flazsh-ctl detail <history-id>"),
        (
            vec!["status-line", "/p", "12", "extra"],
            "usage: flazsh-ctl status-line",
        ),
        (
            vec!["status-line", "/p", "pid"],
            "usage: flazsh-ctl status-line",
        ),
        (vec!["no-such-subcommand"], "usage: flazsh-ctl hello"),
    ] {
        let output = ctl_in(&dir, &database, &args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).starts_with(form),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn dashboard_with_a_missing_database_fails_at_startup_naming_it() {
    let dir = scratch("dash-missing");
    let missing = dir.join("no-such/history.db");
    let output = Command::new(CTL)
        .arg("dashboard")
        .env("TMPDIR", &dir)
        .env("HOME", &dir)
        .env("FLAZSH_HISTORY_DB", &missing)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        !stdout(&output).contains("http://"),
        "no URL to a page that can only fail: {}",
        stdout(&output)
    );
    assert!(
        stderr(&output).contains(&missing.display().to_string()),
        "{}",
        stderr(&output)
    );
    let _ = std::fs::remove_dir_all(dir);
}
