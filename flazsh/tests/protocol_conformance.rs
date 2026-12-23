//! Conformance: every client→daemon operation documented in PROTOCOL.md has a round trip against the
//! real daemon (private TMPDIR, no live socket), checked for reply op, field count and the
//! echoed F0–F3 prefix. A documented op the sequence below does not exercise fails the drift
//! guard, so a new `### OP` heading cannot land without a conformance step.
mod support;

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use flazsh::framing::{encode, Frame, Parser};
use flazsh::transport::MAX_FRAME;

const TOKEN: &[u8] = b"conformance-token";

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
        let dir = std::env::temp_dir().join(format!("fz-pc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let socket = dir.join(format!("flazsh-{uid}.sock"));
        // An empty but initialised store: history ops need a database to exist.
        let database = dir.join("history.db");
        flazsh_history::History::open(&database).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &dir)
            .env("FLAZSH_LOCK", dir.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &database)
            .env("FLAZSH_HISTORY_MODE", "read-write")
            .env("FLAZSH_STATUS", "on")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self { child, dir, socket };
        support::wait_for_listener(&daemon.socket, Duration::from_secs(30));
        daemon
    }
}

struct Client {
    stream: UnixStream,
    parser: Parser,
    next: u64,
    seen: BTreeSet<String>,
}

impl Client {
    fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Self {
            stream,
            parser: Parser::new(MAX_FRAME),
            next: 1,
            seen: BTreeSet::new(),
        }
    }

    fn send(&mut self, op: &str, seq: &str, fields: &[&[u8]]) -> u64 {
        let mut all: Vec<&[u8]> = vec![TOKEN, seq.as_bytes(), b"0", b"0"];
        all.extend_from_slice(fields);
        let reqid = self.next;
        self.next += 1;
        let mut out = Vec::new();
        encode(&mut out, reqid, op, &all);
        self.stream.write_all(&out).unwrap();
        self.seen.insert(op.to_string());
        reqid
    }

    /// The reply to `reqid`; unsolicited pushes (DURABLE, PROMPT_UPDATE, ENV_STATUS ready) are skipped.
    fn reply(&mut self, reqid: u64) -> Frame {
        loop {
            let mut frames = Vec::new();
            let mut bytes = [0; 16384];
            let n = self.stream.read(&mut bytes).expect("no reply in time");
            assert!(n > 0, "daemon closed the connection");
            self.parser
                .feed(&bytes[..n], |frame| frames.push(frame))
                .unwrap();
            if let Some(frame) = frames.into_iter().find(|f| f.reqid == reqid) {
                return frame;
            }
        }
    }

    /// One round trip: reply op, exact field count (None = any), and the echoed F0–F3 prefix.
    fn step(
        &mut self,
        op: &str,
        seq: &str,
        fields: &[&[u8]],
        reply: &str,
        count: Option<usize>,
    ) -> Frame {
        let reqid = self.send(op, seq, fields);
        let frame = self.reply(reqid);
        assert_eq!(frame.op, reply, "{op} -> {frame:?}");
        if let Some(count) = count {
            assert_eq!(frame.fields.len(), count, "{op} field count: {frame:?}");
        }
        if reply != "ERROR" {
            assert_eq!(frame.fields[0], TOKEN, "{op} must echo F0");
        }
        frame
    }

    /// An op with no reply: a PING sent after it must still be answered in order.
    fn silent(&mut self, op: &str, fields: &[&[u8]]) {
        self.send(op, "0", fields);
        self.step("PING", "0", &[b"after"], "PONG", Some(5));
    }
}

/// Operation names of `### OP / OP2 (…)` headings under `## Operations`.
fn documented() -> BTreeSet<String> {
    let doc = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../PROTOCOL.md"))
        .unwrap();
    let section = doc.split("\n## Operations").nth(1).unwrap();
    let section = section.split("\n## Backpressure").next().unwrap();
    section
        .lines()
        .filter_map(|line| line.strip_prefix("### "))
        .flat_map(|heading| {
            heading
                .split('(')
                .next()
                .unwrap()
                .split('/')
                .map(|op| op.trim().to_string())
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn every_documented_operation_round_trips() {
    let daemon = Daemon::start();
    let mut c = Client::connect(&daemon.socket);
    let cwd: &[u8] = b"/conformance";

    let ack = c.step(
        "HELLO",
        "0",
        &[b"1", b"prompt", b"1", cwd],
        "HELLO_ACK",
        Some(7),
    );
    assert!(!ack.fields[4].is_empty(), "daemon_boot_id");
    assert!(ack.field_str(5).unwrap().contains("transport"));
    assert_eq!(ack.field_str(6), Some("0"));
    let pong = c.step("PING", "0", &[b"nonce-1"], "PONG", Some(5));
    assert_eq!(pong.fields[4], b"nonce-1");
    c.step("RESUME", "0", &[b"0"], "RESUME_ACK", Some(6));

    // History writes, then a read-back through the search and detail ops.
    c.step(
        "BEGIN",
        "1",
        &[b"git status", b"host", b"/project", b"1700000000000"],
        "DURABLE",
        Some(6),
    );
    c.step(
        "END",
        "2",
        &[b"1", b"0", b"1700000001000"],
        "DURABLE",
        Some(6),
    );
    let gap = c.step("GAP", "0", &[b"5", b"6"], "GAP_STATUS", Some(7));
    assert_eq!(gap.field_str(6), Some("0"), "legacy GAP audits nothing");
    // JUMP only returns directories that exist.
    let project = daemon.dir.join("project");
    std::fs::create_dir(&project).unwrap();
    let project = project.as_os_str().as_bytes();
    c.step("VISIT", "0", &[project, b"1700000000000"], "OK", None);
    c.step("CHPWD", "0", &[project], "OK", None);
    let jump = c.step(
        "JUMP",
        "0",
        &[b"proj", b"1700000100"],
        "JUMP_RESULT",
        Some(5),
    );
    assert_eq!(jump.fields[4], project);

    // Prompt and editor lane.
    let prompt = c.step(
        "PROMPT_CONTEXT",
        "0",
        &[cwd, b"80", b"0", b"0", b"0", b"0"],
        "PROMPT_RESULT",
        None,
    );
    assert!(prompt.fields.len() >= 10, "{prompt:?}");
    c.step("HINT_NEXT", "0", &[b"999"], "HINT_RESULT", None);
    c.step("CONTEXT", "0", &[cwd], "CONTEXT_READY", Some(5));
    c.step(
        "EDIT",
        "0",
        &[b"git st", b"6", cwd],
        "EDIT_RESULT",
        Some(12),
    );
    c.silent("EDIT_CANCEL", &[]);
    c.silent("PROMPT_CANCEL", &[]);

    // Diagnostics and utility counters.
    let stats = c.step("STATS", "0", &[], "STATS_RESULT", None);
    let names: Vec<String> = stats.fields[4..]
        .iter()
        .map(|f| {
            String::from_utf8_lossy(f)
                .split('=')
                .next()
                .unwrap()
                .to_string()
        })
        .collect();
    for documented in [
        "queries_started",
        "refreshes",
        "queued",
        "sessions",
        "sqlite_connections",
    ] {
        assert!(
            names.iter().any(|n| n == documented),
            "{documented} in {names:?}"
        );
    }
    // Tail per PROTOCOL.md: `footprint_kb`, then `boot_ms` once booted, then up to five
    // `git_top_worktree_N` lines. The git lane is async: the ops above can trigger a git
    // job that lands (or gets cancelled by EDIT_CANCEL/PROMPT_CANCEL) around the STATS
    // read, so the worktree lines are accepted in any count.
    let fp = names
        .iter()
        .position(|n| n == "footprint_kb")
        .expect("footprint_kb in the STATS reply");
    let mut after = &names[fp + 1..];
    if after.first().map(String::as_str) == Some("boot_ms") {
        after = &after[1..];
    }
    assert!(
        after.len() <= 5
            && after.iter().enumerate().all(|(rank, name)| {
                name.starts_with("git_top_worktree_")
                    && name["git_top_worktree_".len()..]
                        .parse::<usize>()
                        .is_ok_and(|n| n == rank + 1)
            }),
        "STATS tail after footprint_kb: {after:?} full: {:?}",
        &stats.fields[4..]
    );
    c.step(
        "UTILITY_ELIGIBLE",
        "0",
        &[b"1"],
        "UTILITY_RECORDED",
        Some(5),
    );
    c.step(
        "UTILITY_EPISODE",
        "0",
        &[
            b"2", b"1", b"1", b"0", b"0", b"0", b"1", b"5", b"1000", b"2", b"2", b"1", b"0", b"1",
        ],
        "UTILITY_RECORDED",
        Some(5),
    );
    c.step("METRICS", "0", &[], "METRICS_RESULT", Some(10));
    let status = c.step(
        "STATUS",
        "0",
        &[b"/project", b"1"],
        "STATUS_RESULT",
        Some(17),
    );
    assert_eq!(status.fields[4], b"/project");

    // Search lane: scope, snapshot, paging, close, occurrences, detail.
    c.step(
        "SEARCH_SCOPE",
        "0",
        &[b"global", b""],
        "SCOPE_READY",
        Some(6),
    );
    let search = c.step("SEARCH", "0", &[b"git", b"0", b"5"], "SEARCH_RESULT", None);
    let token = search.fields[7].clone();
    c.step("SEARCH_PAGE", "0", &[&token, b"5"], "SEARCH_RESULT", None);
    c.step(
        "SEARCH_PREVIOUS",
        "0",
        &[&token, b"5"],
        "SEARCH_RESULT",
        None,
    );
    c.step("CANCEL", "0", &[&token], "OK", None);
    c.step(
        "OCCURRENCES",
        "0",
        &[b"git status", b"0", b"5"],
        "DETAIL_RESULT",
        None,
    );
    c.step("DETAIL", "0", &[b"1"], "DETAIL_RESULT", None);
    c.step(
        "COMPLETION",
        "0",
        &[b"git", b"5"],
        "COMPLETION_RESULT",
        None,
    );
    c.step("RECENT", "0", &[b"git", b"5"], "COMPLETION_RESULT", None);

    // Environment transaction: typed ENV_STATUS replies; ENV_DIFF is a daemon push.
    c.step(
        "ENV_BEGIN",
        "0",
        &[b"/project", b"1", b"0"],
        "ENV_STATUS",
        None,
    );
    c.step("ENV_PART", "0", &[b"0", b""], "ENV_STATUS", None);
    c.step("ENV_RESOLVE", "0", &[b"0"], "ENV_STATUS", None);

    // Unsupported operations return ERROR, never a hang.
    c.step("NO_SUCH_OP", "0", &[], "ERROR", Some(1));

    // Drift guard: documented client→daemon ops all exercised above (the rest are daemon pushes).
    let pushes = ["DURABLE", "ENV_DIFF"];
    let missing: Vec<_> = documented()
        .into_iter()
        .filter(|op| !pushes.contains(&op.as_str()) && !c.seen.contains(op))
        .collect();
    assert!(
        missing.is_empty(),
        "PROTOCOL.md ops without a round trip: {missing:?}"
    );
}
