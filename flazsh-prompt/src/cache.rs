//! Reactor-owned bounded cache. All repository and filesystem work stays in workers.
use crate::background::{self, GitJob, GitResult, GitSender, Snapshot};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

const CAPACITY: usize = 256;
const FRESH_FOR: Duration = Duration::from_secs(2);
const RETRY_AFTER: Duration = Duration::from_secs(1);
/// With native watch coverage, filesystem events (not the clock) decide when a
/// snapshot is outdated; this is only the silent safety revalidation interval.
const COVERED_FRESH_FOR: Duration = Duration::from_secs(30);
/// Watch-driven recompute spacing per worktree: ten job durations, bounded. An
/// agent writing files in a loop would otherwise keep two Git workers saturated.
const COOLDOWN_FACTOR: u32 = 10;
const COOLDOWN_MIN: Duration = Duration::from_secs(1);
const COOLDOWN_MAX: Duration = Duration::from_secs(10);
/// No prompt or keystroke from any shell in a worktree for this long: its
/// watch-driven cooldown doubles per recompute while writes continue.
const IDLE_AFTER: Duration = Duration::from_secs(120);
const IDLE_COOLDOWN_MAX: Duration = Duration::from_secs(60);
/// A worktree's watch group outlives its last shell by this much.
const LINGER: Duration = Duration::from_secs(120);

struct Cooldown {
    finished: Instant,
    duration: Duration,
    /// Last prompt or keystroke from a shell in this worktree.
    active: Instant,
    /// Recomputes finished while idle; each doubles the hold.
    idle_runs: u32,
}
impl Cooldown {
    fn until(&self) -> Instant {
        let base = (self.duration * COOLDOWN_FACTOR).clamp(COOLDOWN_MIN, COOLDOWN_MAX);
        let hold = if self.idle_runs == 0 {
            base
        } else {
            (base * (1 << self.idle_runs.min(6))).min(IDLE_COOLDOWN_MAX)
        };
        self.finished + hold
    }
}

struct Entry {
    snapshot: Option<Arc<Snapshot>>,
    pending: Option<u64>,
    cancellation: Option<background::Cancellation>,
    refresh_at: Instant,
    used_at: u64,
    failed: bool,
    /// A watcher event or explicit invalidation made the snapshot outdated.
    dirty: bool,
    /// A watcher event arrived while a job ran: that job may predate the change,
    /// so it is kept (not cancelled) and one trailing recompute follows it.
    redirty: bool,
    /// Eager watch-driven recompute waits for this; prompt lookups ignore it.
    hold_until: Option<Instant>,
}

/// `None` is a cold cache, never a request to synchronously discover a repository.
pub struct Cached {
    /// The cached snapshot, or `None` when cold.
    pub snapshot: Option<Arc<Snapshot>>,
    /// True if the snapshot is out of date or a refresh is pending.
    pub stale: bool,
}
/// A rendered prompt pair.
pub struct Rendered {
    /// Left prompt text.
    pub left: String,
    /// Right prompt text.
    pub right: String,
    /// True if the git data shown may be stale.
    pub stale: bool,
}

#[derive(Default)]
/// Per-directory snapshot cache with generations, cooldowns and bounded eviction.
pub struct Cache {
    entries: HashMap<PathBuf, Entry>,
    generation: u64,
    clock: u64,
    cooldowns: HashMap<PathBuf, Cooldown>,
}
impl Drop for Cache {
    fn drop(&mut self) {
        for entry in self.entries.values() {
            if let Some(cancellation) = &entry.cancellation {
                cancellation.cancel();
            }
        }
    }
}
impl Cache {
    /// Pure cache inspection; a missing entry never initiates discovery here.
    pub fn project(&self, directory: &Path) -> Option<background::Project> {
        self.entries
            .get(directory)?
            .snapshot
            .as_ref()?
            .project
            .clone()
    }
    /// Called with a monotonic time so tests can verify expiry without sleeps.
    /// Admission failure is retried later; it must not leave a phantom pending job.
    pub fn lookup(
        &mut self,
        directory: &Path,
        now: Instant,
        submit: impl FnMut(GitJob) -> bool,
    ) -> Cached {
        self.lookup_covered(directory, now, false, submit)
    }
    /// Like `lookup`, but `covered` says the worktree is under native watch, so age alone does not mark it stale.
    pub fn lookup_covered(
        &mut self,
        directory: &Path,
        now: Instant,
        covered: bool,
        submit: impl FnMut(GitJob) -> bool,
    ) -> Cached {
        self.lookup_with(directory, now, covered, false, submit)
    }
    /// `covered`: the snapshot's worktree is under native watch, so an age past
    /// `FRESH_FOR` alone neither shows the "(stale)" marker nor forces an
    /// immediate refresh (that made nearly every prompt after 2 idle seconds
    /// render grey and `(stale)`, and nothing ever repaints it).
    /// `honor_cooldown` is set only by the watch-driven eager path; a prompt
    /// lookup always refreshes at once so the prompt after `git commit` is fresh.
    fn lookup_with(
        &mut self,
        directory: &Path,
        now: Instant,
        covered: bool,
        honor_cooldown: bool,
        mut submit: impl FnMut(GitJob) -> bool,
    ) -> Cached {
        self.clock = self.clock.wrapping_add(1);
        if !self.entries.contains_key(directory) && self.entries.len() >= CAPACITY {
            let victim = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.pending.is_none())
                .min_by_key(|(_, entry)| entry.used_at)
                .map(|(path, _)| path.clone());
            if let Some(victim) = victim {
                self.entries.remove(&victim);
            } else {
                return Cached {
                    snapshot: None,
                    stale: true,
                };
            }
        }
        let entry = self.entries.entry(directory.to_owned()).or_insert(Entry {
            snapshot: None,
            pending: None,
            cancellation: None,
            refresh_at: now,
            used_at: self.clock,
            failed: false,
            dirty: false,
            redirty: false,
            hold_until: None,
        });
        entry.used_at = self.clock;
        let trusted = covered && !entry.failed && !entry.dirty && entry.snapshot.is_some();
        let held = honor_cooldown && entry.hold_until.is_some_and(|until| now < until);
        let due = !held
            && now
                >= if trusted {
                    entry.refresh_at + (COVERED_FRESH_FOR - FRESH_FOR)
                } else {
                    entry.refresh_at
                };
        let stale = !trusted && (entry.failed || entry.pending.is_some() || due || entry.dirty);
        if entry.pending.is_none() && due {
            self.generation = self.generation.wrapping_add(1);
            let generation = self.generation;
            let cancellation = background::Cancellation::default();
            if submit(GitJob {
                directory: directory.to_owned(),
                generation,
                cancellation: cancellation.clone(),
            }) {
                entry.pending = Some(generation);
                entry.cancellation = Some(cancellation);
                entry.hold_until = None;
            } else {
                entry.refresh_at = now + RETRY_AFTER;
                entry.failed = true;
            }
        }
        Cached {
            snapshot: entry.snapshot.clone(),
            stale,
        }
    }

    /// Reject completions from an evicted entry or an earlier refresh.
    pub fn complete(&mut self, result: GitResult, now: Instant) -> bool {
        let Some(entry) = self.entries.get_mut(&result.directory) else {
            return false;
        };
        if entry.pending != Some(result.generation) {
            return false;
        }
        entry.pending = None;
        entry.cancellation = None;
        let key = result
            .result
            .as_ref()
            .ok()
            .and_then(|snapshot| snapshot.worktree.clone())
            .unwrap_or_else(|| result.directory.clone());
        if self.cooldowns.len() >= CAPACITY && !self.cooldowns.contains_key(&key) {
            self.cooldowns.clear(); // bounded; a lost cooldown only allows one early recompute
        }
        let cooldown = self.cooldowns.entry(key).or_insert(Cooldown {
            finished: now,
            duration: result.elapsed,
            active: now,
            idle_runs: 0,
        });
        cooldown.finished = now;
        cooldown.duration = result.elapsed;
        if now.saturating_duration_since(cooldown.active) >= IDLE_AFTER {
            cooldown.idle_runs = cooldown.idle_runs.saturating_add(1);
        }
        let redirty = std::mem::take(&mut entry.redirty);
        match result.result {
            Ok(snapshot) => {
                entry.snapshot = Some(Arc::new(snapshot));
                entry.failed = false;
                entry.dirty = redirty;
                entry.hold_until = redirty.then(|| cooldown.until());
                entry.refresh_at = if redirty { now } else { now + FRESH_FOR };
            }
            Err(_) => {
                // Keep useful old state, visibly stale, and retry with a bounded cadence.
                entry.failed = true;
                entry.refresh_at = now + RETRY_AFTER;
            }
        }
        true
    }

    /// The watch group key: the snapshot's worktree, else the directory itself.
    fn key<'a>(&'a self, directory: &'a Path) -> &'a Path {
        self.entries
            .get(directory)
            .and_then(|entry| entry.snapshot.as_ref())
            .and_then(|snapshot| snapshot.worktree.as_deref())
            .unwrap_or(directory)
    }
    /// A prompt or keystroke from a shell in `key` ends its idle backoff. The
    /// directories whose recompute that backoff was holding are returned, so
    /// they run now instead of up to a minute later.
    fn touch(&mut self, key: &Path, now: Instant) -> Vec<PathBuf> {
        let Some(cooldown) = self.cooldowns.get_mut(key) else {
            return Vec::new();
        };
        cooldown.active = now;
        if std::mem::take(&mut cooldown.idle_runs) == 0 {
            return Vec::new();
        }
        let mut held = Vec::new();
        for (path, entry) in &mut self.entries {
            let in_key = entry
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.worktree.as_deref())
                .unwrap_or(path)
                == key;
            if in_key && entry.dirty && entry.pending.is_none() && entry.hold_until.is_some() {
                entry.hold_until = None;
                held.push(path.clone());
            }
        }
        held
    }

    /// Explicit invalidation from a watcher or a completed command. Pending work
    /// may predate the change, so invalidate its generation before scheduling anew.
    pub fn invalidate(&mut self, directory: &Path, now: Instant) {
        if let Some(entry) = self.entries.get_mut(directory) {
            entry.pending = None;
            if let Some(cancellation) = entry.cancellation.take() {
                cancellation.cancel();
            }
            entry.refresh_at = now;
            entry.dirty = true;
            entry.redirty = false;
            entry.hold_until = None;
        }
    }
    /// A watcher event: mark dirty, but never cancel a running job or recompute
    /// sooner than the worktree's cooldown (trailing edge: one run after a burst).
    fn invalidate_by_watch(&mut self, directory: &Path, now: Instant) {
        let Some(entry) = self.entries.get_mut(directory) else {
            return;
        };
        entry.dirty = true;
        if entry.pending.is_some() {
            entry.redirty = true;
            return;
        }
        let key = entry
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.worktree.as_deref())
            .unwrap_or(directory);
        let hold = self
            .cooldowns
            .get(key)
            .map(Cooldown::until)
            .filter(|until| *until > now);
        entry.refresh_at = now;
        // Later events in the burst must not push the trailing recompute back.
        entry.hold_until = entry.hold_until.or(hold);
    }
    /// True if a git job for `directory` is in flight.
    pub fn pending(&self, directory: &Path) -> bool {
        self.entries
            .get(directory)
            .is_some_and(|entry| entry.pending.is_some())
    }
    fn invalidate_watched(
        &mut self,
        event: crate::watch::Invalidation,
        now: Instant,
    ) -> Vec<PathBuf> {
        let paths: Vec<_> = self
            .entries
            .iter()
            .filter(|(path, entry)| match &event {
                crate::watch::Invalidation::All => true,
                crate::watch::Invalidation::Worktree(key)
                | crate::watch::Invalidation::Coverage(key) => {
                    path.starts_with(key)
                        || entry
                            .snapshot
                            .as_ref()
                            .and_then(|snapshot| snapshot.worktree.as_ref())
                            == Some(key)
                }
            })
            .map(|(path, _)| path.clone())
            .collect();
        if !matches!(event, crate::watch::Invalidation::Coverage(_)) {
            for path in &paths {
                self.invalidate_by_watch(path, now);
            }
        }
        paths
    }
}

/// Construct once inside flazsh, shared by every shell; never another server.
pub struct Service {
    cache: Cache,
    sender: GitSender,
    completed: tokio::sync::mpsc::Receiver<GitResult>,
    ready: Arc<tokio::sync::Notify>,
    interests: HashMap<u64, PathBuf>,
    watch_interests: HashSet<PathBuf>,
    /// Each connected shell's directory, from its latest prompt request.
    shells: HashMap<u64, PathBuf>,
    /// Watch group keys the workers registered; `Some` is when the last shell
    /// left. `LINGER` later the group is unregistered.
    groups: HashMap<PathBuf, Option<Instant>>,
}
impl Service {
    /// The project containing `directory`, from cache.
    pub fn project(&self, directory: &Path) -> Option<background::Project> {
        self.cache.project(directory)
    }
    /// Pure cache read: never schedules a job, unlike `lookup`.
    pub fn snapshot(&self, directory: &Path) -> Option<Arc<Snapshot>> {
        self.cache.entries.get(directory)?.snapshot.clone()
    }
    /// Starts the worker pool and an empty service.
    pub fn start() -> std::io::Result<Self> {
        let (sender, completed, ready) = background::workers_notified()?;
        Ok(Self {
            cache: Cache::default(),
            sender,
            completed,
            ready,
            interests: HashMap::new(),
            watch_interests: HashSet::new(),
            shells: HashMap::new(),
            groups: HashMap::new(),
        })
    }
    /// Records that shell `session` is interested in `directory`, releasing its previous one.
    pub fn retain(&mut self, session: u64, directory: &Path) {
        if let Some(previous) = self.interests.insert(session, directory.to_owned()) {
            if previous != directory {
                self.cancel_unused(&previous);
            }
        }
    }
    /// Drops `session`'s interest, cancelling work nobody else needs.
    pub fn release(&mut self, session: u64) {
        if let Some(directory) = self.interests.remove(&session) {
            self.cancel_unused(&directory);
        }
    }
    /// The shell is gone: no interest, and it no longer holds a watch group.
    pub fn disconnect(&mut self, session: u64) {
        self.release(session);
        if self.shells.remove(&session).is_some() {
            // Wake the update loop so the linger starts even if all else is quiet.
            self.ready.notify_one();
        }
    }
    /// A keystroke (EDIT) from a shell: its worktree is in use again.
    pub fn touch(&mut self, session: u64, now: Instant) {
        if let Some(directory) = self.shells.get(&session).cloned() {
            self.touch_directory(&directory, now);
        }
    }
    /// Ends the worktree's idle backoff; recomputes what the backoff held,
    /// bypassing the cooldown (`directory` itself always counts as wanted).
    fn touch_directory(&mut self, directory: &Path, now: Instant) {
        let key = self.cache.key(directory).to_owned();
        for held in self.cache.touch(&key, now) {
            if held == directory || self.interested(&held) {
                self.lookup_internal(&held, now);
            }
        }
    }
    /// Unregister the watch group of every worktree no shell has been in for
    /// `LINGER`. Runs on each reactor wake; `next_deferred` schedules the next.
    fn release_vacated(&mut self, now: Instant) {
        let occupied: HashSet<&Path> = self
            .shells
            .values()
            .map(|directory| self.cache.key(directory))
            .collect();
        let mut released = Vec::new();
        self.groups.retain(|key, vacated| {
            if occupied.contains(key.as_path()) {
                *vacated = None;
                return true;
            }
            let since = *vacated.get_or_insert(now);
            if now.saturating_duration_since(since) < LINGER {
                return true;
            }
            released.push(key.clone());
            false
        });
        for key in released {
            self.watch_interests
                .retain(|directory| self.cache.key(directory) != key);
            self.sender.watcher().unregister(key);
        }
    }
    fn interested(&self, directory: &Path) -> bool {
        self.watch_interests.contains(directory)
            || self.interests.values().any(|path| path == directory)
    }
    fn cancel_unused(&mut self, directory: &Path) {
        // A first job runs to its end: cancelled on every Enter, a slow one would never land.
        if !self.interested(directory)
            && self.cache.pending(directory)
            && self.snapshot(directory).is_some()
        {
            self.cache.invalidate(directory, Instant::now());
            self.sender.prune_cancelled();
        }
    }
    /// True if a git job for `directory` is in flight.
    pub fn pending(&self, directory: &Path) -> bool {
        self.cache.pending(directory)
    }
    /// Current worker queue depth and running jobs.
    pub fn work_stats(&self) -> background::WorkStats {
        self.sender.work_stats()
    }
    /// Signalled when a result or watch event is ready to poll.
    pub fn notification(&self) -> Arc<tokio::sync::Notify> {
        self.ready.clone()
    }
    /// Memory-only accessor. Sampling happens only while a bounded Git worker
    /// handles a job, globally coalesced to at most once every two seconds.
    pub fn system_snapshot(&self) -> Option<background::SystemSnapshot> {
        self.sender.system_snapshot()
    }
    /// Cached worktree entries, for the daemon's footprint stats.
    pub fn cache_len(&self) -> usize {
        self.cache.entries.len()
    }
    /// Watcher counters and gauges.
    pub fn watch_stats(&self) -> crate::watch::Stats {
        self.sender.watcher().stats()
    }
    /// Invalidates every watched worktree.
    pub fn invalidate_all(&self) {
        self.sender.watcher().invalidate_all();
    }
    /// Watches `targets` under `label` for non-git consumers; false if refused (limits).
    pub fn register_external(&self, label: String, targets: Vec<crate::watch::Target>) -> bool {
        self.sender.watcher().register_external(label, targets)
    }
    /// Takes pending external watch events.
    pub fn drain_external(&self) -> Vec<crate::watch::ExternalEvent> {
        self.sender.watcher().drain_external()
    }
    /// Applies finished jobs and watch events; returns the sorted, deduplicated directories whose state changed.
    pub fn poll_completed(&mut self, now: Instant) -> Vec<PathBuf> {
        let mut changed = Vec::new();
        let mut invalidated = HashSet::new();
        for event in self.sender.watcher().drain() {
            let coverage_only = matches!(event, crate::watch::Invalidation::Coverage(_));
            let affected = self.cache.invalidate_watched(event, now);
            if coverage_only {
                changed.extend(affected);
            } else {
                invalidated.extend(affected);
            }
        }
        for directory in invalidated {
            if self.interested(&directory) {
                self.lookup_eager(&directory, now);
                changed.push(directory);
            }
        }
        // Trailing edge of a cooled-down burst: run what the hold postponed.
        let due: Vec<_> = self
            .cache
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.dirty
                    && entry.pending.is_none()
                    && entry.hold_until.is_some_and(|until| until <= now)
            })
            .map(|(path, _)| path.clone())
            .filter(|path| self.interested(path))
            .collect();
        for directory in due {
            self.sender
                .watcher()
                .counters()
                .deferred
                .fetch_add(1, Ordering::Relaxed);
            self.lookup_eager(&directory, now);
        }
        // The channel itself is bounded at 128: this drain cannot monopolize the reactor.
        for _ in 0..128 {
            let Ok(result) = self.completed.try_recv() else {
                break;
            };
            let directory = result.directory.clone();
            if let Ok(snapshot) = &result.result {
                // The worker registered this group before sending the result.
                let key = snapshot.worktree.as_ref().unwrap_or(&directory);
                self.groups.entry(key.clone()).or_insert(None);
            }
            if self.cache.complete(result, now) {
                changed.push(directory);
            }
        }
        self.release_vacated(now);
        changed.sort();
        changed.dedup();
        changed
    }
    /// Cached state for `directory`, scheduling a refresh job if needed; never blocks.
    pub fn lookup(&mut self, directory: &Path, now: Instant) -> Cached {
        let cached = self.lookup_internal(directory, now);
        self.watch_interests
            .retain(|path| self.cache.entries.contains_key(path));
        if self.cache.entries.contains_key(directory) {
            self.watch_interests.insert(directory.to_owned());
        }
        cached
    }
    /// Earliest postponed recompute, so the reactor sleeps exactly that long
    /// instead of polling; `None` when nothing is deferred.
    pub fn next_deferred(&self, now: Instant) -> Option<Instant> {
        self.cache
            .entries
            .iter()
            .filter(|(path, entry)| entry.dirty && entry.pending.is_none() && self.interested(path))
            .filter_map(|(_, entry)| entry.hold_until)
            .chain(self.groups.values().flatten().map(|since| *since + LINGER))
            .filter(|until| *until > now)
            .min()
    }
    /// The shared git-lane counters.
    pub fn git_counters(&self) -> &Arc<background::GitCounters> {
        self.sender.watcher().counters()
    }
    fn lookup_internal(&mut self, directory: &Path, now: Instant) -> Cached {
        self.lookup_inner(directory, now, false)
    }
    fn lookup_eager(&mut self, directory: &Path, now: Instant) -> Cached {
        self.lookup_inner(directory, now, true)
    }
    fn lookup_inner(&mut self, directory: &Path, now: Instant, honor_cooldown: bool) -> Cached {
        let sender = &self.sender;
        let covered = self
            .cache
            .entries
            .get(directory)
            .and_then(|entry| entry.snapshot.as_ref())
            .is_some_and(|snapshot| {
                sender
                    .watcher()
                    .covered(snapshot.worktree.as_deref().unwrap_or(directory))
            });
        let mut cached = self
            .cache
            .lookup_with(directory, now, covered, honor_cooldown, |job| {
                sender.request(job).is_ok()
            });
        if cached.snapshot.is_some() {
            cached.stale |= !covered;
        }
        cached
    }
    /// Marks `directory` dirty so the next lookup refreshes it.
    pub fn invalidate(&mut self, directory: &Path, now: Instant) {
        self.cache.invalidate(directory, now);
    }
    /// Pure rendering plus nonblocking cache admission; no filesystem or Git calls.
    pub fn render(
        &mut self,
        request: &crate::types::Request,
        system: &background::SystemSnapshot,
        now: Instant,
    ) -> Rendered {
        let rendered = self.render_internal(request, system, now);
        self.watch_interests
            .retain(|path| self.cache.entries.contains_key(path));
        if self.cache.entries.contains_key(Path::new(&request.pwd)) {
            self.watch_interests.insert(PathBuf::from(&request.pwd));
        }
        rendered
    }
    /// Like `render`, also recording `session`'s interest in the request's directory.
    pub fn render_for(
        &mut self,
        session: u64,
        request: &crate::types::Request,
        system: &background::SystemSnapshot,
        now: Instant,
    ) -> Rendered {
        let directory = Path::new(&request.pwd);
        self.retain(session, directory);
        self.shells.insert(session, directory.to_owned());
        self.touch_directory(directory, now);
        self.render_internal(request, system, now)
    }
    fn render_internal(
        &mut self,
        request: &crate::types::Request,
        system: &background::SystemSnapshot,
        now: Instant,
    ) -> Rendered {
        let cached = self.lookup_internal(Path::new(&request.pwd), now);
        let snapshot = cached.snapshot.as_deref();
        let git = snapshot
            .and_then(|snapshot| snapshot.git.as_ref())
            .map(|git| {
                let mut git = git.clone();
                git.stale = cached.stale;
                git
            });
        let (left, right) = crate::render::render(
            request,
            &system.hostname,
            system.load_1m,
            system.load_level,
            git.as_ref(),
            snapshot.is_some_and(|snapshot| snapshot.has_envrc),
            snapshot
                .map(|snapshot| snapshot.directory)
                .unwrap_or_default(),
        );
        Rendered {
            left,
            right,
            stale: cached.stale,
        }
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    #[test]
    fn only_the_last_interested_session_cancels_shared_work_and_workers_become_idle() {
        let mut service = Service::start().unwrap();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("shared-cancellation-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        git2::Repository::init(&path).unwrap();
        service.retain(1, &path);
        service.lookup_internal(&path, Instant::now());
        let first = &service.cache.entries[&path];
        let generation = first.pending.unwrap();
        let first = first.cancellation.clone().unwrap();
        service.release(1);
        assert!(!first.cancelled(), "a first job runs to its end");
        // With a snapshot in hand, a refresh nobody wants is cancelled.
        assert!(service.cache.complete(
            background::GitResult {
                directory: path.clone(),
                generation,
                elapsed: Duration::from_millis(1),
                result: Ok(Snapshot {
                    worktree: Some(path.clone()),
                    project: None,
                    git: None,
                    directory: Default::default(),
                    has_envrc: false,
                }),
            },
            Instant::now(),
        ));
        service.retain(1, &path);
        service.cache.invalidate(&path, Instant::now());
        service.lookup_internal(&path, Instant::now());
        let token = service
            .cache
            .entries
            .get(&path)
            .unwrap()
            .cancellation
            .clone()
            .unwrap();
        service.retain(2, &path);
        service.release(1);
        assert!(!token.cancelled());
        service.release(2);
        assert!(token.cancelled());
        assert!(!service.pending(&path));
        // The spared first job may still be queued: it runs, then the workers are idle.
        let deadline = Instant::now() + Duration::from_secs(3);
        while service.work_stats().running != 0 || service.work_stats().queued != 0 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        service.poll_completed(Instant::now());
        assert!(!service.pending(&path));
        let _ = std::fs::remove_dir_all(path);
    }
}

#[cfg(test)]
mod idle_tests {
    use super::*;
    fn snapshot(worktree: &Path) -> Snapshot {
        Snapshot {
            worktree: Some(worktree.to_owned()),
            project: None,
            git: None,
            directory: Default::default(),
            has_envrc: false,
        }
    }
    /// Eager (watch-driven) lookup; returns the job it started, if any.
    fn eager(cache: &mut Cache, directory: &Path, now: Instant) -> Option<GitJob> {
        let mut job = None;
        cache.lookup_with(directory, now, true, true, |submitted| {
            job = Some(submitted);
            true
        });
        job
    }
    fn finish(cache: &mut Cache, job: GitJob, now: Instant) {
        assert!(cache.complete(
            GitResult {
                directory: job.directory.clone(),
                generation: job.generation,
                elapsed: Duration::from_millis(10),
                result: Ok(snapshot(&job.directory)),
            },
            now,
        ));
    }
    /// A watch event at `now`: no recompute before `hold`, one at `hold`.
    fn recompute_waits(
        cache: &mut Cache,
        directory: &Path,
        now: Instant,
        hold: Duration,
    ) -> Instant {
        cache.invalidate_by_watch(directory, now);
        let due = now + hold;
        assert!(
            eager(cache, directory, due - Duration::from_millis(1)).is_none(),
            "ran before {hold:?}"
        );
        let job = eager(cache, directory, due).expect("held past its cooldown");
        finish(cache, job, due);
        due
    }

    #[test]
    fn idle_backoff_doubles_per_recompute_up_to_a_minute_and_a_touch_resets_it() {
        let directory = Path::new("/fixture/idle-worktree");
        let mut cache = Cache::default();
        let start = Instant::now();
        let job = eager(&mut cache, directory, start).unwrap();
        finish(&mut cache, job, start);
        // Active (prompted under two minutes ago): the base 1 s cooldown.
        let now = recompute_waits(&mut cache, directory, start, Duration::from_secs(1));
        recompute_waits(&mut cache, directory, now, Duration::from_secs(1));
        // Idle: each recompute while writes continue doubles the wait, capped at 60 s.
        let mut now = start + IDLE_AFTER;
        let job = eager(&mut cache, directory, now).unwrap();
        finish(&mut cache, job, now);
        for hold in [2, 4, 8, 16, 32, 60, 60] {
            now = recompute_waits(&mut cache, directory, now, Duration::from_secs(hold));
        }
        // A keystroke or prompt starts the held recompute at once and ends the backoff.
        cache.invalidate_by_watch(directory, now);
        assert!(eager(&mut cache, directory, now).is_none());
        cache.touch(directory, now);
        let job = eager(&mut cache, directory, now).expect("touch releases the hold");
        finish(&mut cache, job, now);
        let now = recompute_waits(&mut cache, directory, now, Duration::from_secs(1));
        // Touching an active worktree releases nothing: the base cooldown still holds.
        cache.invalidate_by_watch(directory, now);
        cache.touch(directory, now);
        assert!(eager(&mut cache, directory, now).is_none());
    }

    fn repository(name: &str) -> PathBuf {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.tmp");
        let path = root.join(format!("{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        git2::Repository::init(&path).unwrap();
        path.canonicalize().unwrap()
    }
    fn settle(service: &mut Service, directory: &Path, now: Instant) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while service.pending(directory) {
            assert!(Instant::now() < deadline, "git job did not land");
            std::thread::sleep(Duration::from_millis(5));
            service.poll_completed(now);
        }
    }
    /// Watch events while idle until the backoff hold outgrows any base
    /// cooldown; then an event at `now` starts no job within `COOLDOWN_MAX`.
    fn back_off(service: &mut Service, directory: &Path, mut now: Instant) -> Instant {
        for _ in 0..6 {
            service.cache.invalidate_by_watch(directory, now);
            now += IDLE_COOLDOWN_MAX;
            service.lookup_eager(directory, now);
            assert!(service.pending(directory), "the cap bounds the wait");
            settle(service, directory, now);
        }
        service.cache.invalidate_by_watch(directory, now);
        service.lookup_eager(directory, now + COOLDOWN_MAX);
        assert!(!service.pending(directory), "held by the idle backoff");
        now
    }
    /// Active again: a watch event's recompute starts within the base cooldown.
    fn recomputes_promptly(service: &mut Service, directory: &Path, now: Instant) {
        service.cache.invalidate_by_watch(directory, now);
        service.lookup_eager(directory, now + COOLDOWN_MAX);
        assert!(service.pending(directory), "backoff did not reset");
        settle(service, directory, now + COOLDOWN_MAX);
    }

    #[test]
    fn prompt_or_keystroke_ends_idle_backoff_and_recomputes_at_once() {
        let path = repository("idle-reset");
        let mut service = Service::start().unwrap();
        let request = crate::types::Request {
            pwd: path.to_str().unwrap().into(),
            term_width: 80,
            ..Default::default()
        };
        let system = background::sample_system();
        // Frozen clock: completions are stamped with the time passed to poll.
        let start = Instant::now();
        service.render_for(1, &request, &system, start);
        settle(&mut service, &path, start);
        let idle = back_off(&mut service, &path, start + IDLE_AFTER);
        // EDIT: the held recompute starts now, and the backoff is gone.
        service.touch(1, idle);
        assert!(service.pending(&path));
        settle(&mut service, &path, idle);
        recomputes_promptly(&mut service, &path, idle);
        let idle = back_off(&mut service, &path, idle + IDLE_AFTER);
        // PROMPT: the same, through the prompt request itself.
        service.render_for(1, &request, &system, idle);
        assert!(service.pending(&path));
        settle(&mut service, &path, idle);
        recomputes_promptly(&mut service, &path, idle);
        let _ = std::fs::remove_dir_all(path);
    }
}
