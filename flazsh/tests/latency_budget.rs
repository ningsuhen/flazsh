//! The real daemon on a private TMPDIR, a synthetic fixture history database and a temp
//! socket (never the live ones): the median round trip for a ping, a prompt and a suggestion
//! (EDIT, suggestions) must stay within ten times the design budget (0.25 ms prompt, 1 ms suggestion;
//! ping is the transport floor). The median, not the tail, so a loaded CI runner cannot flake
//! it; a real regression (a fork, a lock, a scan on the hot path) costs far more than 10x.
//! Tails are measured by `flazsh-harness`, not asserted. A small fixture runs in CI; a large
//! one runs under `--ignored`.
mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use flazsh_harness::client::Client;
use flazsh_history::{Event, EventKind, History};

const SAMPLES: usize = 300;
const PING_CEILING: Duration = Duration::from_micros(2500);
const PROMPT_CEILING: Duration = Duration::from_micros(2500);
const EDIT_CEILING: Duration = Duration::from_micros(10_000);
const SMALL_FIXTURE: usize = 2_000;
const LARGE_FIXTURE: usize = 20_000;

struct Daemon {
    child: Child,
    dir: PathBuf,
}

impl Daemon {
    fn start(commands: usize) -> (Self, PathBuf) {
        // Short path: sun_path is limited to 104 bytes.
        let dir = std::env::temp_dir().join(format!("fz-lat-{}-{commands}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("history.db");
        fixture(&database, &dir, commands);
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let socket = dir.join(format!("flazsh-{uid}.sock"));
        let child = Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &dir)
            .env("FLAZSH_LOCK", dir.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &database)
            .env("FLAZSH_HISTORY_MODE", "read-only")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self { child, dir };
        support::wait_for_listener(&socket, Duration::from_secs(10));
        (daemon, socket)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A synthetic history of `commands` distinct commands, all run in `dir`.
fn fixture(database: &Path, dir: &Path, commands: usize) {
    let words = [
        "git", "cargo", "cd", "ls", "python", "docker", "kubectl", "ssh",
    ];
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let mut events = Vec::with_capacity(commands * 2);
    for i in 0..commands {
        let sequence = (i * 2 + 1) as u64;
        let command = format!(
            "{} sub{} --flag{} path/{i}",
            words[i % words.len()],
            i % 31,
            i % 7
        );
        events.push(Event {
            session: "fixture".into(),
            sequence,
            kind: EventKind::Begin {
                command: command.into_bytes(),
                host: b"fixture".to_vec(),
                directory: dir.to_string_lossy().as_bytes().to_vec(),
                started: now - 1_000_000 + i as i64,
            },
        });
        events.push(Event {
            session: "fixture".into(),
            sequence: sequence + 1,
            kind: EventKind::End {
                begin_sequence: sequence,
                exit_status: 0,
                finished: now - 1_000_000 + i as i64,
            },
        });
    }
    let mut history = History::open(database).unwrap();
    for batch in events.chunks(128) {
        history.commit(batch).unwrap();
    }
}

fn median(mut values: Vec<Duration>) -> Duration {
    values.sort_unstable();
    values[values.len() / 2]
}

async fn measure(commands: usize) {
    let (daemon, socket) = Daemon::start(commands);
    let cwd = daemon.dir.to_str().unwrap().to_owned();
    let (mut client, _) = Client::connect(&socket, 0, "latency-budget".into(), &cwd)
        .await
        .unwrap();
    // Warm up: the first prompt and edit build their caches.
    client.prompt(&cwd).await.unwrap();
    client.edit(&cwd, "gi").await.unwrap();
    let prefixes = ["gi", "cargo s", "cd ", "py", "docker s", "ss"];
    let (mut pings, mut prompts, mut edits) = (vec![], vec![], vec![]);
    for n in 0..SAMPLES {
        pings.push(client.ping().await.unwrap());
        prompts.push(client.prompt(&cwd).await.unwrap());
        edits.push(
            client
                .edit(&cwd, prefixes[n % prefixes.len()])
                .await
                .unwrap(),
        );
    }
    let (ping, prompt, edit) = (median(pings), median(prompts), median(edits));
    eprintln!("{commands} commands: median ping={ping:?} prompt={prompt:?} edit={edit:?}");
    assert!(
        ping < PING_CEILING,
        "median ping {ping:?} over {PING_CEILING:?}"
    );
    assert!(
        prompt < PROMPT_CEILING,
        "median prompt {prompt:?} over {PROMPT_CEILING:?}"
    );
    assert!(
        edit < EDIT_CEILING,
        "median edit {edit:?} over {EDIT_CEILING:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn median_ping_prompt_and_suggestion_stay_within_ten_times_the_budget() {
    measure(SMALL_FIXTURE).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "large fixture; run on a Linux pool host with --ignored"]
async fn median_latency_holds_with_a_large_history() {
    measure(LARGE_FIXTURE).await;
}

/// Prompt and suggestion budgets at the stated load: 300 clients on one daemon, every percentile asserted. Budgets
/// are the harness's round trip (write, daemon, read, on one socket; no shell, no ZLE) in
/// microseconds as `LABEL:P50:P99`. Measured on a Linux pool host 2026-12-14: PROMPT_CONTEXT
/// 2.84 / 3.03 ms, EDIT 5.29 / 5.93 ms (p50 / p99), PING 1.28 / 1.30 ms; budgets sit near twice that. Run on a Linux pool host only (`.github/workflows/soak.yml`).
const R3_PROMPT: &str = "PROMPT_CONTEXT:5000:8000";
const R4_EDIT: &str = "EDIT:10000:12000";

#[tokio::test(flavor = "current_thread")]
#[ignore = "300 clients on a large fixture; run on a Linux pool host with --ignored"]
async fn r3_prompt_and_r4_suggestion_percentiles_hold_at_300_clients() {
    let (daemon, socket) = Daemon::start(LARGE_FIXTURE);
    let cwd = daemon.dir.to_str().unwrap().to_owned();
    // The harness's safety gate names an existing file; the daemon already serves this database.
    std::env::set_var("FLAZSH_BENCH_FIXTURE_DB", daemon.dir.join("history.db"));
    std::env::set_var("FLAZSH_BENCH_CWD", &cwd);
    let arguments = [
        "--socket",
        socket.to_str().unwrap(),
        "--clients",
        "300",
        "--iters",
        "3000",
        "--idle",
        "1",
        "--budget",
        R3_PROMPT,
        "--budget",
        R4_EDIT,
    ];
    flazsh_harness::soak::run_with(arguments.map(String::from))
        .await
        .unwrap();
}
