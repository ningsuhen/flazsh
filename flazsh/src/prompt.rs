//! The former prompt server lives here, in the same process as transport/history.
use crate::framing::{encode, Frame};
use flazsh_hints::lane::Shown;
use flazsh_prompt::{
    background::{sample_system, SystemSnapshot},
    cache::Service,
    types::Request,
};
use parking_lot::Mutex;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    sync::Arc,
    time::Instant,
};

struct Inner {
    service: Service,
    system: SystemSnapshot,
    sessions: HashMap<u64, PromptSession>,
}
#[derive(Default)]
struct PromptSession {
    generation: u64,
    followup: Followup,
    /// Uncached directories this shell has waited for once; outlives `cancel`.
    held: HashSet<PathBuf>,
}
/// A cleared mark only costs one more short wait, so the set stays this small.
const HELD_MARKS: usize = 64;
/// What a session's prompt request is still owed once its git job finishes.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Followup {
    #[default]
    Nothing,
    /// A repaint (`PROMPT_UPDATE`) after the reply already sent.
    Update,
    /// The reply itself: a shell's first `sync` request in a directory with no git state.
    Reply,
}
pub struct Prompt {
    inner: Mutex<Option<Inner>>,
    changes: tokio::sync::broadcast::Sender<PathBuf>,
    external_changes: tokio::sync::broadcast::Sender<flazsh_prompt::watch::ExternalEvent>,
}
impl fmt::Debug for Prompt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Prompt").finish_non_exhaustive()
    }
}
impl Default for Prompt {
    fn default() -> Self {
        Self {
            inner: Mutex::new(None),
            changes: tokio::sync::broadcast::channel(256).0,
            external_changes: tokio::sync::broadcast::channel(128).0,
        }
    }
}
impl Prompt {
    /// Explicit startup: a transport-only test does not need native Git workers.
    pub fn start(&self) -> std::io::Result<()> {
        let mut inner = self.inner.lock();
        if inner.is_none() {
            *inner = Some(Inner {
                service: Service::start()?,
                system: sample_system(),
                sessions: HashMap::new(),
            });
        }
        Ok(())
    }
    pub fn enabled(&self) -> bool {
        self.inner.lock().is_some()
    }
    pub fn project(
        &self,
        directory: &std::path::Path,
    ) -> Option<flazsh_prompt::background::Project> {
        self.inner.lock().as_ref()?.service.project(directory)
    }
    /// The cached snapshot for a directory (git state, project, facts). A pure
    /// cache read: it never schedules a git job, so the STATUS op adds no work.
    pub fn snapshot(
        &self,
        directory: &std::path::Path,
    ) -> Option<std::sync::Arc<flazsh_prompt::background::Snapshot>> {
        self.inner.lock().as_ref()?.service.snapshot(directory)
    }
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<PathBuf> {
        self.changes.subscribe()
    }
    pub fn register_external(
        &self,
        label: String,
        targets: Vec<flazsh_prompt::watch::Target>,
    ) -> bool {
        self.inner
            .lock()
            .as_ref()
            .is_some_and(|inner| inner.service.register_external(label, targets))
    }
    pub fn subscribe_external(
        &self,
    ) -> tokio::sync::broadcast::Receiver<flazsh_prompt::watch::ExternalEvent> {
        self.external_changes.subscribe()
    }
    pub async fn run_updates(self: Arc<Self>) {
        let ready = {
            let inner = self.inner.lock();
            let Some(inner) = inner.as_ref() else {
                return;
            };
            inner.service.notification()
        };
        // Cooldown-postponed recomputes wake the loop at their deadline; with
        // nothing deferred it blocks on the notification alone (no poll timer).
        let mut wake: Option<Instant> = None;
        loop {
            match wake {
                Some(at) => {
                    tokio::select! {
                        _ = ready.notified() => {}
                        _ = tokio::time::sleep_until(at.into()) => {}
                    }
                }
                None => ready.notified().await,
            }
            let (changed, external) = {
                let mut inner = self.inner.lock();
                let Some(inner) = inner.as_mut() else {
                    return;
                };
                let now = Instant::now();
                let changed = inner.service.poll_completed(now);
                wake = inner.service.next_deferred(now);
                if let Some(system) = inner.service.system_snapshot() {
                    inner.system = system;
                }
                (changed, inner.service.drain_external())
            };
            for event in external {
                let _ = self.external_changes.send(event);
            }
            for directory in changed {
                let _ = self.changes.send(directory);
            }
        }
    }

    /// An empty reply is held: `update_for` sends it once git answers, `overdue` when that
    /// takes too long. `None` means the request is stale.
    pub fn request(&self, session: u64, frame: &Frame, hint: Option<&Shown>) -> Option<Vec<u8>> {
        let Some(request) = parse(frame) else {
            return Some(self.dispatch(frame));
        };
        let generation = frame.field_str(3)?.parse().ok()?;
        let mut guard = self.inner.lock();
        let Some(inner) = guard.as_mut() else {
            let mut out = Vec::new();
            encode(&mut out, frame.reqid, "ERROR", &[b"prompt unavailable"]);
            return Some(out);
        };
        if inner
            .sessions
            .get(&session)
            .is_some_and(|old| generation <= old.generation)
        {
            return None;
        }
        let rendered = inner
            .service
            .render_for(session, &request, &inner.system, Instant::now());
        let directory = std::path::Path::new(&request.pwd);
        let pending = inner.service.pending(directory);
        let cold = pending && inner.service.snapshot(directory).is_none();
        let shell = inner.sessions.entry(session).or_default();
        if shell.held.len() >= HELD_MARKS {
            shell.held.clear();
        }
        let followup = if !pending {
            Followup::Nothing
        } else if frame.field_str(11) != Some("sync") {
            Followup::Update
        } else if cold && shell.held.insert(directory.to_owned()) {
            // A shell asks once: replying now would leave it without git until Enter.
            Followup::Reply
        } else {
            Followup::Nothing
        };
        (shell.generation, shell.followup) = (generation, followup);
        if followup == Followup::Reply {
            return Some(Vec::new());
        }
        Some(encode_rendered(
            frame,
            "PROMPT_RESULT",
            rendered,
            inner.service.project(std::path::Path::new(&request.pwd)),
            hint,
        ))
    }
    pub fn waiting(&self, session: u64) -> bool {
        self.inner.lock().as_ref().is_some_and(|inner| {
            inner
                .sessions
                .get(&session)
                .is_some_and(|session| session.followup != Followup::Nothing)
        })
    }
    pub fn cancel(&self, session: u64, generation: u64) {
        let mut guard = self.inner.lock();
        let Some(inner) = guard.as_mut() else {
            return;
        };
        if inner
            .sessions
            .get(&session)
            .is_some_and(|old| generation < old.generation)
        {
            return;
        }
        let shell = inner.sessions.entry(session).or_default();
        (shell.generation, shell.followup) = (generation, Followup::Nothing);
        inner.service.release(session);
    }
    pub fn clear_interest(&self, session: u64) {
        let mut guard = self.inner.lock();
        if let Some(inner) = guard.as_mut() {
            if let Some(interest) = inner.sessions.get_mut(&session) {
                interest.followup = Followup::Nothing;
            }
            inner.service.release(session);
        }
    }
    pub fn disconnect(&self, session: u64) {
        let mut guard = self.inner.lock();
        if let Some(inner) = guard.as_mut() {
            inner.sessions.remove(&session);
            inner.service.disconnect(session);
        }
    }
    pub fn update_for(&self, session: u64, frame: &Frame, hint: Option<&Shown>) -> Option<Vec<u8>> {
        self.follow_up(session, frame, hint, false)
    }
    /// The held reply, without waiting for git any longer.
    pub fn overdue(&self, session: u64, frame: &Frame, hint: Option<&Shown>) -> Option<Vec<u8>> {
        self.follow_up(session, frame, hint, true)
    }
    fn follow_up(
        &self,
        session: u64,
        frame: &Frame,
        hint: Option<&Shown>,
        overdue: bool,
    ) -> Option<Vec<u8>> {
        let request = parse(frame)?;
        let generation = frame.field_str(3)?.parse::<u64>().ok()?;
        let mut guard = self.inner.lock();
        let inner = guard.as_mut()?;
        let interest = inner.sessions.get_mut(&session)?;
        let owed = interest.followup;
        let ready = if overdue {
            owed == Followup::Reply
        } else {
            owed != Followup::Nothing && !inner.service.pending(std::path::Path::new(&request.pwd))
        };
        if interest.generation != generation || !ready {
            return None;
        }
        interest.followup = Followup::Nothing;
        let rendered = inner
            .service
            .render_for(session, &request, &inner.system, Instant::now());
        let response = encode_rendered(
            frame,
            if owed == Followup::Reply {
                "PROMPT_RESULT"
            } else {
                "PROMPT_UPDATE"
            },
            rendered,
            inner.service.project(std::path::Path::new(&request.pwd)),
            hint,
        );
        // A `sync` shell keeps its interest, as after an immediate reply: releasing it would
        // cancel a slow job.
        if owed == Followup::Update {
            inner.service.release(session);
        }
        Some(response)
    }
    /// A keystroke (EDIT): the shell's worktree is in use; end its idle backoff.
    pub fn touch(&self, session: u64) {
        if let Some(inner) = self.inner.lock().as_mut() {
            inner.service.touch(session, Instant::now());
        }
    }
    /// `name=value` lines for the worktrees with the most git jobs.
    pub fn git_top_worktrees(&self) -> Vec<String> {
        self.inner.lock().as_ref().map_or_else(Vec::new, |inner| {
            inner
                .service
                .git_counters()
                .top_worktrees(5)
                .into_iter()
                .enumerate()
                .map(|(rank, (worktree, jobs, us))| {
                    format!(
                        "git_top_worktree_{}={jobs} jobs {}s {}",
                        rank + 1,
                        us / 1_000_000,
                        worktree.display()
                    )
                })
                .collect()
        })
    }
    /// `name=value` git-lane counters and cache/watch gauges for `STATS`; empty before `start`.
    pub fn git_pairs(&self) -> Vec<(&'static str, u64)> {
        self.inner.lock().as_ref().map_or_else(Vec::new, |inner| {
            let mut pairs = inner.service.git_counters().pairs();
            pairs.push(("cache_entries", inner.service.cache_len() as u64));
            pairs.push(("watch_groups", inner.service.watch_stats().worktrees as u64));
            pairs
        })
    }
    /// Git-lane latency histograms for the snapshot store; empty before `start`.
    pub fn git_histograms(&self) -> Vec<(&'static str, flazsh_metrics::Histogram)> {
        self.inner
            .lock()
            .as_ref()
            .map_or_else(Vec::new, |inner| inner.service.git_counters().histograms())
    }
    pub fn work_stats(&self) -> flazsh_prompt::background::WorkStats {
        self.inner
            .lock()
            .as_ref()
            .map_or_else(Default::default, |inner| inner.service.work_stats())
    }
    pub fn dispatch(&self, frame: &Frame) -> Vec<u8> {
        self.dispatch_as(frame, "PROMPT_RESULT")
    }
    pub fn update(&self, frame: &Frame) -> Vec<u8> {
        self.dispatch_as(frame, "PROMPT_UPDATE")
    }
    fn dispatch_as(&self, frame: &Frame, operation: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let Some(request) = parse(frame) else {
            encode(&mut out, frame.reqid, "ERROR", &[b"invalid PROMPT_CONTEXT"]);
            return out;
        };
        let mut guard = self.inner.lock();
        let Some(inner) = guard.as_mut() else {
            encode(&mut out, frame.reqid, "ERROR", &[b"prompt unavailable"]);
            return out;
        };
        let rendered = inner
            .service
            .render(&request, &inner.system, Instant::now());
        encode_rendered(
            frame,
            operation,
            rendered,
            inner.service.project(std::path::Path::new(&request.pwd)),
            None,
        )
    }

    /// The left prompt this PROMPT_CONTEXT renders now, for HINT_NEXT to put a new row on.
    pub fn left(&self, frame: &Frame) -> Option<String> {
        let request = parse(frame)?;
        let mut guard = self.inner.lock();
        let inner = guard.as_mut()?;
        Some(
            inner
                .service
                .render(&request, &inner.system, Instant::now())
                .left,
        )
    }
}

fn encode_rendered(
    frame: &Frame,
    operation: &str,
    rendered: flazsh_prompt::cache::Rendered,
    project: Option<flazsh_prompt::background::Project>,
    hint: Option<&Shown>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let root = project.as_ref().map_or(b"".as_slice(), |project| {
        project.root.as_os_str().as_bytes()
    });
    let kind = project
        .as_ref()
        .and_then(|project| project.kind.as_deref())
        .unwrap_or("");
    // The row is the first line of the prompt; F10-F13 follow the ten ordinary fields.
    let left = hint.map_or_else(
        || rendered.left.clone(),
        |hint| format!("{}\n{}", hint.row, rendered.left),
    );
    let numbers = hint.map(|hint| {
        [
            hint.id.to_string(),
            hint.index.to_string(),
            hint.count.to_string(),
        ]
    });
    let mut fields: Vec<&[u8]> = frame.fields[..4]
        .iter()
        .map(Vec::as_slice)
        .chain([
            frame.fields[3].as_slice(),
            left.as_bytes(),
            if rendered.stale {
                b"1".as_slice()
            } else {
                b"0".as_slice()
            },
            rendered.right.as_bytes(),
            root,
            kind.as_bytes(),
        ])
        .collect();
    if let (Some(hint), Some(numbers)) = (hint, &numbers) {
        fields.extend([
            numbers[0].as_bytes(),
            hint.fix.as_slice(),
            numbers[1].as_bytes(),
            numbers[2].as_bytes(),
        ]);
    }
    encode(&mut out, frame.reqid, operation, &fields);
    out
}

fn parse(frame: &Frame) -> Option<Request> {
    if frame.fields.len() < 10 || frame.fields[0].is_empty() {
        return None;
    }
    for index in 1..4 {
        frame.field_str(index)?.parse::<u64>().ok()?;
    }
    let pwd = frame.field_str(4)?;
    if !pwd.starts_with('/') || pwd.contains('\0') {
        return None;
    }
    let term_width = frame.field_str(5)?.parse::<u16>().ok()?;
    if term_width == 0 || term_width > 4096 {
        return None;
    }
    let exit_code = frame.field_str(6)?.parse::<i32>().ok()?;
    let duration_ms = frame.field_str(7)?.parse::<u64>().ok()?;
    let bg_jobs = frame.field_str(8)?.parse::<u16>().ok()?;
    frame.field_str(9)?.parse::<u64>().ok()?;
    Some(Request {
        pwd: pwd.into(),
        term_width,
        exit_code,
        duration_secs: (duration_ms as f64 / 1000.0) as f32,
        bg_jobs,
        virtual_env: frame.field_str(10).unwrap_or("").into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn context() -> Frame {
        Frame {
            reqid: 17,
            op: "PROMPT_CONTEXT".into(),
            fields: [
                "stable-token",
                "0",
                "4",
                "9",
                "/not/a/real/project",
                "120",
                "0",
                "123",
                "0",
                "0",
            ]
            .map(|value| value.as_bytes().to_vec())
            .to_vec(),
        }
    }
    #[test]
    fn malformed_context_fails_before_cache_admission() {
        let mut frame = context();
        assert!(parse(&frame).is_some());
        frame.fields[3] = b"garbage".to_vec();
        assert!(parse(&frame).is_none());
        frame.fields[3] = b"9".to_vec();
        frame.fields[4] = b"relative/path".to_vec();
        assert!(parse(&frame).is_none());
    }
    #[test]
    fn same_process_prompt_reply_preserves_generation_and_right_prompt() {
        let prompt = Prompt::default();
        prompt.start().unwrap();
        let bytes = prompt.dispatch(&context());
        let mut parser = crate::framing::Parser::new(8192);
        let mut frames = Vec::new();
        parser.feed(&bytes, |frame| frames.push(frame)).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].op, "PROMPT_RESULT");
        assert_eq!(frames[0].field_str(0), Some("stable-token"));
        assert_eq!(frames[0].field_str(3), Some("9"));
        assert_eq!(frames[0].field_str(4), Some("9"));
        assert!(frames[0].field_str(5).unwrap().contains("project"));
        assert!(frames[0].field_str(7).unwrap().contains("%D{"));
    }
    #[test]
    fn sync_requests_never_follow_up_and_old_cancels_cannot_cancel_newer_generations() {
        let prompt = Prompt::default();
        prompt.start().unwrap();
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("prompt-generation-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(".git"), "gitdir: absent-private-fixture").unwrap();
        let mut frame = context();
        frame.fields[4] = directory.as_os_str().as_bytes().to_vec();
        frame.fields.extend([Vec::new(), b"sync".to_vec()]);
        assert_eq!(prompt.request(1, &frame, None), Some(Vec::new()));
        assert!(prompt.waiting(1));
        assert!(prompt.update_for(1, &frame, None).is_none(), "git pending");
        let overdue = prompt.overdue(1, &frame, None).unwrap();
        assert!(overdue.windows(13).any(|part| part == b"PROMPT_RESULT"));
        assert!(!prompt.waiting(1));
        assert!(prompt.overdue(1, &frame, None).is_none(), "one reply");
        assert!(prompt
            .inner
            .lock()
            .as_ref()
            .unwrap()
            .service
            .pending(&directory));
        frame.fields[3] = b"10".to_vec();
        assert!(prompt.request(1, &frame, None).is_some());
        prompt.cancel(1, 9);
        assert_eq!(
            prompt
                .inner
                .lock()
                .as_ref()
                .unwrap()
                .sessions
                .get(&1)
                .unwrap()
                .generation,
            10
        );
        assert!(prompt
            .inner
            .lock()
            .as_ref()
            .unwrap()
            .service
            .pending(&directory));
        prompt.cancel(1, 10);
        assert!(
            prompt
                .inner
                .lock()
                .as_ref()
                .unwrap()
                .service
                .pending(&directory),
            "a first job outlives Enter"
        );
        assert!(prompt.request(1, &frame, None).is_none());
        frame.fields[3] = b"11".to_vec();
        let again = prompt.request(1, &frame, None).unwrap();
        assert!(!again.is_empty(), "one wait per shell, across cancels");
        assert_eq!(prompt.request(2, &frame, None), Some(Vec::new()));
        prompt.cancel(1, 100);
        assert!(prompt
            .inner
            .lock()
            .as_ref()
            .unwrap()
            .service
            .pending(&directory));
        prompt.disconnect(2);
        assert!(prompt
            .inner
            .lock()
            .as_ref()
            .unwrap()
            .service
            .pending(&directory));
        let _ = std::fs::remove_dir_all(directory);
    }
}
