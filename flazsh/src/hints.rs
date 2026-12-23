//! Failure hints on the wire, thin: two threads (compute owns the brain, store
//! owns the SQLite connection and the log file) and the frame encodings. The
//! reactor only forwards BEGIN/END and awaits the compute thread for a few
//! milliseconds; on a timeout there is no row, and never one added later.

use crate::framing::{encode, Frame};
use flazsh_hints::config::Mode;
use flazsh_hints::lane::{boot, Brain, Effects, Next, Shown};
use flazsh_hints::{log, store};
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;

/// The client waits 50 ms for its prompt; the hint gets part of that.
pub const DEADLINE: Duration = Duration::from_millis(25);
/// Events queued for the compute thread; a full queue drops the event, never blocks.
const QUEUE: usize = 1024;

pub struct Settings {
    pub mode: Mode,
    pub history: Option<(PathBuf, bool)>,
    pub log: Option<PathBuf>,
    /// The PATH the engine looks programs up on.
    pub path: std::ffi::OsString,
    /// How long a prompt waits for its hint: `DEADLINE` in production; tests widen it so a
    /// loaded runner cannot turn the hint into a miss.
    pub deadline: Duration,
}

enum Message {
    Begin {
        session: u64,
        sequence: u64,
        command: Vec<u8>,
        cwd: Vec<u8>,
        started: i64,
    },
    End {
        session: u64,
        begin: u64,
        status: i32,
        finished: i64,
    },
    Prompt {
        session: u64,
        status: i32,
        columns: usize,
        reply: oneshot::Sender<Option<Shown>>,
    },
    Next {
        session: u64,
        id: u64,
        columns: usize,
        reply: oneshot::Sender<Option<Next>>,
    },
    Drop(u64),
}

enum Store {
    Effects(Effects),
}

#[derive(Default)]
pub struct Hints {
    queue: OnceLock<SyncSender<Message>>,
    deadline: OnceLock<Duration>,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn number<T: std::str::FromStr>(frame: &Frame, index: usize) -> Option<T> {
    frame.field_str(index)?.parse().ok()
}

impl Hints {
    /// Off starts nothing: no threads, no queue, frames stay at ten fields.
    pub fn start(&self, settings: Settings) -> std::io::Result<()> {
        if settings.mode == Mode::Off {
            return Ok(());
        }
        let (queue, events) = sync_channel(QUEUE);
        let (persist, persisted) = channel();
        let (ready, brain) = channel();
        let Settings {
            mode,
            history,
            log,
            path,
            deadline,
        } = settings;
        std::thread::Builder::new()
            .name("hints-store".into())
            .spawn(move || store_thread(mode, history, log, path, ready, persisted))?;
        std::thread::Builder::new()
            .name("hints-compute".into())
            .spawn(move || compute_thread(brain, events, persist))?;
        let _ = self.deadline.set(deadline);
        let _ = self.queue.set(queue);
        Ok(())
    }

    fn deadline(&self) -> Duration {
        self.deadline.get().copied().unwrap_or(DEADLINE)
    }

    pub fn enabled(&self) -> bool {
        self.queue.get().is_some()
    }

    fn send(&self, message: Message) -> bool {
        self.queue
            .get()
            .is_some_and(|queue| queue.try_send(message).is_ok())
    }

    /// A BEGIN or END about to be recorded; anything else is ignored.
    pub fn observe(&self, session: u64, frame: &Frame) {
        if !self.enabled() {
            return;
        }
        match frame.op.as_str() {
            "BEGIN" => {
                if let (Some(sequence), Some(started)) = (number(frame, 1), number(frame, 7)) {
                    self.send(Message::Begin {
                        session,
                        sequence,
                        command: frame.fields.get(4).cloned().unwrap_or_default(),
                        cwd: frame.fields.get(6).cloned().unwrap_or_default(),
                        started,
                    });
                }
            }
            "END" => {
                if let (Some(begin), Some(status), Some(finished)) =
                    (number(frame, 4), number(frame, 5), number(frame, 6))
                {
                    self.send(Message::End {
                        session,
                        begin,
                        status,
                        finished,
                    });
                }
            }
            _ => {}
        }
    }

    pub fn disconnect(&self, session: u64) {
        if self.enabled() {
            self.send(Message::Drop(session));
        }
    }

    /// The hint for the prompt this PROMPT_CONTEXT asks for, if any.
    pub async fn prompt(&self, session: u64, frame: &Frame) -> Option<Shown> {
        // A success never carries a hint: skip the compute thread (it may be
        // busy with the start-up scan or a slow probe).
        let status = number(frame, 6).filter(|status: &i32| *status != 0)?;
        let columns = number(frame, 5)?;
        let (reply, answer) = oneshot::channel();
        self.send(Message::Prompt {
            session,
            status,
            columns,
            reply,
        })
        .then_some(())?;
        tokio::time::timeout(self.deadline(), answer)
            .await
            .ok()?
            .ok()?
    }

    pub async fn next(&self, session: u64, id: u64, columns: usize) -> Option<Next> {
        let (reply, answer) = oneshot::channel();
        self.send(Message::Next {
            session,
            id,
            columns,
            reply,
        })
        .then_some(())?;
        tokio::time::timeout(self.deadline(), answer)
            .await
            .ok()?
            .ok()?
    }
}

fn compute_thread(brain: Receiver<Brain>, events: Receiver<Message>, persist: Sender<Store>) {
    // Events queue behind the start-up scan; hints begin when it is done.
    let Ok(mut brain) = brain.recv() else {
        return;
    };
    publish_typos(&mut brain);
    while let Ok(message) = events.recv() {
        match message {
            Message::Begin {
                session,
                sequence,
                command,
                cwd,
                started,
            } => brain.begin(session, sequence, &command, &cwd, started),
            Message::End {
                session,
                begin,
                status,
                finished,
            } => brain.end(session, begin, status, finished),
            Message::Prompt {
                session,
                status,
                columns,
                reply,
            } => {
                let _ = reply.send(brain.prompt(session, status, columns, now()));
            }
            Message::Next {
                session,
                id,
                columns,
                reply,
            } => {
                let _ = reply.send(brain.next(session, id, columns, now()));
            }
            Message::Drop(session) => brain.drop_session(session),
        }
        publish_typos(&mut brain);
        let effects = brain.take_effects();
        if !effects.is_empty() && persist.send(Store::Effects(effects)).is_err() {
            return;
        }
    }
}

/// Hand autosuggestions the typos the hints know, when they changed.
fn publish_typos(brain: &mut Brain) {
    if let Some(set) = brain.typos() {
        flazsh_history::suggest::install_typo_judge(Some(set));
    }
}

fn store_thread(
    mode: Mode,
    history: Option<(PathBuf, bool)>,
    log_path: Option<PathBuf>,
    path: std::ffi::OsString,
    ready: Sender<Brain>,
    persisted: Receiver<Store>,
) {
    let booted = boot(
        history
            .as_ref()
            .map(|(path, writable)| (path.as_path(), *writable)),
        mode,
        &path,
    );
    for note in &booted.notes {
        tracing::warn!("hints: {note}");
    }
    tracing::info!("hints: ready");
    let mut connection = booted.connection;
    if ready.send(booted.brain).is_err() {
        return;
    }
    let mut file = log_path.and_then(|path| {
        open_log(&path)
            .map_err(|error| tracing::warn!("hints: log not opened: {error}"))
            .ok()
    });
    // Rows a busy database refused, saved with the next batch (newest last).
    let mut carried_records = Vec::new();
    let mut carried_outcomes = Vec::new();
    while let Ok(Store::Effects(effects)) = persisted.recv() {
        if let Some(conn) = connection.as_mut() {
            match store::save_carried(&mut carried_records, effects.records, |rows| {
                store::save(conn, rows)
            }) {
                Ok(0) => {}
                Ok(dropped) => tracing::warn!(
                    "hints: learned fixes: database locked, {dropped} oldest dropped"
                ),
                Err(error) => tracing::warn!("hints: learned fixes not saved: {error}"),
            }
            match store::save_carried(&mut carried_outcomes, effects.outcomes, |rows| {
                store::save_outcomes(conn, rows)
            }) {
                Ok(0) => {}
                Ok(dropped) => {
                    tracing::warn!("hints: outcomes: database locked, {dropped} oldest dropped")
                }
                Err(error) => tracing::warn!("hints: outcomes not saved: {error}"),
            }
            if let Some(total) = effects.applied_total {
                let _ = store::set_counter(conn, "applied", total);
            }
        }
        if let Some(file) = file.as_mut() {
            for line in &effects.lines {
                if log::write(file, line).and_then(|()| file.flush()).is_err() {
                    tracing::warn!("hints: log write failed");
                }
            }
        }
    }
}

/// EDIT_RESULT carrying a ghost fix: candidate id 0 (nothing to credit), a
/// non-zero context generation (0 would make the client resend CONTEXT).
pub fn ghost_result(frame: &Frame, suffix: &[u8]) -> Vec<u8> {
    let spans = crate::highlight_spans(frame.fields.get(4).map(Vec::as_slice).unwrap_or_default());
    let fields: Vec<&[u8]> = frame.fields[..4]
        .iter()
        .map(Vec::as_slice)
        .chain([
            frame.fields[2].as_slice(),
            suffix,
            spans.as_slice(),
            b"",
            b"0",
            b"0",
            b"1",
            b"0",
        ])
        .collect();
    let mut out = Vec::new();
    encode(&mut out, frame.reqid, "EDIT_RESULT", &fields);
    out
}

/// The part of a live fix the buffer has not typed yet: the whole fix for an
/// empty buffer, the rest for a strict prefix, nothing otherwise.
pub fn ghost_suffix<'a>(fix: &'a [u8], buffer: &[u8]) -> Option<&'a [u8]> {
    (!fix.is_empty() && buffer.len() < fix.len() && fix.starts_with(buffer))
        .then(|| &fix[buffer.len()..])
}

/// HINT_RESULT; `prompt` is None for an unknown or stale id (F4 0, the rest empty).
pub fn hint_result(frame: &Frame, next: Option<(&Next, &str)>) -> Vec<u8> {
    let (id, index, count) = match next {
        Some((next, _)) => (
            next.id.to_string(),
            next.index.to_string(),
            next.count.to_string(),
        ),
        None => ("0".into(), String::new(), String::new()),
    };
    let (fix, prompt) = match next {
        Some((next, prompt)) => (next.fix.as_slice(), prompt.as_bytes()),
        None => (b"".as_slice(), b"".as_slice()),
    };
    let fields: Vec<&[u8]> = frame.fields[..4]
        .iter()
        .map(Vec::as_slice)
        .chain([
            id.as_bytes(),
            index.as_bytes(),
            count.as_bytes(),
            fix,
            prompt,
        ])
        .collect();
    let mut out = Vec::new();
    encode(&mut out, frame.reqid, "HINT_RESULT", &fields);
    out
}

/// The shadow log holds failed commands verbatim: owner-only, including a file
/// an older daemon created with the umask mode.
fn open_log(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shadow_log_is_owner_only_even_when_it_already_existed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fz-hints-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let fresh = dir.join("fresh.log");
        open_log(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o600);
        let old = dir.join("old.log");
        std::fs::write(&old, b"").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
        open_log(&old).unwrap();
        assert_eq!(mode(&old), 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn frame(op: &str, extra: &[&[u8]]) -> Frame {
        let mut fields: Vec<Vec<u8>> = [b"tok".as_slice(), b"0", b"7", b"3"]
            .iter()
            .map(|field| field.to_vec())
            .collect();
        fields.extend(extra.iter().map(|field| field.to_vec()));
        Frame {
            reqid: 9,
            op: op.into(),
            fields,
        }
    }

    #[test]
    fn the_ghost_is_the_untyped_rest_of_the_fix() {
        assert_eq!(ghost_suffix(b"git status", b""), Some(&b"git status"[..]));
        assert_eq!(ghost_suffix(b"git status", b"git s"), Some(&b"tatus"[..]));
        assert_eq!(ghost_suffix(b"git status", b"git status"), None);
        assert_eq!(ghost_suffix(b"git status", b"git x"), None);
        assert_eq!(ghost_suffix(b"", b""), None);
    }

    #[test]
    fn ghost_result_has_candidate_zero_and_a_nonzero_context_generation() {
        let edit = frame("EDIT", &[b"git s"]);
        let out = ghost_result(&edit, b"tatus");
        let mut parser = crate::framing::Parser::new(65536);
        let mut frames = Vec::new();
        parser.feed(&out, |parsed| frames.push(parsed)).unwrap();
        let reply = &frames[0];
        assert_eq!(reply.op, "EDIT_RESULT");
        assert_eq!(reply.fields.len(), 12);
        assert_eq!(reply.fields[5], b"tatus");
        assert_eq!(reply.fields[8], b"0");
        assert_eq!(reply.fields[10], b"1");
    }

    #[test]
    fn hint_result_echoes_the_prefix_and_zeroes_a_stale_id() {
        let request = frame("HINT_NEXT", &[b"4"]);
        let next = Next {
            id: 4,
            index: 0,
            count: 3,
            fix: b"git status".to_vec(),
            row: String::new(),
        };
        let mut parser = crate::framing::Parser::new(65536);
        let mut frames = Vec::new();
        for out in [
            hint_result(&request, Some((&next, "ROW\nPROMPT"))),
            hint_result(&request, None),
        ] {
            parser.feed(&out, |parsed| frames.push(parsed)).unwrap();
        }
        assert_eq!(frames[0].op, "HINT_RESULT");
        assert_eq!(&frames[0].fields[..4], &request.fields[..4]);
        assert_eq!(
            frames[0].fields[4..],
            [
                b"4".to_vec(),
                b"0".to_vec(),
                b"3".to_vec(),
                b"git status".to_vec(),
                b"ROW\nPROMPT".to_vec()
            ]
        );
        assert_eq!(frames[1].fields[4], b"0");
        assert!(frames[1].fields[7].is_empty());
    }

    #[tokio::test]
    async fn disabled_hints_queue_nothing_and_answer_none() {
        let hints = Hints::default();
        assert!(!hints.enabled());
        hints.observe(1, &frame("BEGIN", &[b"x"]));
        let prompt = frame("PROMPT_CONTEXT", &[b"/", b"80", b"1"]);
        assert_eq!(hints.prompt(1, &prompt).await, None);
        assert_eq!(hints.next(1, 1, 80).await, None);
    }
}

/// Budget numbers on a real history: `HINTS_BENCH_DB=<copy of the history> cargo test -p flazsh
/// --release -- --ignored hints_bench --nocapture`. Read-only on the file it is given.
#[cfg(test)]
mod bench {
    use super::*;

    fn rss_kib() -> u64 {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .unwrap_or(0)
    }

    fn frame(op: &str, fields: &[&[u8]]) -> Frame {
        let mut all: Vec<Vec<u8>> = [b"t".as_slice(), b"0", b"0", b"1"]
            .iter()
            .map(|f| f.to_vec())
            .collect();
        all.extend(fields.iter().map(|f| f.to_vec()));
        Frame {
            reqid: 1,
            op: op.into(),
            fields: all,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore]
    async fn hints_bench() {
        let db = PathBuf::from(std::env::var_os("HINTS_BENCH_DB").expect("HINTS_BENCH_DB"));
        let failures: Vec<(Vec<u8>, String)> = {
            let conn = flazsh_history::Lean::open_readonly(&db).unwrap();
            let mut statement = conn
                .prepare(
                    "SELECT c.argv, h.exit_status FROM (SELECT * FROM history WHERE exit_status IN (1,2,127) ORDER BY id DESC LIMIT 3000) h
                     JOIN commands c ON c.id = h.command_id",
                )
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?.into_bytes(),
                        row.get::<_, i32>(1)?.to_string(),
                    ))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let started = std::time::Instant::now();
        let hints = Hints::default();
        hints
            .start(Settings {
                mode: Mode::Show,
                history: Some((db, false)),
                log: None,
                path: std::env::var_os("PATH").unwrap_or_default(),
                deadline: Duration::from_secs(10),
            })
            .unwrap();
        let cycle = |hints: &Hints, session: u64, sequence: u64, command: &[u8], status: &str| {
            let mut begin = frame("BEGIN", &[command, b"h", b"/", b"1000"]);
            begin.fields[1] = sequence.to_string().into_bytes();
            let mut end = frame(
                "END",
                &[sequence.to_string().as_bytes(), status.as_bytes(), b"1100"],
            );
            end.fields[1] = (sequence + 1).to_string().into_bytes();
            hints.observe(session, &begin);
            hints.observe(session, &end);
        };
        // Events queue behind the start-up scan: the first hint marks it done.
        let prompt = frame("PROMPT_CONTEXT", &[b"/", b"120", b"127"]);
        let mut warm = 0;
        loop {
            warm += 2;
            cycle(&hints, 1, warm, b"gti status", "127");
            if hints.prompt(1, &prompt).await.is_some() || started.elapsed().as_secs() > 180 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        eprintln!("hints ready after {:?}", started.elapsed());
        let mut micros = Vec::new();
        let mut shown = 0;
        let (mut rss_warm, mut rss_end) = (0, 0);
        for (at, (command, status)) in failures.iter().cycle().take(1100).enumerate() {
            let session = 10 + (at % 20) as u64;
            cycle(&hints, session, 1000 + at as u64 * 2, command, status);
            let prompt = frame("PROMPT_CONTEXT", &[b"/", b"120", status.as_bytes()]);
            let t = std::time::Instant::now();
            let hint = hints.prompt(session, &prompt).await;
            micros.push(t.elapsed().as_micros() as u64);
            shown += usize::from(hint.is_some());
            if at == 99 {
                rss_warm = rss_kib();
            }
        }
        rss_end = rss_end.max(rss_kib());
        micros.sort_unstable();
        let pick = |q: f64| micros[((micros.len() - 1) as f64 * q) as usize];
        eprintln!(
            "prompts {} shown {} | hint wait p50 {} us p99 {} us max {} us | rss after 100: {} KiB, after 1100: {} KiB",
            micros.len(), shown, pick(0.5), pick(0.99), micros[micros.len() - 1], rss_warm, rss_end
        );
    }
}
