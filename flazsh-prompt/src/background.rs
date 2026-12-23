//! Bounded background state collection. Git jobs run in killable children; no reactor I/O.
use crate::{
    types::{GitInfo, LoadLevel},
    DirectoryFacts,
};
use flazsh_metrics::{model::AtomicHistogram, Histogram};
use std::{
    collections::{HashMap, VecDeque},
    ffi::CString,
    io::{BufRead, BufReader, Write},
    os::unix::process::CommandExt,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering},
        mpsc, Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

#[derive(Debug, Clone)]
/// Host name and load sampled for the prompt.
pub struct SystemSnapshot {
    /// Host name.
    pub hostname: String,
    /// One-minute load average.
    pub load_1m: f32,
    /// Load average relative to CPU count, classified.
    pub load_level: LoadLevel,
}

/// Reads the host name and load average now.
pub fn sample_system() -> SystemSnapshot {
    let mut hostname = [0u8; 256];
    // SAFETY: `hostname` is a live 256-byte buffer and its exact length is passed, so `gethostname` writes within bounds.
    let success = unsafe { libc::gethostname(hostname.as_mut_ptr().cast(), hostname.len()) } == 0;
    let length = hostname
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(hostname.len());
    let hostname = if success {
        String::from_utf8_lossy(&hostname[..length])
            .split('.')
            .next()
            .unwrap_or("host")
            .to_owned()
    } else {
        "host".into()
    };
    let load = load_average().unwrap_or(0.0);
    // SAFETY: `sysconf` takes a constant name and has no memory preconditions.
    let cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1) as f64;
    let load_level = if load / cpus >= 0.9 {
        LoadLevel::Critical
    } else if load / cpus >= 0.7 {
        LoadLevel::Warning
    } else {
        LoadLevel::Normal
    };
    SystemSnapshot {
        hostname,
        load_1m: load as f32,
        load_level,
    }
}

/// The one-minute load average.
fn load_average() -> Option<f64> {
    let mut load = 0.0f64;
    // SAFETY: `load` is a live f64 and the count is 1, so `getloadavg` writes within bounds.
    (unsafe { libc::getloadavg(&mut load, 1) } == 1).then_some(load)
}

/// The one-minute load average rounded to a tenth for the log; 0 when unavailable.
fn load_1m() -> f64 {
    load_average().map_or(0.0, |load| (load * 10.0).round() / 10.0)
}

#[derive(Debug, Clone, Default)]
/// Shared flag a caller sets to abandon a git job; clones share state.
pub struct Cancellation {
    cancelled: Arc<AtomicBool>,
    #[cfg(test)]
    checkpoint: Arc<Mutex<Option<Checkpoint>>>,
}
#[cfg(test)]
#[derive(Debug)]
struct Checkpoint {
    entered: mpsc::SyncSender<()>,
    release: mpsc::Receiver<()>,
}
impl Cancellation {
    /// Marks the job cancelled.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
    /// True once [`cancel`](Self::cancel) has been called.
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
    fn check(&self) -> Result<(), String> {
        #[cfg(test)]
        if let Some(checkpoint) = self
            .checkpoint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = checkpoint.entered.send(());
            let _ = checkpoint.release.recv();
        }
        if self.cancelled() {
            Err("git collection cancelled".into())
        } else {
            Ok(())
        }
    }
}

#[derive(Debug)]
/// A request to collect repository state for one directory.
pub struct GitJob {
    /// Directory to inspect.
    pub directory: PathBuf,
    /// Cache generation when queued, echoed in the result to detect stale answers.
    pub generation: u64,
    /// Lets the cache abandon the job when no one needs it.
    pub cancellation: Cancellation,
}
#[derive(Debug, serde::Serialize, serde::Deserialize)]
/// Everything collected about a directory in one background pass.
pub struct Snapshot {
    /// Root of the enclosing git worktree, if any.
    pub worktree: Option<PathBuf>,
    /// Detected project root and kind, if any.
    pub project: Option<Project>,
    /// Git status; `None` outside a repository.
    pub git: Option<GitInfo>,
    /// Filesystem facts for the directory.
    pub directory: DirectoryFacts,
    /// True if a `.envrc` applies to the directory.
    pub has_envrc: bool,
}

/// Explicit file markers discovered on the background lane, never on typing.
/// Preserve the caller's logical path so symlinked projects remain within cwd.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Project {
    /// Project root directory (logical path, symlinks preserved).
    pub root: PathBuf,
    /// Project type from its marker file; `None` for a bare git root.
    pub kind: Option<String>,
}

fn project(directory: &Path, cancellation: &Cancellation) -> Option<Project> {
    const MARKERS: &[(&str, &str)] = &[
        ("Cargo.toml", "rust"),
        ("package.json", "node"),
        ("pyproject.toml", "python"),
        ("go.mod", "go"),
        ("build.zig", "zig"),
        ("Gemfile", "ruby"),
        ("composer.json", "php"),
        ("pom.xml", "java"),
        ("build.gradle", "java"),
        ("build.gradle.kts", "java"),
    ];
    for parent in directory.ancestors().take(64) {
        if cancellation.cancelled() {
            return None;
        }
        let mut kinds = Vec::new();
        for (marker, kind) in MARKERS {
            if cancellation.cancelled() {
                return None;
            }
            if parent.join(marker).is_file() && !kinds.contains(kind) {
                kinds.push(*kind);
            }
        }
        if !kinds.is_empty() {
            return Some(Project {
                root: parent.to_owned(),
                kind: Some(kinds.join("+")),
            });
        }
        // A nested repository without markers must not inherit its parent's
        // language/project identity. Git-only context still provides its root.
        if parent.join(".git").exists() {
            return Some(Project {
                root: parent.to_owned(),
                kind: None,
            });
        }
    }
    None
}
/// Daemon-lifetime git-lane counters, shared by workers, watcher and cache.
#[derive(Debug, Default)]
pub struct GitCounters {
    /// Git jobs completed since start (count).
    pub jobs: AtomicU64,
    /// Total worker time spent on git jobs (microseconds).
    pub job_us: AtomicU64,
    /// Slowest single git job (microseconds).
    pub job_max_us: AtomicU64,
    /// Latency of each git job, for the snapshot histograms.
    pub job_hist: AtomicHistogram,
    /// Watcher events dropped because they fall under an ignored subtree.
    pub ignored_events: AtomicU64,
    /// Watch-driven recomputes postponed by the per-worktree cooldown.
    pub deferred: AtomicU64,
    /// Events the FSEvents/inotify callback received, before any filtering.
    pub watch_events: AtomicU64,
    /// Native stream starts. macOS: one per root started, never touching other
    /// roots. Elsewhere: each changed root set restarts the library's stream.
    pub watch_stream_restarts: AtomicU64,
    /// Current roots in the native stream (gauge).
    pub watch_stream_roots: AtomicU64,
    /// Current kqueue vnode watches: exact files and entries-only directories (gauge).
    pub watch_vnodes: AtomicU64,
    /// Jobs and worker microseconds per worktree (directory outside Git).
    worktrees: Mutex<HashMap<PathBuf, (u64, u64)>>,
}
/// Per-worktree job counters kept; past this the least-used one is dropped.
const WORKTREE_COUNTERS: usize = 256;
/// A git job slower than this is logged with its worktree.
const SLOW_JOB: Duration = Duration::from_secs(2);
impl GitCounters {
    fn record_job(&self, worktree: &Path, elapsed: Duration) {
        let us = elapsed.as_micros() as u64;
        self.jobs.fetch_add(1, Ordering::Relaxed);
        self.job_us.fetch_add(us, Ordering::Relaxed);
        self.job_max_us.fetch_max(us, Ordering::Relaxed);
        self.job_hist.record(us);
        let mut worktrees = self.worktrees.lock().unwrap_or_else(|e| e.into_inner());
        if worktrees.len() >= WORKTREE_COUNTERS && !worktrees.contains_key(worktree) {
            if let Some(victim) = worktrees
                .iter()
                .min_by_key(|(_, (jobs, _))| *jobs)
                .map(|(path, _)| path.clone())
            {
                worktrees.remove(&victim);
            }
        }
        let entry = worktrees.entry(worktree.to_owned()).or_default();
        entry.0 += 1;
        entry.1 += us;
    }
    /// The `n` worktrees with the most jobs: (worktree, jobs, worker microseconds).
    pub fn top_worktrees(&self, n: usize) -> Vec<(PathBuf, u64, u64)> {
        let mut top: Vec<_> = self
            .worktrees
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(path, (jobs, us))| (path.clone(), *jobs, *us))
            .collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top.truncate(n);
        top
    }
    /// Latency histograms by name, for the metrics snapshot.
    pub fn histograms(&self) -> Vec<(&'static str, Histogram)> {
        vec![("git_job", self.job_hist.snapshot())]
    }

    /// Counters and gauges as (stats name, value) pairs.
    pub fn pairs(&self) -> Vec<(&'static str, u64)> {
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        vec![
            ("git_jobs", get(&self.jobs)),
            ("git_job_us", get(&self.job_us)),
            ("git_job_max_us", get(&self.job_max_us)),
            ("git_ignored_events_dropped", get(&self.ignored_events)),
            ("git_deferred_recomputes", get(&self.deferred)),
            ("watch_events", get(&self.watch_events)),
            ("watch_stream_restarts", get(&self.watch_stream_restarts)),
            ("watch_stream_roots", get(&self.watch_stream_roots)),
            ("watch_vnodes", get(&self.watch_vnodes)),
        ]
    }
}

#[derive(Debug)]
/// A finished git job.
pub struct GitResult {
    /// Directory the job was for.
    pub directory: PathBuf,
    /// Generation of the originating [`GitJob`].
    pub generation: u64,
    /// Time the worker spent collecting, excluding queue wait.
    pub elapsed: Duration,
    /// The collected snapshot, or an error message.
    pub result: Result<Snapshot, String>,
}

#[derive(Clone)]
/// Handle for queuing git jobs onto the bounded worker pool; cheap to clone.
pub struct GitSender {
    queue: Arc<JobQueue>,
    _lifecycle: Arc<WorkerLifecycle>,
    watcher: crate::watch::Handle,
    system: Arc<Mutex<SystemSampler>>,
}

#[derive(Default)]
struct QueueState {
    jobs: VecDeque<GitJob>,
    closed: bool,
}
#[derive(Default)]
struct JobQueue {
    state: Mutex<QueueState>,
    available: Condvar,
    running: AtomicUsize,
    /// One per worker thread, for the watchdog.
    slots: Mutex<Vec<Arc<Slot>>>,
    /// Directories whose git job was killed or is stuck in a retired thread. Jobs for them
    /// are dropped until the backoff ends (or, for a retired thread, until it returns), so a
    /// repository that hangs cannot keep respawning children or capture the replacement workers.
    stuck: Mutex<Vec<Stuck>>,
}

/// A directory that hung its git job.
#[derive(Debug, Clone)]
struct Stuck {
    directory: PathBuf,
    /// The stage the job was in when it was stopped (see `Stage`).
    stage: u8,
    /// New jobs wait until this instant; `None` until the stuck thread returns.
    retry_at: Option<Instant>,
    /// Kills so far; each one doubles the next backoff.
    kills: u32,
}

/// Backoff after a kill: 1 minute, doubling, capped at 30 minutes.
const RETRY_FIRST: Duration = Duration::from_secs(60);
const RETRY_CAP: Duration = Duration::from_secs(30 * 60);
fn retry_backoff(kills: u32) -> Duration {
    (RETRY_FIRST * (1u32 << kills.saturating_sub(1).min(16))).min(RETRY_CAP)
}

/// What one worker is doing, for the watchdog.
#[derive(Default)]
struct Slot {
    /// When the current job started, in ms since `WORKER_EPOCH`; 0 while idle.
    started_ms: AtomicU64,
    /// The stage the job is in (see `Stage`).
    stage: AtomicU8,
    /// Replaced after getting stuck: the thread exits when its job returns.
    retired: AtomicBool,
    directory: Mutex<PathBuf>,
    /// The job's child process while one runs. Cleared under this lock before the child is
    /// reaped, so the watchdog never signals a pid that was reused.
    child: Mutex<Option<u32>>,
    /// The watchdog killed this job's child; the worker reads it when the child is gone.
    killed: AtomicBool,
}

/// Where a git job is, for a stuck-job warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Stage {
    Probe = 1,
    Open = 2,
    Upstream = 3,
    Status = 4,
    Stash = 5,
}
impl Stage {
    fn name(stage: u8) -> &'static str {
        match stage {
            1 => "probe",
            2 => "open",
            3 => "upstream",
            4 => "status",
            5 => "stash",
            _ => "idle",
        }
    }
}

/// Two workers serve every shell. A git job runs in a child process; past `STUCK_AFTER` the
/// watchdog kills the child, frees its worker at once, and backs off the directory. A job that
/// runs in-thread (no child could be spawned) still cannot be interrupted (libgit2), so it is
/// replaced, up to `MAX_WORKER_THREADS` threads alive at once.
const WORKERS: usize = 2;
const MAX_WORKER_THREADS: usize = 4;
const STUCK_AFTER: Duration = Duration::from_secs(20);
static WORKER_EPOCH: OnceLock<Instant> = OnceLock::new();
fn worker_now_ms() -> u64 {
    let epoch = *WORKER_EPOCH.get_or_init(Instant::now);
    (epoch.elapsed().as_millis() as u64).max(1)
}

/// Collects one directory's state in-thread; injectable so tests can simulate a hang.
/// Reports each stage it enters.
type Collector = Arc<
    dyn Fn(&Path, &Cancellation, &mut Phases, &dyn Fn(Stage)) -> Result<Snapshot, String>
        + Send
        + Sync,
>;
/// The command that runs one git job in a child (`flazsh __git-job <dir>` in the daemon).
type JobRunner = Arc<dyn Fn(&Path) -> Command + Send + Sync>;
struct RunningWork(Arc<JobQueue>);
impl Drop for RunningWork {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::AcqRel);
    }
}
struct WorkerLifecycle(Arc<JobQueue>);
impl Drop for WorkerLifecycle {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        for job in state.jobs.drain(..) {
            job.cancellation.cancel();
        }
        drop(state);
        self.0.available.notify_all();
    }
}
impl JobQueue {
    /// A directory whose job was stuck is skipped until its retry time (or, retired, until
    /// its thread returns).
    fn skipped(&self, directory: &Path, now: Instant) -> bool {
        self.stuck
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|stuck| stuck.directory == directory && stuck.retry_at.is_none_or(|at| now < at))
    }
    /// Records a kill: the directory waits out the next, doubled backoff.
    fn mark_killed(&self, directory: PathBuf, stage: u8) {
        let mut stuck = self.stuck.lock().unwrap_or_else(|e| e.into_inner());
        // A directory nobody asks about again would stay listed for good: forget those whose
        // backoff ended longer ago than the longest backoff (their kill count has cooled).
        let now = Instant::now();
        stuck.retain(|entry| entry.retry_at.is_none_or(|at| now < at + RETRY_CAP));
        let index = match stuck.iter().position(|entry| entry.directory == directory) {
            Some(index) => index,
            None => {
                stuck.push(Stuck {
                    directory,
                    stage,
                    retry_at: None,
                    kills: 0,
                });
                stuck.len() - 1
            }
        };
        let entry = &mut stuck[index];
        entry.stage = stage;
        entry.kills += 1;
        entry.retry_at = Some(Instant::now() + retry_backoff(entry.kills));
    }
    fn pop(&self) -> Option<GitJob> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.closed {
                return None;
            }
            if let Some(job) = state.jobs.pop_front() {
                if job.cancellation.cancelled() {
                    continue;
                }
                if self.skipped(&job.directory, Instant::now()) {
                    job.cancellation.cancel();
                    continue;
                }
                self.running.fetch_add(1, Ordering::AcqRel);
                return Some(job);
            }
            state = self
                .available
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}
#[derive(Debug, Clone, Copy, Default)]
/// Point-in-time worker load.
pub struct WorkStats {
    /// Jobs waiting in the queue.
    pub queued: usize,
    /// Jobs currently executing.
    pub running: usize,
}

#[derive(Default)]
struct SystemSampler {
    value: Option<SystemSnapshot>,
    sampled_at: Option<Instant>,
}
impl SystemSampler {
    fn sample(&mut self, now: Instant) {
        if self
            .sampled_at
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(2))
        {
            self.value = Some(sample_system());
            self.sampled_at = Some(now);
        }
    }
}
impl GitSender {
    /// A full queue is a cache miss/fallback, never a reason to wait on the prompt.
    pub fn request(&self, job: GitJob) -> Result<(), mpsc::TrySendError<GitJob>> {
        let mut state = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
        state.jobs.retain(|job| !job.cancellation.cancelled());
        if state.closed {
            return Err(mpsc::TrySendError::Disconnected(job));
        }
        if state.jobs.len() >= 64 {
            return Err(mpsc::TrySendError::Full(job));
        }
        state.jobs.push_back(job);
        self.queue.available.notify_one();
        Ok(())
    }
    /// Drops queued jobs that were cancelled.
    pub fn prune_cancelled(&self) {
        self.queue
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .retain(|job| !job.cancellation.cancelled());
    }
    /// Current queue depth and running job count.
    pub fn work_stats(&self) -> WorkStats {
        WorkStats {
            queued: self
                .queue
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .jobs
                .len(),
            running: self.queue.running.load(Ordering::Acquire),
        }
    }
    /// Last sampled host load, if a worker has sampled yet.
    pub fn system_snapshot(&self) -> Option<SystemSnapshot> {
        self.system
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .value
            .clone()
    }
    /// The shared filesystem watcher.
    pub fn watcher(&self) -> &crate::watch::Handle {
        &self.watcher
    }
}

/// Starts the git worker pool; returns the job sender and the result receiver.
pub fn workers() -> std::io::Result<(GitSender, tokio::sync::mpsc::Receiver<GitResult>)> {
    let (sender, receiver, _) = workers_notified()?;
    Ok((sender, receiver))
}

/// Like [`workers`], also returning a `Notify` signalled when a result or watch event is ready.
pub fn workers_notified() -> std::io::Result<(
    GitSender,
    tokio::sync::mpsc::Receiver<GitResult>,
    Arc<tokio::sync::Notify>,
)> {
    workers_with(
        Arc::new(
            |directory: &Path,
             cancellation: &Cancellation,
             phases: &mut Phases,
             stage: &dyn Fn(Stage)| {
                collect_cancellable(directory, cancellation, phases, stage)
            },
        ),
        Some(Arc::new(child_command)),
        STUCK_AFTER,
    )
}

/// The daemon's own binary, run as `__git-job <dir>` (see [`run_job_child`]).
fn child_command(directory: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap_or_default());
    command.arg("__git-job").arg(directory);
    command
}

/// Everything a worker thread needs, cloned per thread.
#[derive(Clone)]
struct WorkerContext {
    queue: Arc<JobQueue>,
    results: tokio::sync::mpsc::Sender<GitResult>,
    ready: Arc<tokio::sync::Notify>,
    watcher: crate::watch::Handle,
    system: Arc<Mutex<SystemSampler>>,
    collector: Collector,
    runner: Option<JobRunner>,
}

fn workers_with(
    collector: Collector,
    runner: Option<JobRunner>,
    stuck_after: Duration,
) -> std::io::Result<(
    GitSender,
    tokio::sync::mpsc::Receiver<GitResult>,
    Arc<tokio::sync::Notify>,
)> {
    let queue = Arc::new(JobQueue::default());
    let lifecycle = Arc::new(WorkerLifecycle(queue.clone()));
    let (results, completed) = tokio::sync::mpsc::channel(128);
    let ready = Arc::new(tokio::sync::Notify::new());
    let watcher = crate::watch::start(ready.clone())?;
    static SYSTEM: OnceLock<Arc<Mutex<SystemSampler>>> = OnceLock::new();
    let system = SYSTEM
        .get_or_init(|| Arc::new(Mutex::new(SystemSampler::default())))
        .clone();
    let context = WorkerContext {
        queue: queue.clone(),
        results,
        ready: ready.clone(),
        watcher: watcher.clone(),
        system: system.clone(),
        collector,
        runner,
    };
    for _ in 0..WORKERS {
        spawn_worker(&context)?;
    }
    spawn_watchdog(context, stuck_after)?;
    Ok((
        GitSender {
            queue,
            _lifecycle: lifecycle,
            watcher,
            system,
        },
        completed,
        ready,
    ))
}

fn spawn_worker(context: &WorkerContext) -> std::io::Result<()> {
    let slot = Arc::new(Slot::default());
    let index = {
        let mut slots = context
            .queue
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        slots.push(slot.clone());
        slots.len() - 1
    };
    let worker = context.clone();
    let worker_slot = slot.clone();
    std::thread::Builder::new()
        .name(format!("flazsh-git-{index}"))
        .spawn(move || run_worker(worker, worker_slot))
        .map(|_| ())
        .inspect_err(|_| {
            // Never leave a slot without a thread behind it.
            context
                .queue
                .slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|other| !Arc::ptr_eq(other, &slot));
        })
}

/// The watchdog: a job past `stuck_after` has its child killed (the worker then frees at once),
/// or, for an in-thread job, its worker retired and replaced, so one repository that hangs
/// libgit2 (which cannot be interrupted) never starves the lane.
fn spawn_watchdog(context: WorkerContext, stuck_after: Duration) -> std::io::Result<()> {
    let poll = (stuck_after / 4).clamp(Duration::from_millis(20), Duration::from_secs(2));
    let stuck_ms = stuck_after.as_millis() as u64;
    std::thread::Builder::new()
        .name("flazsh-git-watchdog".into())
        .spawn(move || loop {
            std::thread::sleep(poll);
            if context
                .queue
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .closed
            {
                return;
            }
            let now = worker_now_ms();
            let slots = context
                .queue
                .slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            for slot in &slots {
                let started = slot.started_ms.load(Ordering::Acquire);
                if started == 0 || now - started < stuck_ms {
                    continue;
                }
                let child = *slot.child.lock().unwrap_or_else(|e| e.into_inner());
                match child {
                    Some(pid) => kill_child(&context, slot, pid, now - started),
                    None if !slot.retired.load(Ordering::Acquire) => {
                        retire_worker(&context, slot, now - started);
                    }
                    None => {}
                }
            }
        })
        .map(|_| ())
}

/// Kills a stuck job's child and everything it started (its process group, so a grandchild
/// holding the stdout pipe cannot keep the worker blocked in the read loop).
fn kill_child(context: &WorkerContext, slot: &Slot, pid: u32, stuck_ms: u64) {
    let directory = slot
        .directory
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let stage = slot.stage.load(Ordering::Relaxed);
    signal_child(slot, pid, || {
        tracing::warn!(
            directory = %directory.display(),
            stage = Stage::name(stage),
            stuck_ms,
            "git job stuck; killing its child"
        );
        context.queue.mark_killed(directory.clone(), stage);
    });
}

/// Signals `pid` only while it is still this slot's unreaped child. The lock on `child` is held
/// across the check and the signal, and the worker clears `child` before it reaps, so the pid
/// is still ours. A job that finished (and a next one that started in the slot) is left alone,
/// and is never marked killed. Runs `before` first, once the pid is confirmed.
fn signal_child(slot: &Slot, pid: u32, before: impl FnOnce()) -> bool {
    let guard = slot.child.lock().unwrap_or_else(|e| e.into_inner());
    if *guard != Some(pid) || slot.killed.swap(true, Ordering::AcqRel) {
        return false;
    }
    before();
    // SAFETY: `pid` is this slot's live child and its own process group leader (see
    // `run_in_child`); it is unreaped while `guard` says so, so neither id can be reused.
    unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
    true
}

/// Retires an in-thread job's worker and starts a replacement, up to the cap.
fn retire_worker(context: &WorkerContext, slot: &Slot, stuck_ms: u64) {
    let directory = slot
        .directory
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let stage = slot.stage.load(Ordering::Relaxed);
    tracing::warn!(
        directory = %directory.display(),
        stage = Stage::name(stage),
        stuck_ms,
        "git job stuck; replacing its worker"
    );
    slot.retired.store(true, Ordering::Release);
    context
        .queue
        .stuck
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Stuck {
            directory,
            stage,
            retry_at: None,
            kills: 0,
        });
    let alive = context
        .queue
        .slots
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len();
    if alive < MAX_WORKER_THREADS {
        let _ = spawn_worker(context);
    } else {
        tracing::warn!(alive, "git workers at their cap; not replacing");
    }
}

/// Git job children that could not be spawned (EMFILE, EAGAIN under load), since start.
static SPAWN_FAILURES: AtomicU64 = AtomicU64::new(0);
/// Count of git children that failed to spawn since start.
pub fn child_spawn_failures() -> u64 {
    SPAWN_FAILURES.load(Ordering::Relaxed)
}

/// The result of a job whose child the watchdog killed.
const KILLED: &str = "git job killed at its deadline";

/// Runs one job in a child the watchdog can kill. `None` when no child result came back and
/// the job was not killed (the child could not run): the caller then runs it in-thread.
fn run_in_child(
    runner: &JobRunner,
    directory: &Path,
    slot: &Slot,
    phases: &mut Phases,
) -> Option<Result<Snapshot, String>> {
    let mut child = match runner(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            let failures = SPAWN_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
            tracing::warn!(
                directory = %directory.display(),
                %error,
                failures,
                "git job child did not start; collecting in-thread (not interruptible)"
            );
            return None;
        }
    };
    *slot.child.lock().unwrap_or_else(|e| e.into_inner()) = Some(child.id());
    let mut reply = None;
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(stage) = line.strip_prefix("stage ").and_then(|n| n.parse().ok()) {
                slot.stage.store(stage, Ordering::Relaxed);
            } else if let Some(json) = line.strip_prefix("R ") {
                reply = serde_json::from_str::<ChildReply>(json).ok();
            }
        }
    }
    *slot.child.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let _ = child.wait();
    let killed = slot.killed.swap(false, Ordering::AcqRel);
    match reply {
        Some(reply) => {
            *phases = Phases::from_micros(reply.phases_us);
            Some(reply.result)
        }
        None if killed => Some(Err(KILLED.into())),
        None => None,
    }
}

fn run_worker(context: WorkerContext, slot: Arc<Slot>) {
    let queue = context.queue.clone();
    while let Some(job) = queue.pop() {
        let _running = RunningWork(queue.clone());
        let started = Instant::now();
        let mut phases = Phases::default();
        slot.stage.store(Stage::Probe as u8, Ordering::Relaxed);
        *slot.directory.lock().unwrap_or_else(|e| e.into_inner()) = job.directory.clone();
        slot.started_ms.store(worker_now_ms(), Ordering::Release);
        let in_child = context
            .runner
            .as_ref()
            .and_then(|runner| run_in_child(runner, &job.directory, &slot, &mut phases));
        let result = match in_child {
            Some(result) => result,
            None => catch_unwind(AssertUnwindSafe(|| {
                (context.collector)(&job.directory, &job.cancellation, &mut phases, &|stage| {
                    slot.stage.store(stage as u8, Ordering::Relaxed);
                })
            }))
            .unwrap_or_else(|_| Err("git worker panicked".into())),
        };
        let elapsed = started.elapsed();
        slot.started_ms.store(0, Ordering::Release);
        if slot.retired.load(Ordering::Acquire) {
            // A replacement took this worker's place while it was stuck.
            queue
                .stuck
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|stuck| stuck.directory != job.directory);
            tracing::warn!(
                directory = %job.directory.display(),
                elapsed_ms = elapsed.as_millis() as u64,
                ok = result.is_ok(),
                "stuck git job returned; its worker exits"
            );
            queue
                .slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|other| !Arc::ptr_eq(other, &slot));
            return;
        }
        // The directory answered (or failed on its own terms): its backoff, if any, ends.
        if result.as_ref().err().map(String::as_str) != Some(KILLED) {
            queue
                .stuck
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|stuck| stuck.directory != job.directory);
        }
        let worktree = result
            .as_ref()
            .ok()
            .and_then(|snapshot| snapshot.worktree.as_deref())
            .unwrap_or(&job.directory);
        context.watcher.counters().record_job(worktree, elapsed);
        if elapsed >= SLOW_JOB {
            let ms = |phase: Duration| phase.as_millis() as u64;
            tracing::warn!(
                worktree = %worktree.display(),
                elapsed_ms = ms(elapsed),
                probe_ms = ms(phases.probe),
                open_ms = ms(phases.open),
                upstream_ms = ms(phases.upstream),
                status_ms = ms(phases.status),
                stash_ms = ms(phases.stash),
                ok = result.is_ok(),
                error = result.as_ref().err().map_or("", String::as_str),
                load_1m = load_1m(),
                "slow git status job"
            );
        }
        if job.cancellation.cancelled() {
            continue;
        }
        context
            .system
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sample(Instant::now());
        if let Ok(snapshot) = &result {
            if let Some(plan) = crate::watch::Plan::discover_cancellable(
                &job.directory,
                snapshot.worktree.as_deref(),
                &job.cancellation,
            ) {
                if !job.cancellation.cancelled() {
                    context.watcher.register(plan);
                }
            }
        }
        if job.cancellation.cancelled() {
            continue;
        }
        if context
            .results
            .blocking_send(GitResult {
                directory: job.directory,
                generation: job.generation,
                elapsed,
                result,
            })
            .is_err()
        {
            break;
        }
        context.ready.notify_one();
    }
}

/// Collects a [`Snapshot`] for `directory` synchronously (blocking, not cancellable).
pub fn collect(directory: &Path) -> Result<Snapshot, String> {
    collect_cancellable(
        directory,
        &Cancellation::default(),
        &mut Phases::default(),
        &|_| {},
    )
}

/// The reply the child writes last, on one `R <json>` line.
#[derive(serde::Serialize, serde::Deserialize)]
struct ChildReply {
    result: Result<Snapshot, String>,
    /// [`Phases`] in microseconds, in field order.
    phases_us: [u64; 5],
}

/// The killable child (`flazsh __git-job <dir>`): one git job. It prints `stage <n>` as it
/// moves between stages, then `R <json>`. The daemon's watchdog kills it at the deadline.
pub fn run_job_child(directory: &Path) -> i32 {
    let report = |stage: Stage| {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "stage {}", stage as u8).and_then(|()| out.flush());
    };
    let mut phases = Phases::default();
    let result = collect_cancellable(directory, &Cancellation::default(), &mut phases, &report);
    let reply = ChildReply {
        result,
        phases_us: phases.micros(),
    };
    let Ok(json) = serde_json::to_string(&reply) else {
        return 1;
    };
    let mut out = std::io::stdout().lock();
    match writeln!(out, "R {json}").and_then(|()| out.flush()) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// A libgit2 failure as the job log shows it: class, code and message. The message
/// is redacted of paths; the worktree is already logged on its own field.
fn git_error(error: &git2::Error) -> String {
    format!(
        "class={:?} code={:?} message={}",
        error.class(),
        error.code(),
        redact_paths(error.message())
    )
}

/// Replaces each quote- or space-delimited word that holds a `/` with `<path>`.
fn redact_paths(message: &str) -> String {
    fn flush(word: &mut String, out: &mut String) {
        out.push_str(if word.contains('/') { "<path>" } else { word });
        word.clear();
    }
    let mut out = String::with_capacity(message.len());
    let mut word = String::new();
    for ch in message.chars() {
        if ch.is_whitespace() || ch == '\'' || ch == '"' {
            flush(&mut word, &mut out);
            out.push(ch);
        } else {
            word.push(ch);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// Where a git job spent its time. Logged only for a slow job, so a slow
/// status, a slow upstream walk and a machine that is still booting can be
/// told apart from the log alone.
/// A job that failed or was cancelled stops early: the phase it was in, and
/// every later one, stay 0, so the phases then sum to less than the job.
#[derive(Debug, Default, Clone, Copy)]
struct Phases {
    /// Directory facts, project markers and `.envrc` lookups.
    probe: Duration,
    /// Repository discovery and the branch name.
    open: Duration,
    /// Ahead/behind against the upstream.
    upstream: Duration,
    /// The working-tree status.
    status: Duration,
    /// Counting stashes.
    stash: Duration,
}

impl Phases {
    fn micros(&self) -> [u64; 5] {
        [
            self.probe,
            self.open,
            self.upstream,
            self.status,
            self.stash,
        ]
        .map(|phase| phase.as_micros() as u64)
    }
    fn from_micros(us: [u64; 5]) -> Self {
        let phase = |value: u64| Duration::from_micros(value);
        Self {
            probe: phase(us[0]),
            open: phase(us[1]),
            upstream: phase(us[2]),
            status: phase(us[3]),
            stash: phase(us[4]),
        }
    }
}

/// Lap timer for [`Phases`]: each call returns the time since the last one.
struct Lap(Instant);
impl Lap {
    fn next(&mut self) -> Duration {
        let now = Instant::now();
        let elapsed = now - self.0;
        self.0 = now;
        elapsed
    }
}

fn collect_cancellable(
    directory: &Path,
    cancellation: &Cancellation,
    phases: &mut Phases,
    stage: &dyn Fn(Stage),
) -> Result<Snapshot, String> {
    let enter = |next: Stage| stage(next);
    enter(Stage::Probe);
    let mut lap = Lap(Instant::now());
    cancellation.check()?;
    let facts = directory_facts(directory);
    cancellation.check()?;
    let project = project(directory, cancellation);
    let has_envrc = directory
        .ancestors()
        .take(64)
        .any(|parent| !cancellation.cancelled() && parent.join(".envrc").is_file());
    cancellation.check()?;
    phases.probe = lap.next();
    enter(Stage::Open);
    let mut repository = match git2::Repository::discover(directory) {
        Ok(repository) => repository,
        Err(error) if error.code() == git2::ErrorCode::NotFound => {
            return Ok(Snapshot {
                worktree: None,
                project,
                git: None,
                directory: facts,
                has_envrc,
            })
        }
        Err(error) => return Err(git_error(&error)),
    };
    cancellation.check()?;
    let worktree = repository
        .workdir()
        .map(Path::to_owned)
        .or_else(|| Some(repository.path().to_owned()))
        .map(|path| std::fs::canonicalize(&path).unwrap_or(path));
    let branch = match repository.head() {
        Ok(head) if head.is_branch() => head.shorthand().unwrap_or("HEAD").to_owned(),
        Ok(head) => head
            .target()
            .map(|id| id.to_string().chars().take(8).collect())
            .unwrap_or_else(|| "HEAD".into()),
        Err(_) => repository
            .find_reference("HEAD")
            .ok()
            .and_then(|head| {
                head.symbolic_target().ok().flatten().map(|target| {
                    target
                        .strip_prefix("refs/heads/")
                        .unwrap_or(target)
                        .to_owned()
                })
            })
            .unwrap_or_else(|| "HEAD".into()),
    };
    let mut info = GitInfo {
        branch,
        ..Default::default()
    };
    phases.open = lap.next();
    enter(Stage::Upstream);
    cancellation.check()?;
    if let Ok(head) = repository.head() {
        if let Ok(name) = head.shorthand() {
            if let Ok(branch) = repository.find_branch(name, git2::BranchType::Local) {
                if let Ok(upstream) = branch.upstream() {
                    if let (Some(local), Some(remote)) = (head.target(), upstream.get().target()) {
                        cancellation.check()?;
                        if let Ok((ahead, behind)) = repository.graph_ahead_behind(local, remote) {
                            info.ahead = ahead.try_into().unwrap_or(u32::MAX);
                            info.behind = behind.try_into().unwrap_or(u32::MAX);
                        }
                    }
                }
            }
        }
    }
    phases.upstream = lap.next();
    enter(Stage::Status);
    cancellation.check()?;
    let mut options = git2::StatusOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(false)
        .include_ignored(false)
        .renames_head_to_index(true)
        .renames_index_to_workdir(false);
    let statuses = repository
        .statuses(Some(&mut options))
        .map_err(|error| git_error(&error))?;
    cancellation.check()?;
    for entry in statuses.iter() {
        cancellation.check()?;
        let status = entry.status();
        if status.is_conflicted() {
            info.conflicted = info.conflicted.saturating_add(1);
            continue;
        }
        if status.intersects(
            git2::Status::INDEX_NEW
                | git2::Status::INDEX_MODIFIED
                | git2::Status::INDEX_DELETED
                | git2::Status::INDEX_RENAMED
                | git2::Status::INDEX_TYPECHANGE,
        ) {
            info.staged = info.staged.saturating_add(1);
        }
        if status.intersects(
            git2::Status::WT_MODIFIED
                | git2::Status::WT_DELETED
                | git2::Status::WT_RENAMED
                | git2::Status::WT_TYPECHANGE,
        ) {
            info.unstaged = info.unstaged.saturating_add(1);
        }
        if status.is_wt_new() {
            info.untracked = info.untracked.saturating_add(1);
        }
    }
    drop(statuses);
    phases.status = lap.next();
    enter(Stage::Stash);
    cancellation.check()?;
    repository
        .stash_foreach(|_, _, _| {
            if cancellation.cancelled() {
                return false;
            }
            info.stashes = info.stashes.saturating_add(1);
            true
        })
        .map_err(|error| git_error(&error))?;
    phases.stash = lap.next();
    cancellation.check()?;
    Ok(Snapshot {
        worktree,
        project,
        git: Some(info),
        directory: facts,
        has_envrc,
    })
}

/// Probes `directory` for a virtualenv and write access.
pub fn directory_facts(directory: &Path) -> DirectoryFacts {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: `path` is a NUL-terminated `CString` that outlives the call; `access` only reads it.
    let writable = CString::new(directory.as_os_str().as_bytes())
        .ok()
        .is_some_and(|path| unsafe { libc::access(path.as_ptr(), libc::W_OK) } == 0);
    DirectoryFacts {
        has_venv: directory.join("venv").is_dir() || directory.join(".venv").is_dir(),
        writable,
    }
}

#[cfg(test)]
mod sampler_tests {
    use super::*;
    #[test]
    fn system_sampling_is_coalesced_for_two_seconds() {
        let mut sampler = SystemSampler::default();
        let now = Instant::now();
        sampler.sample(now);
        sampler.sample(now + Duration::from_millis(1999));
        assert_eq!(sampler.sampled_at, Some(now));
        sampler.sample(now + Duration::from_secs(2));
        assert_eq!(sampler.sampled_at, Some(now + Duration::from_secs(2)));
    }
    #[test]
    fn a_jobs_phases_are_timed_within_its_own_duration() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("flazsh-phases-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        git2::Repository::init(&directory).unwrap();
        let mut phases = Phases::default();
        let started = Instant::now();
        let snapshot =
            collect_cancellable(&directory, &Cancellation::default(), &mut phases, &|_| {});
        let elapsed = started.elapsed();
        let _ = std::fs::remove_dir_all(&directory);
        assert!(snapshot.unwrap().git.is_some());
        let timed = phases.probe + phases.open + phases.upstream + phases.status + phases.stash;
        assert!(timed <= elapsed, "{phases:?} within {elapsed:?}");
        assert!(phases.status > Duration::ZERO, "{phases:?}");
        assert!((0.0..10_000.0).contains(&load_1m()));
    }
    #[test]
    fn a_stuck_job_is_replaced_and_its_directory_skipped_until_it_returns() {
        // libgit2 cannot be interrupted, so a hanging repository must not hold a worker.
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Arc::new(Mutex::new(released));
        let collector: Collector = Arc::new(move |directory, _cancellation, _phases, stage| {
            stage(Stage::Open);
            if directory.ends_with("hang") {
                let _ = released.lock().unwrap().recv();
            }
            Ok(Snapshot {
                worktree: None,
                project: None,
                git: None,
                directory: DirectoryFacts::default(),
                has_envrc: false,
            })
        });
        let (sender, mut results, _ready) =
            workers_with(collector, None, Duration::from_millis(150)).unwrap();
        let job = |directory: &str, generation| GitJob {
            directory: PathBuf::from(directory),
            generation,
            cancellation: Cancellation::default(),
        };
        let receive = |results: &mut tokio::sync::mpsc::Receiver<GitResult>, wait: Duration| {
            let deadline = Instant::now() + wait;
            loop {
                if let Ok(result) = results.try_recv() {
                    return Some(result);
                }
                if Instant::now() > deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        // Both workers hang.
        sender.request(job("/fixture/a/hang", 1)).unwrap();
        sender.request(job("/fixture/b/hang", 2)).unwrap();
        let slots = || sender.queue.slots.lock().unwrap().len();
        let deadline = Instant::now() + Duration::from_secs(10);
        while slots() != MAX_WORKER_THREADS && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(slots(), MAX_WORKER_THREADS, "two stuck + two replacements");
        // A new job for a stuck directory is dropped; others are served.
        sender.request(job("/fixture/a/hang", 3)).unwrap();
        sender.request(job("/fixture/fine", 4)).unwrap();
        let served = receive(&mut results, Duration::from_secs(5))
            .expect("a replacement serves other directories");
        assert_eq!(served.generation, 4);
        // When the stuck jobs return, their workers exit and the directory is served again.
        release.send(()).unwrap();
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while slots() != WORKERS && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(slots(), WORKERS);
        assert!(sender.queue.stuck.lock().unwrap().is_empty());
        assert!(
            receive(&mut results, Duration::from_millis(300)).is_none(),
            "stale results of stuck jobs are dropped"
        );
    }
    fn empty_snapshot() -> Snapshot {
        Snapshot {
            worktree: None,
            project: None,
            git: None,
            directory: DirectoryFacts::default(),
            has_envrc: false,
        }
    }
    fn serve_one(runner: JobRunner, stuck_after: Duration) -> (GitResult, Duration) {
        let collector: Collector = Arc::new(|_, _, _, _| Ok(empty_snapshot()));
        let (sender, mut results, _ready) =
            workers_with(collector, Some(runner), stuck_after).unwrap();
        let started = Instant::now();
        sender
            .request(GitJob {
                directory: PathBuf::from("/fixture/one"),
                generation: 1,
                cancellation: Cancellation::default(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(result) = results.try_recv() {
                return (result, started.elapsed());
            }
            assert!(Instant::now() < deadline, "no result");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[test]
    fn a_grandchild_holding_the_pipe_does_not_outlive_the_kill() {
        // `sh` waits on a `sleep` that inherits stdout: killing only `sh` leaves the read loop
        // blocked until the sleep ends (30 s). The process group dies together.
        let runner: JobRunner = Arc::new(|_| {
            let mut command = Command::new("sh");
            command.args(["-c", "sleep 30 & wait"]);
            command
        });
        let (result, took) = serve_one(runner, Duration::from_millis(150));
        assert_eq!(result.result.unwrap_err(), KILLED);
        assert!(took < Duration::from_secs(5), "worker blocked {took:?}");
    }
    #[test]
    fn a_child_that_cannot_spawn_is_counted_and_the_job_runs_in_thread() {
        let before = child_spawn_failures();
        let runner: JobRunner = Arc::new(|_| Command::new("/nonexistent/flazsh-git-job"));
        let (result, _) = serve_one(runner, Duration::from_secs(20));
        assert!(result.result.is_ok(), "the in-thread collector served it");
        assert!(child_spawn_failures() > before);
    }
    #[test]
    fn a_finished_job_is_not_signalled_or_marked_killed_after_its_slot_moved_on() {
        let slot = Slot::default();
        // The slot now runs a newer child (pid 2); the watchdog saw the old one (pid 1).
        *slot.child.lock().unwrap() = Some(2);
        let mut ran = false;
        assert!(!signal_child(&slot, 1, || ran = true));
        assert!(!ran && !slot.killed.load(Ordering::Acquire));
        // The slot's own child (a group leader, as `run_in_child` makes it) is killed.
        let mut child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        *slot.child.lock().unwrap() = Some(child.id());
        assert!(signal_child(&slot, child.id(), || ran = true));
        assert!(ran && slot.killed.load(Ordering::Acquire));
        assert!(!signal_child(&slot, child.id(), || panic!("only once")));
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }
    #[test]
    fn stuck_entries_for_directories_never_revisited_are_forgotten() {
        let queue = JobQueue::default();
        let long_ago = Instant::now().checked_sub(RETRY_CAP + Duration::from_secs(60));
        let Some(long_ago) = long_ago else { return };
        let entry = |name: &str, retry_at| Stuck {
            directory: PathBuf::from(name),
            stage: 1,
            retry_at,
            kills: 3,
        };
        {
            let mut stuck = queue.stuck.lock().unwrap();
            stuck.push(entry("/gone", Some(long_ago)));
            stuck.push(entry("/retired", None));
        }
        queue.mark_killed(PathBuf::from("/new"), 1);
        let stuck = queue.stuck.lock().unwrap();
        let names: Vec<_> = stuck
            .iter()
            .map(|e| e.directory.to_str().unwrap())
            .collect();
        assert_eq!(names, ["/retired", "/new"]);
    }
    #[test]
    fn queued_cancellation_is_removed_and_running_cancellation_stops_before_collection() {
        let queue = Arc::new(JobQueue::default());
        let watcher = crate::watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
        let sender = GitSender {
            queue: queue.clone(),
            _lifecycle: Arc::new(WorkerLifecycle(queue.clone())),
            watcher,
            system: Arc::new(Mutex::new(SystemSampler::default())),
        };
        let queued = Cancellation::default();
        sender
            .request(GitJob {
                directory: PathBuf::from("/fixture/never-traverse-cancelled"),
                generation: 1,
                cancellation: queued.clone(),
            })
            .unwrap();
        assert_eq!(sender.work_stats().queued, 1);
        queued.cancel();
        sender.prune_cancelled();
        assert_eq!(sender.work_stats().queued, 0);
        let running = Cancellation::default();
        sender
            .request(GitJob {
                directory: PathBuf::from("/fixture/never-traverse-cancelled"),
                generation: 2,
                cancellation: running.clone(),
            })
            .unwrap();
        let job = queue.pop().unwrap();
        let guard = RunningWork(queue.clone());
        assert_eq!(sender.work_stats().running, 1);
        running.cancel();
        assert!(collect_cancellable(
            &job.directory,
            &job.cancellation,
            &mut Phases::default(),
            &|_| {}
        )
        .unwrap_err()
        .contains("cancelled"));
        assert!(
            crate::watch::Plan::discover_cancellable(&job.directory, None, &job.cancellation)
                .is_none()
        );
        drop(guard);
        assert_eq!(sender.work_stats().running, 0);
    }
    #[test]
    fn actual_workers_cancel_inflight_at_next_checkpoint_and_prune_queued_work() {
        let (sender, mut results) = workers().unwrap();
        let mut tokens = Vec::new();
        let mut releases = Vec::new();
        for generation in 1..=2 {
            let cancellation = Cancellation::default();
            let (entered, reached) = mpsc::sync_channel(1);
            let (release, released) = mpsc::sync_channel(1);
            *cancellation.checkpoint.lock().unwrap() = Some(Checkpoint {
                entered,
                release: released,
            });
            sender
                .request(GitJob {
                    directory: PathBuf::from("/fixture/cancelled-before-disk"),
                    generation,
                    cancellation: cancellation.clone(),
                })
                .unwrap();
            reached.recv_timeout(Duration::from_secs(3)).unwrap();
            tokens.push(cancellation);
            releases.push(release);
        }
        assert_eq!(sender.work_stats().running, 2);
        let queued = Cancellation::default();
        sender
            .request(GitJob {
                directory: PathBuf::from("/fixture/cancelled-queue"),
                generation: 3,
                cancellation: queued.clone(),
            })
            .unwrap();
        assert_eq!(sender.work_stats().queued, 1);
        queued.cancel();
        sender.prune_cancelled();
        assert_eq!(sender.work_stats().queued, 0);
        for token in tokens {
            token.cancel();
        }
        for release in releases {
            release.send(()).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while sender.work_stats().running != 0 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(results.try_recv().is_err());
        assert_eq!(sender.watcher().stats().worktrees, 0);
    }

    /// A child that prints the stages, then either hangs (`hang` in its path) or answers.
    fn child_runner(hung: Arc<AtomicUsize>) -> JobRunner {
        Arc::new(move |directory: &Path| {
            let mut command = Command::new("sh");
            if directory.to_string_lossy().contains("hang") {
                hung.fetch_add(1, Ordering::SeqCst);
                command.args(["-c", "echo \"stage 2\"; exec sleep 30"]);
            } else {
                command.args([
                    "-c",
                    "echo \"stage 4\"; echo 'R {\"result\":{\"Err\":\"fake\"},\"phases_us\":[0,0,0,0,0]}'",
                ]);
            }
            command
        })
    }
    fn child_job(directory: &str, generation: u64) -> GitJob {
        GitJob {
            directory: PathBuf::from(directory),
            generation,
            cancellation: Cancellation::default(),
        }
    }
    fn receive_result(
        results: &mut tokio::sync::mpsc::Receiver<GitResult>,
        wait: Duration,
    ) -> Option<GitResult> {
        let deadline = Instant::now() + wait;
        loop {
            if let Ok(result) = results.try_recv() {
                return Some(result);
            }
            if Instant::now() > deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_child_job_past_its_deadline_is_killed_and_its_slot_freed_with_its_stage() {
        let collector: Collector = Arc::new(|_, _, _, _| Err("in-thread fallback ran".into()));
        let (sender, mut results, _ready) = workers_with(
            collector,
            Some(child_runner(Arc::new(AtomicUsize::new(0)))),
            Duration::from_millis(150),
        )
        .unwrap();
        sender.request(child_job("/fixture/hang", 1)).unwrap();
        let killed =
            receive_result(&mut results, Duration::from_secs(5)).expect("killed job reports");
        assert_eq!(killed.result.unwrap_err(), KILLED);
        // The worker is free at once: no replacement thread, no running job.
        assert_eq!(sender.work_stats().running, 0);
        assert_eq!(sender.queue.slots.lock().unwrap().len(), WORKERS);
        let stuck = sender.queue.stuck.lock().unwrap();
        assert_eq!(stuck.len(), 1);
        assert_eq!(
            stuck[0].stage,
            Stage::Open as u8,
            "the warning names the stage"
        );
    }

    #[test]
    fn at_the_cap_a_new_directory_is_served_and_a_killed_one_waits_out_its_backoff() {
        let hung = Arc::new(AtomicUsize::new(0));
        let collector: Collector = Arc::new(|_, _, _, _| Err("in-thread fallback ran".into()));
        let (sender, mut results, _ready) = workers_with(
            collector,
            Some(child_runner(hung.clone())),
            Duration::from_millis(150),
        )
        .unwrap();
        // Both workers hang on children.
        sender.request(child_job("/fixture/hang-a", 1)).unwrap();
        sender.request(child_job("/fixture/hang-b", 2)).unwrap();
        for _ in 0..2 {
            receive_result(&mut results, Duration::from_secs(5)).expect("kill reports");
        }
        // Killed directories are skipped during backoff; a new directory gets its status.
        sender.request(child_job("/fixture/hang-a", 3)).unwrap();
        sender.request(child_job("/fixture/fine", 4)).unwrap();
        let served = receive_result(&mut results, Duration::from_secs(2)).expect("fine is served");
        assert_eq!(served.directory, PathBuf::from("/fixture/fine"));
        assert_eq!(
            hung.load(Ordering::SeqCst),
            2,
            "no child respawned during backoff"
        );
    }
}

#[cfg(test)]
mod git_error_tests {
    use super::*;

    #[test]
    fn paths_in_a_libgit2_message_are_redacted() {
        assert_eq!(
            redact_paths("failed to lock file '/work/x/.git/index.lock'"),
            "failed to lock file '<path>'"
        );
        assert_eq!(redact_paths("no ref found"), "no ref found");
    }

    #[test]
    fn a_failed_git_job_names_class_code_and_message_without_paths() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("flazsh-git-error-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        git2::Repository::init(&directory).unwrap();
        // A garbage index makes libgit2 fail when it reads the statuses.
        std::fs::write(directory.join(".git/index"), b"not an index").unwrap();
        let error = collect(&directory).unwrap_err();
        assert!(error.starts_with("class="), "{error}");
        assert!(
            error.contains(" code=") && error.contains(" message="),
            "{error}"
        );
        assert!(!error.contains('/'), "{error}");
        let _ = std::fs::remove_dir_all(&directory);
    }
}

#[cfg(test)]
mod histogram_tests {
    use super::*;

    #[test]
    fn each_git_job_adds_one_sample_to_the_git_job_histogram() {
        let counters = GitCounters::default();
        counters.record_job(Path::new("/w"), Duration::from_micros(300));
        counters.record_job(Path::new("/w"), Duration::from_micros(5_000));
        let histograms = counters.histograms();
        assert_eq!(histograms.len(), 1);
        assert_eq!(histograms[0].0, "git_job");
        assert_eq!(histograms[0].1.count(), 2);
        assert_eq!(histograms[0].1.buckets[Histogram::bucket(300)], 1);
    }
}
