//! Bounded background state collection. No process::Command and no reactor I/O.
use crate::{
    types::{GitInfo, LoadLevel},
    DirectoryFacts,
};
use std::{
    collections::{HashMap, VecDeque},
    ffi::CString,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

#[derive(Debug, Clone)]
pub struct SystemSnapshot {
    pub hostname: String,
    pub load_1m: f32,
    pub load_level: LoadLevel,
}

pub fn sample_system() -> SystemSnapshot {
    let mut hostname = [0u8; 256];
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
    let mut load = 0.0f64;
    if unsafe { libc::getloadavg(&mut load, 1) } != 1 {
        load = 0.0;
    }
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

#[derive(Debug, Clone, Default)]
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
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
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
pub struct GitJob {
    pub directory: PathBuf,
    pub generation: u64,
    pub cancellation: Cancellation,
}
#[derive(Debug)]
pub struct Snapshot {
    pub worktree: Option<PathBuf>,
    pub project: Option<Project>,
    pub git: Option<GitInfo>,
    pub directory: DirectoryFacts,
    pub has_envrc: bool,
}

/// Explicit file markers discovered on the background lane, never on typing.
/// Preserve the caller's logical path so symlinked projects remain within cwd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub root: PathBuf,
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
    pub jobs: AtomicU64,
    pub job_us: AtomicU64,
    pub job_max_us: AtomicU64,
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
pub struct GitResult {
    pub directory: PathBuf,
    pub generation: u64,
    /// Time the worker spent collecting, excluding queue wait.
    pub elapsed: Duration,
    pub result: Result<Snapshot, String>,
}

#[derive(Clone)]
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
}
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
pub struct WorkStats {
    pub queued: usize,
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
    pub fn prune_cancelled(&self) {
        self.queue
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .retain(|job| !job.cancellation.cancelled());
    }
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
    pub fn system_snapshot(&self) -> Option<SystemSnapshot> {
        self.system
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .value
            .clone()
    }
    pub fn watcher(&self) -> &crate::watch::Handle {
        &self.watcher
    }
}

pub fn workers() -> std::io::Result<(GitSender, tokio::sync::mpsc::Receiver<GitResult>)> {
    let (sender, receiver, _) = workers_notified()?;
    Ok((sender, receiver))
}

pub fn workers_notified() -> std::io::Result<(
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
    for index in 0..2 {
        let queue = queue.clone();
        let results = results.clone();
        let ready = ready.clone();
        let watcher = watcher.clone();
        let system = system.clone();
        std::thread::Builder::new()
            .name(format!("flazsh-git-{index}"))
            .spawn(move || {
                while let Some(job) = queue.pop() {
                    let _running = RunningWork(queue.clone());
                    let started = Instant::now();
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        collect_cancellable(&job.directory, &job.cancellation)
                    }))
                    .unwrap_or_else(|_| Err("git worker panicked".into()));
                    let elapsed = started.elapsed();
                    let worktree = result
                        .as_ref()
                        .ok()
                        .and_then(|snapshot| snapshot.worktree.as_deref())
                        .unwrap_or(&job.directory);
                    watcher.counters().record_job(worktree, elapsed);
                    if elapsed >= SLOW_JOB {
                        tracing::warn!(
                            worktree = %worktree.display(),
                            elapsed_ms = elapsed.as_millis() as u64,
                            "slow git status job"
                        );
                    }
                    if job.cancellation.cancelled() {
                        continue;
                    }
                    system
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
                                watcher.register(plan);
                            }
                        }
                    }
                    if job.cancellation.cancelled() {
                        continue;
                    }
                    if results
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
                    ready.notify_one();
                }
            })?;
    }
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

pub fn collect(directory: &Path) -> Result<Snapshot, String> {
    collect_cancellable(directory, &Cancellation::default())
}
fn collect_cancellable(directory: &Path, cancellation: &Cancellation) -> Result<Snapshot, String> {
    cancellation.check()?;
    let facts = directory_facts(directory);
    cancellation.check()?;
    let project = project(directory, cancellation);
    let has_envrc = directory
        .ancestors()
        .take(64)
        .any(|parent| !cancellation.cancelled() && parent.join(".envrc").is_file());
    cancellation.check()?;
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
        Err(error) => return Err(error.to_string()),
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
        .map_err(|error| error.to_string())?;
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
    cancellation.check()?;
    repository
        .stash_foreach(|_, _, _| {
            if cancellation.cancelled() {
                return false;
            }
            info.stashes = info.stashes.saturating_add(1);
            true
        })
        .map_err(|error| error.to_string())?;
    cancellation.check()?;
    Ok(Snapshot {
        worktree,
        project,
        git: Some(info),
        directory: facts,
        has_envrc,
    })
}

pub fn directory_facts(directory: &Path) -> DirectoryFacts {
    use std::os::unix::ffi::OsStrExt;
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
        assert!(collect_cancellable(&job.directory, &job.cancellation)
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
}
