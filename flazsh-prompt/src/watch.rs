//! Native, bounded directory watches. Registration and debounce
//! run off-reactor; idle watchers block without a polling timer.
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const GROUP_LIMIT: usize = 64;
const WATCH_LIMIT: usize = 512;
const EXTERNAL_GROUP_LIMIT: usize = 16;
const PER_GROUP_LIMIT: usize = 64;
const DEBOUNCE: Duration = Duration::from_millis(60);
/// FSEventStreamSetExclusionPaths accepts at most this many paths per stream.
pub(crate) const EXCLUSION_LIMIT: usize = 8;
/// Entries counted per ignored child when ranking which ones to exclude natively.
const WEIGHT_CAP: usize = 512;

#[derive(Debug)]
/// What to watch for one worktree or directory.
pub struct Plan {
    /// Worktree root (or directory when outside git) identifying the plan.
    pub key: PathBuf,
    paths: Vec<PathBuf>,
    recursive_root: bool,
    required: Vec<PathBuf>,
    /// Immediate children of a recursively watched root that git ignores or that
    /// are their own repository. FSEvents reports their churn (build output,
    /// venvs, agent worktrees) but it can never change this worktree's status.
    ignored: Vec<PathBuf>,
    /// A directory outside any repository. Its snapshot depends only on which
    /// entries exist (a new `.git`, project markers, `.envrc`, venvs). On macOS
    /// it gets a kqueue vnode watch: an FSEvents path is always recursive, so a
    /// shell sitting in `~` would subscribe the whole home tree.
    entries_only: bool,
}

/// Bounded by the root's child count; runs on a Git worker beside the status job.
/// A tracked file force-added under an ignored directory is not seen live; the
/// 30 s covered revalidation and every prompt lookup still pick it up.
fn ignored_children(
    repository: &git2::Repository,
    root: &Path,
    cancellation: &crate::background::Cancellation,
) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut ignored = Vec::new();
    for entry in read.flatten().take(1024) {
        if cancellation.cancelled() {
            break;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) || entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        // Relative to the workdir: libgit2 stats it to apply `dir/` patterns.
        if path.join(".git").exists()
            || repository
                .is_path_ignored(Path::new(&entry.file_name()))
                .unwrap_or(false)
        {
            ignored.push(path);
        }
    }
    // Only the first EXCLUSION_LIMIT get native exclusion: largest first. The
    // ranking walk runs only when there are more candidates than slots.
    if ignored.len() > EXCLUSION_LIMIT && !cancellation.cancelled() {
        ignored.sort_by_cached_key(|path| std::cmp::Reverse(weight(path)));
    }
    ignored
}

/// Entries under `directory`, counted up to WEIGHT_CAP: a bounded size proxy.
fn weight(directory: &Path) -> usize {
    let mut stack = vec![directory.to_owned()];
    let mut count = 0;
    while let Some(directory) = stack.pop() {
        for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
            count += 1;
            if count >= WEIGHT_CAP {
                return count;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                stack.push(entry.path());
            }
        }
    }
    count
}

fn excluded(path: &Path) -> bool {
    let mut git = false;
    for component in path.components() {
        let name = component.as_os_str();
        if name == "node_modules" || name == "target" {
            return true;
        }
        if git && (name == "objects" || name == "logs") {
            return true;
        }
        git = name == ".git";
    }
    false
}

/// Directories under `root` (itself first), skipping `skip` prefixes and excluded
/// names. None when there are more than `limit`.
#[cfg(not(target_os = "macos"))]
fn walk(root: &Path, skip: &[PathBuf], limit: usize) -> Option<Vec<PathBuf>> {
    let mut dirs = vec![root.to_owned()];
    let mut stack = vec![root.to_owned()];
    while let Some(directory) = stack.pop() {
        for entry in std::fs::read_dir(&directory)
            .into_iter()
            .flatten()
            .flatten()
        {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let path = entry.path();
            if skip.iter().any(|prefix| path.starts_with(prefix))
                || excluded(path.strip_prefix(root).unwrap_or(&path))
            {
                continue;
            }
            if dirs.len() >= limit {
                return None;
            }
            dirs.push(path.clone());
            stack.push(path);
        }
    }
    Some(dirs)
}

/// inotify has no recursive stream. Each recursive root becomes one
/// non-recursive watch per directory it holds, within `WATCH_LIMIT` in total.
/// A root that does not fit keeps only its own watch and is not covered.
/// Returns the entries and the roots whose full expansion was granted.
#[cfg(not(target_os = "macos"))]
type Expanded = Vec<(PathBuf, Vec<PathBuf>)>;

#[cfg(not(target_os = "macos"))]
fn expand_native(
    desired: Vec<(PathBuf, bool)>,
    exclusions: &HashMap<PathBuf, Vec<PathBuf>>,
) -> (Vec<(PathBuf, bool)>, Expanded) {
    let mut entries = Vec::new();
    let mut expanded = Vec::new();
    for (path, recursive) in desired {
        if !recursive {
            entries.push((path, false));
            continue;
        }
        let skip = exclusions.get(&path).map(Vec::as_slice).unwrap_or(&[]);
        let budget = WATCH_LIMIT.saturating_sub(entries.len());
        match walk(&path, skip, budget) {
            Some(dirs) => {
                entries.extend(dirs.iter().map(|dir| (dir.clone(), false)));
                expanded.push((path, dirs));
            }
            None => entries.push((path, false)),
        }
    }
    (entries, expanded)
}

impl Plan {
    /// Called only by bounded Git workers, never on a prompt lookup.
    pub fn discover(directory: &Path, worktree: Option<&Path>) -> Self {
        Self::discover_inner(
            directory,
            worktree,
            &crate::background::Cancellation::default(),
        )
    }
    /// Like `discover`, but returns `None` if `cancellation` fires during discovery.
    pub fn discover_cancellable(
        directory: &Path,
        worktree: Option<&Path>,
        cancellation: &crate::background::Cancellation,
    ) -> Option<Self> {
        if cancellation.cancelled() {
            return None;
        }
        let plan = Self::discover_inner(directory, worktree, cancellation);
        (!cancellation.cancelled()).then_some(plan)
    }
    fn discover_inner(
        directory: &Path,
        worktree: Option<&Path>,
        cancellation: &crate::background::Cancellation,
    ) -> Self {
        let key = worktree
            .map(|path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned()))
            .unwrap_or_else(|| directory.to_owned());
        let home_root = std::env::var_os("HOME").is_some_and(|home| Path::new(&home) == key);
        let recursive_root = worktree.is_some() && !home_root;
        let mut paths = vec![key.clone()];
        let mut required = vec![key.clone()];
        let mut ignored = Vec::new();
        if let Some(repository) = worktree.and_then(|_| git2::Repository::discover(directory).ok())
        {
            if recursive_root {
                ignored = ignored_children(&repository, &key, cancellation);
            }
            required.push(repository.path().to_owned());
            required.push(repository.commondir().to_owned());
            paths.push(repository.path().to_owned());
            paths.push(repository.commondir().to_owned());
            for base in [repository.path(), repository.commondir()]
                .into_iter()
                .filter(|_| !recursive_root)
            {
                paths.push(base.join("refs"));
                paths.push(base.join("refs/heads"));
                paths.push(base.join("refs/remotes"));
            }
            if let Ok(head) = repository.head() {
                if let Ok(name) = head.name() {
                    if let Some(parent) = repository.commondir().join(name).parent() {
                        paths.push(parent.to_owned());
                    }
                }
            }
            if !recursive_root {
                if let (Some(root), Ok(index)) = (repository.workdir(), repository.index()) {
                    let mut parents = BTreeSet::new();
                    for entry in index.iter().take(4096) {
                        if cancellation.cancelled() {
                            break;
                        }
                        use std::os::unix::ffi::OsStrExt;
                        let path = root.join(std::ffi::OsStr::from_bytes(&entry.path));
                        if let Some(parent) = path.parent() {
                            if !excluded(parent) {
                                parents.insert(parent.to_owned());
                            }
                        }
                        if parents.len() >= PER_GROUP_LIMIT {
                            break;
                        }
                    }
                    paths.extend(parents);
                }
            }
        }
        for path in &mut paths {
            if cancellation.cancelled() {
                break;
            }
            if let Ok(canonical) = std::fs::canonicalize(&path) {
                *path = canonical;
            }
        }
        for path in &mut required {
            if cancellation.cancelled() {
                break;
            }
            if let Ok(canonical) = std::fs::canonicalize(&path) {
                *path = canonical;
            }
        }
        let mut seen = HashSet::new();
        paths.retain(|path| !excluded(path) && seen.insert(path.clone()));
        if recursive_root {
            // A recursive root is one stream (FSEvents) or one expanded set of
            // directory watches (inotify, see `expand_native`). Metadata inside
            // the worktree is already covered by its root.
            paths.retain(|path| required.contains(path));
            let candidates = paths.clone();
            paths.retain(|path| {
                !candidates
                    .iter()
                    .any(|other| path != other && path.starts_with(other))
            });
            required = paths.clone();
        }
        paths.truncate(PER_GROUP_LIMIT);
        Self {
            key,
            paths,
            required,
            recursive_root,
            ignored,
            entries_only: worktree.is_none(),
        }
    }
}

/// Bounded, pinned consumers of the shared native watch bus. File targets watch
/// their parent, so atomic replacement and WAL creation remain observable.
#[derive(Debug, Clone)]
pub enum Target {
    /// A single file; its parent directory is watched.
    File(PathBuf),
    /// A directory, watched for entry changes.
    Directory(PathBuf),
}
#[derive(Debug, Clone, PartialEq, Eq)]
/// An event for an externally registered watch.
pub enum ExternalEvent {
    /// A watched target changed; the label identifies the registration.
    Changed(String),
    /// Whether the registration's targets are now fully under native watch.
    Coverage {
        /// Label the group was registered under.
        label: String,
        /// True if every target is natively watched.
        covered: bool,
    },
    /// Events were lost; treat every external registration as changed.
    All,
}
struct ExternalGroup {
    targets: Vec<Target>,
    roots: Vec<PathBuf>,
    covered: Option<bool>,
}
impl ExternalGroup {
    fn discover(targets: Vec<Target>) -> Self {
        let mut roots = Vec::new();
        let targets = targets
            .into_iter()
            .map(|target| match target {
                Target::File(path) => {
                    let parent = path
                        .parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                        .unwrap_or(Path::new("."));
                    let parent =
                        std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_owned());
                    let path = path
                        .file_name()
                        .map(|name| parent.join(name))
                        .unwrap_or(path);
                    roots.push(parent);
                    Target::File(path)
                }
                Target::Directory(path) => {
                    let path = std::fs::canonicalize(&path).unwrap_or(path);
                    roots.push(path.clone());
                    Target::Directory(path)
                }
            })
            .collect();
        roots.sort();
        roots.dedup();
        Self {
            targets,
            roots,
            covered: None,
        }
    }
    fn matches(&self, path: &Path) -> bool {
        (!cfg!(target_os = "macos") && self.roots.iter().any(|root| path == root))
            || self.targets.iter().any(|target| match target {
                Target::File(file) => path == file,
                Target::Directory(directory) => {
                    path == directory || path.parent() == Some(directory)
                }
            })
    }
}

#[derive(Debug, Clone)]
/// A watch-driven reason to recompute cached state.
pub enum Invalidation {
    /// A file changed inside the worktree with this root.
    Worktree(PathBuf),
    /// Native-watch coverage of this worktree changed.
    Coverage(PathBuf),
    /// Events were lost or the backend failed; invalidate everything.
    All,
}

#[derive(Debug, Default, Clone, Copy)]
/// Watcher counters and gauges.
pub struct Stats {
    /// Worktree groups currently registered (gauge).
    pub worktrees: usize,
    /// Registration plans processed by the worker (count).
    pub registration_plans: u64,
    /// Plans received from callers (count).
    pub received_plans: u64,
    /// Native registration batches committed (count).
    pub registration_batches: u64,
    /// External registrations currently held (gauge).
    pub external_groups: usize,
    /// Individual file watches (gauge).
    pub files: usize,
    /// Directory watches (gauge).
    pub directories: usize,
    /// Event-queue overflows, each forcing a full invalidation (count).
    pub overflows: u64,
}

enum Message {
    Plan(Plan),
    /// No shell has been in this worktree for the linger: drop its group.
    Unregister(PathBuf),
    External(String, Vec<Target>),
    RemoveExternal(String),
    Event(notify::Result<Event>),
    #[cfg(target_os = "macos")]
    ExternalNative(Vec<PathBuf>),
    /// FSEvents coalesced or lost events under this path (one root, never all).
    #[cfg(target_os = "macos")]
    Rescan(PathBuf),
    #[cfg(test)]
    Pause(mpsc::SyncSender<()>, mpsc::Receiver<()>),
    Stop,
}

// The existing watch worker owns both native sources. EVFILT_USER wakes its
// blocking kevent wait for channel admission; no polling or extra worker exists.
#[cfg(target_os = "macos")]
struct Signal(std::os::fd::OwnedFd);
#[cfg(target_os = "macos")]
impl Signal {
    fn new() -> std::io::Result<Self> {
        use std::os::fd::FromRawFd;
        // SAFETY: `kqueue` takes no arguments; the result is checked for failure before use.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` is a freshly created, valid kqueue descriptor that nothing else owns, so `OwnedFd` takes sole ownership.
        let signal = Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
        signal.change(1, libc::EVFILT_USER, libc::EV_ADD | libc::EV_CLEAR, 0)?;
        Ok(signal)
    }
    fn change(&self, ident: usize, filter: i16, flags: u16, fflags: u32) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        let event = libc::kevent {
            ident,
            filter,
            flags,
            fflags,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: `self.0` is a valid open kqueue fd; `event` is a live kevent and the count is 1; null eventlist, 0 events and null timeout make this a change-only call.
        let result = unsafe {
            libc::kevent(
                self.0.as_raw_fd(),
                &event,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if result < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    fn wake(&self) {
        let _ = self.change(1, libc::EVFILT_USER, 0, libc::NOTE_TRIGGER);
    }
    fn wait(&self, timeout: Option<Duration>) -> std::io::Result<Vec<usize>> {
        use std::os::fd::AsRawFd;
        let timeout = timeout.map(|duration| libc::timespec {
            tv_sec: duration.as_secs() as _,
            tv_nsec: duration.subsec_nanos() as _,
        });
        // SAFETY: `kevent` is a plain C struct of integers and pointers; all-zero bytes is a valid value.
        let mut events: [libc::kevent; 64] = unsafe { std::mem::zeroed() };
        // SAFETY: `self.0` is a valid kqueue fd and `events` is a live array whose length is passed as `nevents`, so the kernel writes within bounds.
        let count = unsafe {
            libc::kevent(
                self.0.as_raw_fd(),
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as _,
                timeout.as_ref().map_or(std::ptr::null(), |timeout| timeout),
            )
        };
        if count < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(events[..count as usize]
            .iter()
            .filter(|event| event.filter == libc::EVFILT_VNODE)
            .map(|event| event.ident)
            .collect())
    }
}
#[cfg(not(target_os = "macos"))]
#[derive(Default)]
struct Signal;
#[cfg(not(target_os = "macos"))]
impl Signal {
    fn new() -> std::io::Result<Self> {
        Ok(Self)
    }
    fn wake(&self) {}
}
#[derive(Clone)]
struct Sender {
    channel: SyncSender<Message>,
    signal: Arc<Signal>,
}
impl Sender {
    fn try_send(&self, message: Message) -> Result<(), mpsc::TrySendError<Message>> {
        let result = self.channel.try_send(message);
        self.signal.wake();
        result
    }
    #[cfg(test)]
    fn send(&self, message: Message) -> Result<(), mpsc::SendError<Message>> {
        let result = self.channel.send(message);
        self.signal.wake();
        result
    }
}

/// Exact external files and their parents: vnode-watched, never evicted.
#[cfg(target_os = "macos")]
fn pinned_paths(groups: &HashMap<String, ExternalGroup>) -> HashSet<PathBuf> {
    groups
        .values()
        .flat_map(|group| &group.targets)
        .flat_map(|target| match target {
            Target::File(path) => std::iter::once(path.clone())
                .chain(path.parent().map(Path::to_owned))
                .collect::<Vec<_>>(),
            Target::Directory(_) => Vec::new(),
        })
        .collect()
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct FileWatches(HashMap<PathBuf, std::fs::File>);
#[cfg(target_os = "macos")]
impl FileWatches {
    /// Pinned external files (and their parents) come first; entries-only
    /// directories fill the rest of the budget.
    fn sync(
        &mut self,
        signal: &Signal,
        groups: &HashMap<String, ExternalGroup>,
        directories: &[PathBuf],
        budget: usize,
    ) -> HashSet<PathBuf> {
        use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
        let mut wanted: Vec<_> = pinned_paths(groups).into_iter().collect();
        wanted.sort();
        let pinned: HashSet<_> = wanted.iter().cloned().collect();
        wanted.extend(
            directories
                .iter()
                .filter(|path| !pinned.contains(*path))
                .cloned(),
        );
        wanted.truncate(budget);
        let wanted_set: HashSet<_> = wanted.iter().cloned().collect();
        let mut changed = HashSet::new();
        self.0.retain(|path, file| {
            let retained = wanted_set.contains(path)
                && file
                    .metadata()
                    .ok()
                    .zip(std::fs::metadata(path).ok())
                    .is_some_and(|(old, new)| old.dev() == new.dev() && old.ino() == new.ino());
            if !retained {
                changed.insert(path.clone());
            }
            retained
        });
        for path in wanted {
            if self.0.contains_key(&path) {
                continue;
            }
            if let Ok(file) = std::fs::File::open(&path) {
                if signal
                    .change(
                        file.as_raw_fd() as _,
                        libc::EVFILT_VNODE,
                        libc::EV_ADD | libc::EV_CLEAR,
                        libc::NOTE_WRITE
                            | libc::NOTE_EXTEND
                            | libc::NOTE_DELETE
                            | libc::NOTE_RENAME
                            | libc::NOTE_REVOKE,
                    )
                    .is_ok()
                {
                    changed.insert(path.clone());
                    self.0.insert(path, file);
                }
            }
        }
        changed
    }
    fn paths(&self, descriptors: &[usize]) -> Vec<PathBuf> {
        use std::os::fd::AsRawFd;
        self.0
            .iter()
            .filter(|(_, file)| descriptors.contains(&(file.as_raw_fd() as usize)))
            .map(|(path, _)| path.clone())
            .collect()
    }
    fn covered(&self, group: &ExternalGroup) -> bool {
        group.targets.iter().all(|target| match target {
            Target::File(path) => {
                path.parent()
                    .is_some_and(|parent| self.0.contains_key(parent))
                    && (!path.exists() || self.0.contains_key(path))
            }
            Target::Directory(_) => true,
        })
    }
}

struct Lifecycle {
    sender: Sender,
    closed: Arc<AtomicBool>,
}
impl Drop for Lifecycle {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.sender.try_send(Message::Stop);
    }
}

#[derive(Clone)]
/// Cloneable handle to the shared native watcher worker.
pub struct Handle {
    sender: Sender,
    overflow: Arc<AtomicBool>,
    events: Arc<Mutex<mpsc::Receiver<Invalidation>>>,
    stats: Arc<Mutex<Stats>>,
    coverage: Arc<Mutex<HashSet<PathBuf>>>,
    _lifecycle: Arc<Lifecycle>,
    output_overflow: Arc<AtomicBool>,
    external_events: Arc<Mutex<mpsc::Receiver<ExternalEvent>>>,
    external_overflow: Arc<AtomicBool>,
    counters: Arc<crate::background::GitCounters>,
}

impl Handle {
    /// The shared git-lane counters.
    pub fn counters(&self) -> &Arc<crate::background::GitCounters> {
        &self.counters
    }
    /// Queues `plan` for registration; on a full queue invalidates everything and returns false.
    pub fn register(&self, plan: Plan) -> bool {
        if self.sender.try_send(Message::Plan(plan)).is_err() {
            self.invalidate_all();
            return false;
        }
        true
    }
    /// Admission is memory-only. Discovery and native registration run on the
    /// existing worker. Empty/oversized groups fail explicitly via Coverage.
    pub fn register_external(&self, label: String, targets: Vec<Target>) -> bool {
        if label.is_empty()
            || label.len() > 128
            || targets.is_empty()
            || targets.len() > PER_GROUP_LIMIT
            || targets.iter().any(|target| match target {
                Target::File(path) | Target::Directory(path) => path.as_os_str().len() > 4096,
            })
        {
            return false;
        }
        if self
            .sender
            .try_send(Message::External(label, targets))
            .is_err()
        {
            self.invalidate_all();
            return false;
        }
        true
    }
    /// Queues removal of the watch group `key`; false if the queue is full.
    pub fn unregister(&self, key: PathBuf) -> bool {
        self.sender.try_send(Message::Unregister(key)).is_ok()
    }
    /// Queues removal of the external group `label`; false if the queue is full.
    pub fn remove_external(&self, label: String) -> bool {
        self.sender.try_send(Message::RemoveExternal(label)).is_ok()
    }
    /// Takes up to 128 pending external events; a single `All` if any were dropped.
    pub fn drain_external(&self) -> Vec<ExternalEvent> {
        let events = self
            .external_events
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.external_overflow.swap(false, Ordering::AcqRel) {
            events.try_iter().take(128).for_each(drop);
            return vec![ExternalEvent::All];
        }
        events.try_iter().take(128).collect()
    }
    /// Takes up to 128 pending invalidations; a single `All` if any were dropped.
    pub fn drain(&self) -> Vec<Invalidation> {
        if self.output_overflow.swap(false, Ordering::AcqRel) {
            self.events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .try_iter()
                .take(128)
                .for_each(drop);
            return vec![Invalidation::All];
        }
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_iter()
            .take(128)
            .collect()
    }
    /// A copy of the current counters.
    pub fn stats(&self) -> Stats {
        *self.stats.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// True if the worktree `key` is fully under native watch.
    pub fn covered(&self, key: &Path) -> bool {
        self.coverage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    }
    /// Native overflow, event loss, and backend errors all use this path.
    pub fn invalidate_all(&self) {
        self.overflow.store(true, Ordering::Release);
        let _ = self
            .sender
            .try_send(Message::Event(Ok(Event::new(notify::EventKind::Any))));
    }
}

struct Group {
    paths: Vec<PathBuf>,
    used: u64,
    recursive_root: bool,
    required: Vec<PathBuf>,
    ignored: Vec<PathBuf>,
    entries_only: bool,
}

fn emit_external(sender: &SyncSender<ExternalEvent>, overflow: &AtomicBool, event: ExternalEvent) {
    if sender.try_send(event).is_err() {
        overflow.store(true, Ordering::Release);
    }
}

/// Starts the watcher worker; `ready` is notified when events are available.
pub fn start(ready: Arc<tokio::sync::Notify>) -> std::io::Result<Handle> {
    let (channel, receiver) = mpsc::sync_channel(256);
    let signal = Arc::new(Signal::new()?);
    let sender = Sender {
        channel,
        signal: signal.clone(),
    };
    let (events, invalidated) = mpsc::sync_channel(128);
    let (external_events, external_receiver) = mpsc::sync_channel(128);
    let external_overflow = Arc::new(AtomicBool::new(false));
    let external_targets = Arc::new(Mutex::new(HashMap::<String, Vec<Target>>::new()));
    let overflow = Arc::new(AtomicBool::new(false));
    let stats = Arc::new(Mutex::new(Stats::default()));
    let coverage = Arc::new(Mutex::new(HashSet::new()));
    let output_overflow = Arc::new(AtomicBool::new(false));
    let closed = Arc::new(AtomicBool::new(false));
    let lifecycle = Arc::new(Lifecycle {
        sender: sender.clone(),
        closed: closed.clone(),
    });
    let handle = Handle {
        sender: sender.clone(),
        overflow: overflow.clone(),
        events: Arc::new(Mutex::new(invalidated)),
        stats: stats.clone(),
        coverage: coverage.clone(),
        _lifecycle: lifecycle,
        output_overflow: output_overflow.clone(),
        external_events: Arc::new(Mutex::new(external_receiver)),
        external_overflow: external_overflow.clone(),
        counters: Arc::default(),
    };
    let counters = handle.counters.clone();
    let callback_overflow = overflow.clone();
    let callback_signal = signal.clone();
    let callback_targets = external_targets.clone();
    #[cfg(target_os = "macos")]
    let rescan_sender = sender.clone();
    // Shared admission for the library watcher and the macOS root streams.
    let admit = Arc::new(move |mut event: notify::Result<Event>| {
        if let Ok(event) = &mut event {
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            if !event.need_rescan() && !event.paths.is_empty() {
                event.paths.retain(|path| {
                    !excluded(path)
                        || callback_targets
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .values()
                            .flatten()
                            .any(|target| match target {
                                Target::File(file) => {
                                    path == file || file.parent() == Some(path.as_path())
                                }
                                Target::Directory(directory) => {
                                    path == directory || path.parent() == Some(directory)
                                }
                            })
                });
                if event.paths.is_empty() {
                    return;
                }
            }
        }
        if sender.try_send(Message::Event(event)).is_err() {
            callback_overflow.store(true, Ordering::Release);
            callback_signal.wake();
        }
    });
    let library_admit = admit.clone();
    let library_counters = counters.clone();
    let mut watcher: RecommendedWatcher = notify::recommended_watcher(move |event| {
        library_counters
            .watch_events
            .fetch_add(1, Ordering::Relaxed);
        library_admit(event)
    })
    .map_err(std::io::Error::other)?;
    #[cfg(target_os = "macos")]
    let (queue, sink) = {
        let counters = counters.clone();
        let sender = rescan_sender;
        let overflow = overflow.clone();
        let sink: crate::fsevents::Sink = Arc::new(move |batch: crate::fsevents::Batch| {
            counters
                .watch_events
                .fetch_add(batch.events as u64, Ordering::Relaxed);
            for path in batch.rescans {
                if sender.try_send(Message::Rescan(path)).is_err() {
                    overflow.store(true, Ordering::Release);
                    sender.signal.wake();
                }
            }
            if !batch.paths.is_empty() {
                let mut event = Event::new(notify::EventKind::Any);
                event.paths = batch.paths;
                admit(Ok(event));
            }
        });
        (crate::fsevents::Queue::new()?, sink)
    };
    std::thread::Builder::new()
        .name("flazsh-native-watch".into())
        .spawn(move || {
            #[cfg(target_os = "macos")]
            let mut file_watches = FileWatches::default();
            // Dropped before `queue` (a capture), so no stream outlives it.
            #[cfg(target_os = "macos")]
            let mut streams = HashMap::<PathBuf, crate::fsevents::Stream>::new();
            let mut groups: HashMap<PathBuf, Group> = HashMap::new();
            let mut external = HashMap::<String, ExternalGroup>::new();
            let mut external_dirty = HashSet::new();
            let mut watched: HashMap<PathBuf, bool> = HashMap::new();
            let mut dirty = HashSet::new();
            let mut all = false;
            let mut deadline: Option<Instant> = None;
            let mut clock = 0u64;
            let mut next_message = None;
            let mut reconcile = false;
            let mut batch_count = 0usize;
            loop {
                if closed.load(Ordering::Acquire) {
                    break;
                }
                #[cfg(target_os = "macos")]
                let message = if let Some(message) = next_message.take() {
                    Some(message)
                } else {
                    match receiver.try_recv() {
                        Ok(message) => Some(message),
                        Err(mpsc::TryRecvError::Disconnected) => break,
                        Err(mpsc::TryRecvError::Empty) => {
                            match signal.wait(
                                deadline
                                    .map(|until| until.saturating_duration_since(Instant::now())),
                            ) {
                                Ok(descriptors) => {
                                    let paths = file_watches.paths(&descriptors);
                                    if paths.is_empty() {
                                        receiver.try_recv().ok()
                                    } else {
                                        Some(Message::ExternalNative(paths))
                                    }
                                }
                                Err(_) => Some(Message::Event(Err(notify::Error::generic(
                                    "native wait failed",
                                )))),
                            }
                        }
                    }
                };
                #[cfg(not(target_os = "macos"))]
                let message = if let Some(message) = next_message.take() {
                    Some(message)
                } else {
                    match deadline {
                        Some(until) => match receiver
                            .recv_timeout(until.saturating_duration_since(Instant::now()))
                        {
                            Ok(message) => Some(message),
                            Err(mpsc::RecvTimeoutError::Timeout) => None,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        },
                        None => match receiver.recv() {
                            Ok(message) => Some(message),
                            Err(_) => break,
                        },
                    }
                };
                if overflow.swap(false, Ordering::AcqRel) {
                    all = true;
                    stats.lock().unwrap_or_else(|e| e.into_inner()).overflows += 1;
                    deadline.get_or_insert(Instant::now() + DEBOUNCE);
                }
                match message {
                    Some(Message::Plan(plan)) => {
                        stats
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .received_plans += 1;
                        clock += 1;
                        if !groups.contains_key(&plan.key) && groups.len() >= GROUP_LIMIT {
                            if let Some(victim) = groups
                                .iter()
                                .min_by_key(|(_, g)| g.used)
                                .map(|(key, _)| key.clone())
                            {
                                groups.remove(&victim);
                            }
                        }
                        groups.insert(
                            plan.key,
                            Group {
                                paths: plan.paths,
                                used: clock,
                                recursive_root: plan.recursive_root,
                                required: plan.required,
                                ignored: plan.ignored,
                                entries_only: plan.entries_only,
                            },
                        );
                        reconcile = true;
                    }
                    Some(Message::Unregister(key)) => {
                        groups.remove(&key);
                        dirty.remove(&key);
                        reconcile = true;
                    }
                    Some(Message::External(label, targets)) => {
                        if !external.contains_key(&label) && external.len() >= EXTERNAL_GROUP_LIMIT
                        {
                            emit_external(
                                &external_events,
                                &external_overflow,
                                ExternalEvent::Coverage {
                                    label,
                                    covered: false,
                                },
                            );
                            ready.notify_one();
                        } else {
                            let group = ExternalGroup::discover(targets);
                            external_targets
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(label.clone(), group.targets.clone());
                            external_dirty.insert(label.clone());
                            external.insert(label, group);
                            deadline.get_or_insert(Instant::now() + DEBOUNCE);
                            reconcile = true;
                        }
                    }
                    Some(Message::RemoveExternal(label)) => {
                        external.remove(&label);
                        external_targets
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&label);
                        external_dirty.remove(&label);
                        reconcile = true;
                    }
                    #[cfg(target_os = "macos")]
                    Some(Message::ExternalNative(paths)) => {
                        for path in paths {
                            for (label, group) in &external {
                                if group.matches(&path) {
                                    external_dirty.insert(label.clone());
                                }
                            }
                            for (key, group) in &groups {
                                if group.entries_only && group.paths.contains(&path) {
                                    dirty.insert(key.clone());
                                }
                            }
                        }
                        reconcile = true;
                        if !external_dirty.is_empty() || !dirty.is_empty() {
                            deadline.get_or_insert(Instant::now() + DEBOUNCE);
                        }
                    }
                    Some(Message::Event(Ok(event)))
                        if !event.need_rescan() && !event.paths.is_empty() =>
                    {
                        // inotify: a new directory needs its own watch; a removed
                        // one's watch is gone, so it must be re-added if recreated.
                        #[cfg(not(target_os = "macos"))]
                        {
                            use notify::event::{CreateKind, RemoveKind};
                            use notify::EventKind;
                            match event.kind {
                                EventKind::Create(CreateKind::Folder) => reconcile = true,
                                EventKind::Remove(RemoveKind::Folder) => {
                                    reconcile = true;
                                    for path in &event.paths {
                                        watched.remove(path);
                                    }
                                }
                                _ => {}
                            }
                        }
                        for path in &event.paths {
                            if external.values().any(|group| {
                                group
                                    .roots
                                    .iter()
                                    .any(|root| path == root || path.parent() == Some(root))
                            }) {
                                reconcile = true;
                            }
                            for (label, group) in &external {
                                if group.matches(path) {
                                    external_dirty.insert(label.clone());
                                }
                            }
                            if excluded(path) {
                                continue;
                            }
                            for (key, group) in &groups {
                                if group.paths.iter().any(|base| {
                                    (group.recursive_root && path.starts_with(base))
                                        || path == base
                                        || path.parent() == Some(base.as_path())
                                }) {
                                    // Dropped before debounce: no queue slot, no status job.
                                    if group.ignored.iter().any(|prefix| path.starts_with(prefix)) {
                                        counters.ignored_events.fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        dirty.insert(key.clone());
                                    }
                                }
                            }
                        }
                        if !dirty.is_empty() || !external_dirty.is_empty() {
                            deadline.get_or_insert(Instant::now() + DEBOUNCE);
                        }
                    }
                    #[cfg(target_os = "macos")]
                    Some(Message::Rescan(path)) => {
                        let related =
                            |base: &PathBuf| base.starts_with(&path) || path.starts_with(base);
                        for (key, group) in &groups {
                            if group.paths.iter().any(related)
                                && !group.ignored.iter().any(|prefix| path.starts_with(prefix))
                            {
                                dirty.insert(key.clone());
                            }
                        }
                        for (label, group) in &external {
                            if group.roots.iter().any(related) {
                                external_dirty.insert(label.clone());
                            }
                        }
                        deadline.get_or_insert(Instant::now() + DEBOUNCE);
                    }
                    Some(Message::Event(_)) => {
                        all = true;
                        // A rescan (inotify queue overflow) may have lost directory
                        // events: re-expand every root.
                        #[cfg(not(target_os = "macos"))]
                        {
                            reconcile = true;
                        }
                        deadline.get_or_insert(Instant::now() + DEBOUNCE);
                    }
                    #[cfg(test)]
                    Some(Message::Pause(entered, release)) => {
                        let _ = entered.send(());
                        let _ = release.recv();
                    }
                    Some(Message::Stop) => break,
                    None => {}
                }
                // Coalesce only input already queued, with the same bound as
                // channel admission. Never add a batching timer or idle poll.
                if reconcile && batch_count < 255 {
                    if let Ok(message) = receiver.try_recv() {
                        next_message = Some(message);
                        batch_count += 1;
                        continue;
                    }
                }
                if reconcile {
                    let mut roots_changed = false;
                    let mut desired = HashMap::new();
                    for group in external.values() {
                        for root in &group.roots {
                            desired.insert(root.clone(), false);
                        }
                    }
                    // Entries-only directories use vnode watches on macOS (below).
                    #[cfg(target_os = "macos")]
                    let entry_directories: Vec<PathBuf> = {
                        let mut directories: Vec<_> = groups
                            .values()
                            .filter(|group| group.entries_only)
                            .flat_map(|group| group.paths.iter().cloned())
                            .collect();
                        directories.sort();
                        directories.dedup();
                        directories
                    };
                    for group in groups.values() {
                        if cfg!(target_os = "macos") && group.entries_only {
                            continue;
                        }
                        for path in &group.paths {
                            let recursive = group.recursive_root;
                            desired
                                .entry(path.clone())
                                .and_modify(|old| *old |= recursive)
                                .or_insert(recursive);
                        }
                    }
                    let recursive_roots: Vec<_> = desired
                        .iter()
                        .filter(|(_, recursive)| **recursive)
                        .map(|(path, _)| path.clone())
                        .collect();
                    // macOS streams exclude each root's largest ignored children
                    // natively (EXCLUSION_LIMIT); inotify skips all of them when it
                    // expands a root. A nested root inside one keeps its own watch.
                    let exclusion_limit = if cfg!(target_os = "macos") {
                        EXCLUSION_LIMIT
                    } else {
                        usize::MAX
                    };
                    let exclusions: HashMap<PathBuf, Vec<PathBuf>> = recursive_roots
                        .iter()
                        .map(|root| {
                            let mut paths: Vec<_> = groups
                                .get(root)
                                .into_iter()
                                .flat_map(|group| group.ignored.iter().take(exclusion_limit))
                                .cloned()
                                .collect();
                            paths.sort();
                            (root.clone(), paths)
                        })
                        .collect();
                    let excluded_from = |root: &PathBuf, path: &Path| {
                        exclusions.get(root).is_some_and(|paths| {
                            paths.iter().any(|prefix| path.starts_with(prefix))
                        })
                    };
                    desired.retain(|path, _| {
                        !recursive_roots.iter().any(|root| {
                            path != root && path.starts_with(root) && !excluded_from(root, path)
                        })
                    });
                    let mut desired: Vec<_> = desired.into_iter().collect();
                    desired.sort_by_key(|(path, _)| {
                        (
                            !external.values().any(|group| {
                                group
                                    .roots
                                    .iter()
                                    .any(|root| root == path || root.starts_with(path))
                            }),
                            path.clone(),
                        )
                    });
                    #[cfg(not(target_os = "macos"))]
                    let (mut desired, expanded) = expand_native(desired, &exclusions);
                    #[cfg(target_os = "macos")]
                    let expanded: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
                    #[cfg(target_os = "macos")]
                    let pinned = pinned_paths(&external);
                    #[cfg(target_os = "macos")]
                    let reserved_files = pinned
                        .iter()
                        .chain(&entry_directories)
                        .collect::<HashSet<_>>()
                        .len()
                        .min(WATCH_LIMIT - 1);
                    #[cfg(not(target_os = "macos"))]
                    let reserved_files = 0;
                    desired.truncate(WATCH_LIMIT - reserved_files);
                    #[allow(unused_mut, reason = "mutated only under some target cfgs")]
                    let mut desired: HashMap<_, _> = desired.into_iter().collect();
                    // One stream per recursive root: only roots that appear,
                    // disappear or change exclusions are started or dropped.
                    #[cfg(target_os = "macos")]
                    {
                        let native: Vec<_> = desired
                            .iter()
                            .filter(|(_, recursive)| **recursive)
                            .map(|(path, _)| path.clone())
                            .collect();
                        desired.retain(|_, recursive| !*recursive);
                        let before = streams.len();
                        streams.retain(|root, stream| {
                            exclusions.get(root).map(Vec::as_slice) == Some(stream.exclusions())
                                && native.contains(root)
                        });
                        let mut changed = streams.len() != before;
                        for root in native {
                            if streams.contains_key(&root) {
                                continue;
                            }
                            changed = true;
                            counters
                                .watch_stream_restarts
                                .fetch_add(1, Ordering::Relaxed);
                            let excluded = exclusions.get(&root).cloned().unwrap_or_default();
                            match crate::fsevents::Stream::start(
                                &queue,
                                &root,
                                excluded,
                                sink.clone(),
                            ) {
                                Some(stream) => {
                                    streams.insert(root, stream);
                                }
                                // No coverage; the next registration retries.
                                None => {
                                    stats.lock().unwrap_or_else(|e| e.into_inner()).overflows += 1
                                }
                            }
                        }
                        if changed {
                            roots_changed = true;
                            stats
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .registration_batches += 1;
                        }
                    }
                    let removals: Vec<_> = watched
                        .iter()
                        .filter(|(path, recursive)| desired.get(*path) != Some(*recursive))
                        .map(|(path, _)| path.clone())
                        .collect();
                    let additions: Vec<_> = desired
                        .into_iter()
                        .filter(|(path, recursive)| watched.get(path) != Some(recursive))
                        .collect();
                    if !removals.is_empty() || !additions.is_empty() {
                        roots_changed = true;
                        // FSEvents watch/unwatch each restart its entire native
                        // stream. One paths_mut commit applies the complete delta
                        // with one stop/start, including LRU replacements.
                        let mut paths = watcher.paths_mut();
                        for path in removals {
                            let _ = paths.remove(&path);
                            watched.remove(&path);
                        }
                        for (path, recursive) in additions {
                            let mode = if recursive {
                                RecursiveMode::Recursive
                            } else {
                                RecursiveMode::NonRecursive
                            };
                            if paths.add(&path, mode).is_ok() {
                                watched.insert(path, recursive);
                            }
                        }
                        if paths.commit().is_err() {
                            // A failed stream start grants no coverage. Remove
                            // staged roots before a later registration retries.
                            let mut cleanup = watcher.paths_mut();
                            for path in watched.keys() {
                                let _ = cleanup.remove(path);
                            }
                            let _ = cleanup.commit();
                            watched.clear();
                            all = true;
                            deadline.get_or_insert(Instant::now() + DEBOUNCE);
                            stats.lock().unwrap_or_else(|e| e.into_inner()).overflows += 1;
                        }
                        counters
                            .watch_stream_restarts
                            .fetch_add(1, Ordering::Relaxed);
                        stats
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .registration_batches += 1;
                    }
                    // Exact-file vnode coverage survives changes to the Git
                    // FSEvents stream. Directory groups still need the stream
                    // handoff signal; file groups refresh only for inode changes.
                    if roots_changed {
                        external_dirty.extend(
                            external
                                .iter()
                                .filter(|(_, group)| {
                                    !cfg!(target_os = "macos")
                                        || group
                                            .targets
                                            .iter()
                                            .any(|target| matches!(target, Target::Directory(_)))
                                })
                                .map(|(label, _)| label.clone()),
                        );
                    }
                    // inotify: an expanded root is covered only once every
                    // directory it expanded to is actually watched.
                    let native: Vec<PathBuf> = expanded
                        .iter()
                        .filter(|(_, dirs)| dirs.iter().all(|dir| watched.get(dir) == Some(&false)))
                        .map(|(root, _)| root.clone())
                        .collect();
                    // Every live root: (path, recursive, native exclusions).
                    #[allow(unused_mut, reason = "mutated only under some target cfgs")]
                    let mut active: Vec<(&PathBuf, bool, &[PathBuf])> = watched
                        .iter()
                        .map(|(path, recursive)| (path, *recursive, &[][..]))
                        .collect();
                    #[cfg(target_os = "macos")]
                    active.extend(
                        streams
                            .iter()
                            .map(|(root, stream)| (root, true, stream.exclusions())),
                    );
                    let covers = |path: &Path| {
                        active.iter().any(|(root, recursive, excluded)| {
                            *recursive
                                && path.starts_with(root)
                                && !excluded.iter().any(|prefix| path.starts_with(prefix))
                        }) || native
                            .iter()
                            .any(|root| path.starts_with(root) && !excluded_from(root, path))
                    };
                    #[cfg(target_os = "macos")]
                    {
                        let changed = file_watches.sync(
                            &signal,
                            &external,
                            &entry_directories,
                            WATCH_LIMIT.saturating_sub(active.len()),
                        );
                        external_dirty.extend(
                            external
                                .iter()
                                .filter(|(_, group)| changed.iter().any(|path| group.matches(path)))
                                .map(|(label, _)| label.clone()),
                        );
                    }
                    if !external_dirty.is_empty() {
                        deadline.get_or_insert(Instant::now() + DEBOUNCE);
                    }
                    let updated_coverage: HashSet<_> = groups
                        .iter()
                        .filter(|(key, group)| {
                            group.recursive_root
                                && covers(key)
                                && group.required.iter().all(|path| covers(path))
                        })
                        .map(|(key, _)| key.clone())
                        .collect();
                    let coverage_changes: Vec<_> = {
                        let mut previous = coverage.lock().unwrap_or_else(|e| e.into_inner());
                        let changed = previous
                            .symmetric_difference(&updated_coverage)
                            .cloned()
                            .collect();
                        *previous = updated_coverage;
                        changed
                    };
                    for (label, group) in &mut external {
                        let covered = group.roots.iter().all(|path| {
                            covers(path) || active.iter().any(|(root, ..)| path == *root)
                        });
                        #[cfg(target_os = "macos")]
                        let covered = covered && file_watches.covered(group);
                        // Initial success/failure is always reported, as is a later loss.
                        if group.covered != Some(covered) {
                            emit_external(
                                &external_events,
                                &external_overflow,
                                ExternalEvent::Coverage {
                                    label: label.clone(),
                                    covered,
                                },
                            );
                            ready.notify_one();
                        }
                        group.covered = Some(covered);
                    }
                    let mut value = stats.lock().unwrap_or_else(|e| e.into_inner());
                    value.worktrees = groups.len();
                    value.registration_plans = clock;
                    value.external_groups = external.len();
                    value.directories = active.len();
                    counters
                        .watch_stream_roots
                        .store(active.len() as u64, Ordering::Relaxed);
                    #[cfg(target_os = "macos")]
                    {
                        counters
                            .watch_vnodes
                            .store(file_watches.0.len() as u64, Ordering::Relaxed);
                        // A directory that is also a pinned parent or a stream
                        // root is counted once, where it was already counted.
                        let entry_vnodes = entry_directories
                            .iter()
                            .filter(|path| {
                                file_watches.0.contains_key(*path)
                                    && !pinned.contains(*path)
                                    && !active.iter().any(|(root, ..)| root == path)
                            })
                            .count();
                        value.files = file_watches.0.len() - entry_vnodes;
                        value.directories += entry_vnodes;
                    }
                    drop(value);
                    for key in &coverage_changes {
                        if events
                            .try_send(Invalidation::Coverage(key.clone()))
                            .is_err()
                        {
                            output_overflow.store(true, Ordering::Release);
                        }
                    }
                    if !coverage_changes.is_empty() {
                        ready.notify_one();
                    }
                }
                reconcile = false;
                batch_count = 0;
                if deadline.is_some_and(|until| Instant::now() >= until) {
                    if all {
                        emit_external(&external_events, &external_overflow, ExternalEvent::All);
                        if events.try_send(Invalidation::All).is_err() {
                            output_overflow.store(true, Ordering::Release);
                        }
                    } else {
                        for key in dirty.drain() {
                            if events.try_send(Invalidation::Worktree(key)).is_err() {
                                output_overflow.store(true, Ordering::Release);
                                break;
                            }
                        }
                    }
                    if !all {
                        for label in external_dirty.drain() {
                            emit_external(
                                &external_events,
                                &external_overflow,
                                ExternalEvent::Changed(label),
                            );
                        }
                    }
                    external_dirty.clear();
                    dirty.clear();
                    all = false;
                    deadline = None;
                    ready.notify_one();
                }
            }
        })?;
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_rescan_and_dropped_output_invalidate_every_cache() {
        let handle = start(Arc::new(tokio::sync::Notify::new())).unwrap();
        handle
            .sender
            .send(Message::Event(Ok(
                Event::new(notify::EventKind::Any).set_flag(notify::event::Flag::Rescan)
            )))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if handle
                .drain()
                .iter()
                .any(|event| matches!(event, Invalidation::All))
            {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        handle.output_overflow.store(true, Ordering::Release);
        assert!(matches!(handle.drain().as_slice(), [Invalidation::All]));
        handle.external_overflow.store(true, Ordering::Release);
        assert_eq!(handle.drain_external(), vec![ExternalEvent::All]);
    }
    #[cfg(target_os = "macos")]
    fn repository(name: &str) -> PathBuf {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("watch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("build/deep")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join(".gitignore"), "build/\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), "").unwrap();
        git2::Repository::init(&root).unwrap();
        std::fs::canonicalize(root).unwrap()
    }
    #[cfg(target_os = "macos")]
    fn wait_until(what: &str, mut done: impl FnMut() -> bool) -> Duration {
        let started = Instant::now();
        while !done() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "timed out: {what}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        started.elapsed()
    }
    #[cfg(target_os = "macos")]
    fn invalidated(handle: &Handle, key: &Path) -> bool {
        handle
            .drain()
            .iter()
            .any(|event| matches!(event, Invalidation::Worktree(path) if path == key))
    }
    #[cfg(target_os = "macos")]
    fn watch_root(handle: &Handle, root: &Path) {
        let plan = Plan::discover(root, Some(root));
        assert!(plan.recursive_root);
        assert!(handle.register(plan));
        wait_until("root coverage", || handle.covered(root));
        // Let coverage invalidations land before measuring.
        std::thread::sleep(Duration::from_millis(250));
        handle.drain();
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn ignored_build_storm_never_reaches_userspace_and_tracked_write_is_prompt() {
        let root = repository("storm");
        assert_eq!(
            Plan::discover(&root, Some(&root)).ignored,
            [root.join("build")]
        );
        let handle = start(Arc::new(tokio::sync::Notify::new())).unwrap();
        watch_root(&handle, &root);
        let counters = handle.counters().clone();
        let events = counters.watch_events.load(Ordering::Relaxed);
        for index in 0..500 {
            let directory = if index % 2 == 0 {
                "build"
            } else {
                "build/deep"
            };
            std::fs::write(root.join(format!("{directory}/out-{index}.o")), [0; 64]).unwrap();
        }
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            !invalidated(&handle, &root),
            "ignored writes queued a git job"
        );
        // Excluded natively: not even a callback, so no userspace filter work.
        assert_eq!(counters.watch_events.load(Ordering::Relaxed), events);
        assert_eq!(counters.ignored_events.load(Ordering::Relaxed), 0);
        std::fs::write(root.join("src/lib.rs"), "fn tracked() {}").unwrap();
        let elapsed = wait_until("tracked write", || invalidated(&handle, &root));
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
        drop(handle);
        let _ = std::fs::remove_dir_all(root);
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn root_add_and_remove_leave_other_streams_running() {
        let [a, b, c] = ["root-a", "root-b", "root-c"].map(repository);
        let handle = start(Arc::new(tokio::sync::Notify::new())).unwrap();
        let counters = handle.counters().clone();
        let restarts = || counters.watch_stream_restarts.load(Ordering::Relaxed);
        let roots = || counters.watch_stream_roots.load(Ordering::Relaxed);
        watch_root(&handle, &a);
        watch_root(&handle, &b);
        assert_eq!((restarts(), roots()), (2, 2));
        watch_root(&handle, &c);
        assert_eq!((restarts(), roots()), (3, 3));
        // Re-registering an unchanged plan starts nothing.
        watch_root(&handle, &a);
        assert_eq!(restarts(), 3);
        // c stops being a worktree root: only its stream goes.
        assert!(handle.register(Plan::discover(&c, None)));
        wait_until("c released", || !handle.covered(&c));
        assert_eq!((restarts(), roots()), (3, 2));
        assert!(handle.covered(&a) && handle.covered(&b));
        handle.drain();
        std::fs::write(a.join("src/lib.rs"), "fn a() {}").unwrap();
        wait_until("a still streams", || invalidated(&handle, &a));
        drop(handle);
        for root in [a, b, c] {
            let _ = std::fs::remove_dir_all(root);
        }
    }
    #[test]
    fn build_and_object_storms_are_filtered_before_queue_admission() {
        for path in [
            "/repo/target/debug/x",
            "/repo/node_modules/x",
            "/repo/.git/objects/ab/cd",
            "/repo/.git/logs/HEAD",
        ] {
            assert!(excluded(Path::new(path)));
        }
        assert!(!excluded(Path::new("/repo/.git/index")));
        assert!(!excluded(Path::new("/repo/src/main.rs")));
    }
    #[test]
    fn queued_registration_burst_uses_one_native_commit_for_final_bounded_roots() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("watch-batch-{}", std::process::id()));
        std::fs::create_dir_all(&fixture).unwrap();
        let mut plans = Vec::new();
        for index in 0..80 {
            let path = fixture.join(format!("directory-{index}"));
            std::fs::create_dir_all(&path).unwrap();
            plans.push(Plan::discover(&path, None));
        }
        let handle = start(Arc::new(tokio::sync::Notify::new())).unwrap();
        let (entered, reached) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        handle
            .sender
            .send(Message::Pause(entered, released))
            .unwrap();
        reached.recv_timeout(Duration::from_secs(3)).unwrap();
        for plan in plans {
            assert!(handle.register(plan));
        }
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let stats = handle.stats();
            if stats.registration_plans == 80 {
                assert_eq!(stats.received_plans, 80);
                assert_eq!(stats.worktrees, 64);
                assert_eq!(stats.directories, 64);
                // macOS: entries-only directories never touch the stream.
                let commits = if cfg!(target_os = "macos") { 0 } else { 1 };
                assert_eq!(stats.registration_batches, commits);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "registration burst did not finish: {stats:?}"
            );
            std::thread::yield_now();
        }
        drop(handle);
        let _ = std::fs::remove_dir_all(fixture);
    }
}
