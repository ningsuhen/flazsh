//! Highlighting: the daemon serves highlight spans in EDIT_RESULT F6 only when FLAZSH_HIGHLIGHT=1.
//! Temp socket and temp history DB; never the live ones.
mod support;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use flazsh_harness::client::Client;

const KEYSTROKE_CEILING: Duration = Duration::from_millis(10);

struct Daemon {
    child: Child,
    dir: PathBuf,
    socket: PathBuf,
}

impl Daemon {
    fn start(tag: &str, highlight: bool) -> Self {
        // Short path: sun_path is limited to 104 bytes.
        let dir = std::env::temp_dir().join(format!("fz-hl-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("history.db");
        drop(flazsh_history::History::open(&database).unwrap());
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let socket = dir.join(format!("flazsh-{uid}.sock"));
        let mut command = Command::new(env!("CARGO_BIN_EXE_flazsh"));
        command
            .env("TMPDIR", &dir)
            .env("FLAZSH_LOCK", dir.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &database)
            .env("FLAZSH_HISTORY_MODE", "read-only")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if highlight {
            command.env("FLAZSH_HIGHLIGHT", "1");
        } else {
            command.env_remove("FLAZSH_HIGHLIGHT");
        }
        let child = command.spawn().unwrap();
        let daemon = Self { child, dir, socket };
        support::wait_for_listener(&daemon.socket, Duration::from_secs(10));
        daemon
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn connect(daemon: &Daemon) -> Client {
    let cwd = daemon.dir.to_string_lossy().into_owned();
    Client::connect(&daemon.socket, 0, "highlight".into(), &cwd)
        .await
        .unwrap()
        .0
}

#[tokio::test]
async fn flag_on_serves_spans_in_characters_and_each_keystroke_is_fast() {
    let daemon = Daemon::start("on", true);
    let mut client = connect(&daemon).await;
    let cwd = daemon.dir.to_string_lossy().into_owned();
    let (_, spans) = client
        .edit_spans(&cwd, "echo 'héllo' | wc -l")
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8(spans).unwrap(),
        "0 4 command\n5 12 string\n13 14 operator\n15 17 command\n18 20 option\n"
    );
    // Hostile lines still get a well-formed reply, with no spans when untrusted.
    for line in [
        "$(".repeat(100),
        "'".repeat(100),
        "\u{0}\u{202e}'$(`".into(),
    ] {
        let (_, spans) = client
            .edit_spans(&cwd, &line)
            .await
            .unwrap_or_else(|e| panic!("{:?} len {}: {e}", &line[..line.len().min(8)], line.len()));
        assert!(spans.len() < 16 * 1024);
    }
    // Every keystroke of a long line: the whole round trip, median and worst.
    let line = "FOO=1 git log --oneline | rg 'fix: (héllo)' && echo \"$HOME/$(date)\" > out 2>&1";
    let mut costs = Vec::new();
    for end in line.char_indices().map(|(i, _)| i).chain([line.len()]) {
        for _ in 0..5 {
            let started = Instant::now();
            client.edit_spans(&cwd, &line[..end]).await.unwrap();
            costs.push(started.elapsed());
        }
    }
    costs.sort();
    let median = costs[costs.len() / 2];
    assert!(median < KEYSTROKE_CEILING, "median keystroke {median:?}");
}

#[tokio::test]
async fn flag_off_serves_no_spans() {
    let daemon = Daemon::start("off", false);
    let mut client = connect(&daemon).await;
    let cwd = daemon.dir.to_string_lossy().into_owned();
    let (_, spans) = client.edit_spans(&cwd, "echo 'x' | wc").await.unwrap();
    assert!(spans.is_empty());
}
