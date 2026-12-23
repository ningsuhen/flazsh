//! Typed direnv exports. Admission performs no I/O, hashing, subprocess or shell
//! evaluation. A coordinator coalesces requests; one owned worker supervises the
//! only export process group. No daemon or idle polling is introduced.
#![deny(missing_docs)]
mod process;
mod watch;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::{OsStr, OsString},
    fmt,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, SyncSender, TrySendError},
        Arc,
    },
    time::Duration,
};
use tokio::sync::oneshot;
pub use watch::{FileStamp, Fingerprint, InputMetadata, WatchInput, WatchSource};
const QUEUE: usize = 64;
const MAX_ENV_BYTES: usize = 256 * 1024;
const MAX_CACHE_BYTES: usize = 8 * 1024 * 1024;
// Exact environments include per-pane GPG_TTY. Let small 300-pane contexts
// coexist; the unchanged byte budget still evicts larger keys first. Lazy
// VecDeque growth avoids reserving this ceiling for idle services.
const MAX_ENTRIES: usize = 512;
/// Maximum bytes of direnv stdout read before the export fails with `StdoutLimit`.
pub const MAX_STDOUT: usize = 256 * 1024;
/// Maximum bytes of direnv stderr read before the export fails with `StderrLimit`.
pub const MAX_STDERR: usize = 32 * 1024;

#[derive(Clone, PartialEq, Eq)]
/// A validated, immutable set of environment variables (bounded in count and total bytes).
pub struct Environment {
    values: Arc<BTreeMap<OsString, OsString>>,
    bytes: usize,
}
impl fmt::Debug for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Environment")
            .field("variables", &self.values.len())
            .field("bytes", &self.bytes)
            .finish()
    }
}
impl Environment {
    /// Builds an environment, rejecting empty/`=`/NUL names, NUL values, duplicates and oversize sets.
    pub fn new(values: impl IntoIterator<Item = (OsString, OsString)>) -> Result<Self, Error> {
        let mut environment = BTreeMap::new();
        let mut bytes = 0usize;
        for (name, value) in values {
            if !valid_name(&name) || value.as_bytes().contains(&0) {
                return Err(Error::Invalid("invalid environment entry"));
            }
            bytes = bytes
                .checked_add(name.len())
                .and_then(|size| size.checked_add(value.len() + 2))
                .ok_or(Error::Invalid("environment overflow"))?;
            if bytes > MAX_ENV_BYTES || environment.len() >= 4096 {
                return Err(Error::Invalid("environment exceeds bounds"));
            }
            if environment.insert(name, value).is_some() {
                return Err(Error::Invalid("duplicate environment name"));
            }
        }
        Ok(Self {
            values: Arc::new(environment),
            bytes,
        })
    }
    /// The value of `name`, if set.
    pub fn get(&self, name: impl AsRef<OsStr>) -> Option<&OsStr> {
        self.values.get(name.as_ref()).map(OsString::as_os_str)
    }
    /// Iterates variables in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&OsString, &OsString)> {
        self.values.iter()
    }
    fn digest(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        for (name, value) in self.iter() {
            for bytes in [name.as_bytes(), value.as_bytes()] {
                hash.update((bytes.len() as u64).to_le_bytes());
                hash.update(bytes);
            }
        }
        hash.finalize().into()
    }
}
fn valid_name(name: &OsStr) -> bool {
    !name.is_empty() && !name.as_bytes().iter().any(|byte| matches!(byte, 0 | b'='))
}
#[derive(Clone, PartialEq, Eq)]
/// One typed edit to apply to the shell environment.
pub enum Change {
    /// Export `name` with `value`.
    Set {
        /// Variable name.
        name: OsString,
        /// New value.
        value: OsString,
    },
    /// Remove `name` from the environment.
    Unset {
        /// Variable to remove.
        name: OsString,
    },
}
impl fmt::Debug for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Set { name, value } => f
                .debug_struct("Set")
                .field("name", name)
                .field("value_bytes", &value.len())
                .finish(),
            Self::Unset { name } => f.debug_struct("Unset").field("name", name).finish(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Default)]
/// The ordered edits direnv's export applies on top of the inherited environment.
pub struct Diff {
    /// Edits in application order.
    pub changes: Vec<Change>,
}
impl Diff {
    fn bytes(&self) -> usize {
        self.changes
            .iter()
            .map(|change| match change {
                Change::Set { name, value } => name.len() + value.len() + 32,
                Change::Unset { name } => name.len() + 32,
            })
            .sum()
    }
}
#[derive(Debug, Clone)]
/// A request to resolve the direnv environment for a directory.
pub struct Request {
    /// Absolute working directory to export for.
    pub cwd: PathBuf,
    /// Complete inherited environment, including all DIRENV_* state.
    pub environment: Environment,
    /// Caller-owned editor/session generation; echoed unchanged, never cached.
    pub generation: u64,
    /// Increment on shared watcher/config/allow invalidation.
    pub invalidation_generation: u64,
}
#[derive(Debug, Clone)]
/// Settings for the export worker.
pub struct Config {
    /// Absolute path of the direnv binary.
    pub executable: PathBuf,
    /// Wall-clock limit for one export; must be in (0, 60 s].
    pub timeout: Duration,
}
impl Config {
    /// Config for `executable` with the default 10 s timeout.
    pub fn new(executable: PathBuf) -> Self {
        Self {
            executable,
            timeout: Duration::from_secs(10),
        }
    }
}
#[derive(Debug, Clone, thiserror::Error)]
/// Why a request or service start was refused.
pub enum Error {
    #[error("environment queue full")]
    /// The coordinator queue is full.
    Busy,
    #[error("environment service stopped")]
    /// The service has stopped.
    Closed,
    #[error("invalid environment request: {0}")]
    /// The request or config failed validation; the text says why.
    Invalid(&'static str),
    #[error("environment worker could not start")]
    /// A worker thread could not be spawned.
    Worker,
}
#[derive(Debug, Clone, PartialEq, Eq)]
/// Why an export did not produce a usable diff.
pub enum FailureKind {
    /// Spawning or reading the process failed; `errno` is the OS error if known.
    Io {
        /// OS error number, if any.
        errno: Option<i32>,
    },
    /// direnv exited unsuccessfully; `code` is its exit status, `None` if killed by a signal.
    Exit {
        /// Exit status; `None` if killed by a signal.
        code: Option<i32>,
    },
    /// The export exceeded the configured timeout.
    Timeout,
    /// stdout exceeded [`MAX_STDOUT`].
    StdoutLimit,
    /// stderr exceeded [`MAX_STDERR`].
    StderrLimit,
    /// stdout was not valid JSON.
    InvalidJson,
    /// The JSON did not describe a valid set of changes.
    InvalidDiff,
    /// Watched input files changed while the export ran, so the result may be stale.
    InputsChanged,
    /// Too many (or too large) watched inputs to track.
    WatchLimit,
    /// The service shut down mid-export.
    Stopped,
}
#[derive(Debug, Clone, PartialEq, Eq)]
/// A failed export: its kind and how much output was captured.
pub struct Failure {
    /// What went wrong.
    pub kind: FailureKind,
    /// Bytes of stdout captured before failing.
    pub stdout_bytes: usize,
    /// Bytes of stderr captured before failing.
    pub stderr_bytes: usize,
}
impl Failure {
    fn new(kind: FailureKind) -> Self {
        Self {
            kind,
            stdout_bytes: 0,
            stderr_bytes: 0,
        }
    }
    fn io(error: std::io::Error) -> Self {
        Self::new(FailureKind::Io {
            errno: error.raw_os_error(),
        })
    }
}
#[derive(Debug, Clone)]
/// A successful export, keyed by directory and environment.
pub struct Snapshot {
    /// The canonicalized working directory the export ran in.
    pub canonical_cwd: PathBuf,
    /// SHA-256 of the input environment.
    pub environment_hash: [u8; 32],
    /// The request's invalidation generation when exported.
    pub invalidation_generation: u64,
    /// Edits to apply to the environment.
    pub diff: Diff,
    /// Files the export depended on, with fingerprints for freshness checks.
    pub inputs: Arc<InputMetadata>,
}
#[derive(Debug, Clone)]
/// Result of resolving a request.
pub enum Outcome {
    /// A usable export, possibly served from cache.
    Fresh {
        /// The export result.
        snapshot: Arc<Snapshot>,
        /// True if served from cache without running direnv.
        cache_hit: bool,
    },
    /// A failed/blocked export never exposes an applicable diff. Previous is
    /// diagnostic only and is retained solely for identical cwd/environment.
    Stale {
        /// Earlier export for the same cwd and environment, if any.
        previous: Option<Arc<Snapshot>>,
        /// Why the new export failed.
        failure: Failure,
        /// Inputs observed during the failed export.
        inputs: Arc<InputMetadata>,
    },
}
#[derive(Debug, Clone)]
/// A request paired with its outcome.
pub struct Resolution {
    /// The request this answers.
    pub request: Request,
    /// The result for `request`.
    pub outcome: Outcome,
}
impl Resolution {
    /// Root must use this gate against the latest incoming request before applying
    /// typed Set/Unset operations. No canonicalization or I/O is performed here.
    pub fn fresh_for(&self, current: &Request) -> Option<&Snapshot> {
        if self.request.cwd != current.cwd
            || self.request.generation != current.generation
            || self.request.invalidation_generation != current.invalidation_generation
            || self.request.environment != current.environment
        {
            return None;
        }
        match &self.outcome {
            Outcome::Fresh { snapshot, .. } => Some(snapshot),
            Outcome::Stale { .. } => None,
        }
    }
}
/// Receiver for the eventual [`Resolution`] of a queued request.
pub type Reply = oneshot::Receiver<Result<Resolution, Error>>;
struct Pending {
    request: Request,
    reply: oneshot::Sender<Result<Resolution, Error>>,
}
enum Message {
    Resolve(Pending),
    Completed(Box<Completed>),
    Shutdown,
}
struct Inner {
    sender: SyncSender<Message>,
    stopped: Arc<AtomicBool>,
    /// Cached entry count, a gauge written only by the coordinator.
    entries: Arc<AtomicUsize>,
}
impl Drop for Inner {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.sender.try_send(Message::Shutdown);
    }
}
#[derive(Clone)]
/// Handle to the environment service (coordinator plus export worker); cheap to clone.
pub struct Service {
    inner: Arc<Inner>,
}
impl Service {
    /// Validates `config` and starts the coordinator and export worker threads.
    pub fn start(config: Config) -> Result<Self, Error> {
        if !config.executable.is_absolute()
            || config.timeout.is_zero()
            || config.timeout > Duration::from_secs(60)
        {
            return Err(Error::Invalid(
                "absolute executable and timeout in (0,60s] required",
            ));
        }
        let (sender, receiver) = mpsc::sync_channel(QUEUE);
        let (jobs, job_receiver) = mpsc::sync_channel::<Job>(16);
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stopped);
        let completed = sender.clone();
        std::thread::Builder::new()
            .name("flazsh-direnv-export".into())
            .spawn(move || {
                for job in job_receiver {
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let result =
                        process::export(&config, &job.key.cwd, &job.environment, &worker_stop);
                    if completed
                        .send(Message::Completed(Box::new(Completed {
                            key: job.key,
                            result,
                        })))
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|_| Error::Worker)?;
        let coordinator_stop = Arc::clone(&stopped);
        let entries = Arc::new(AtomicUsize::new(0));
        let coordinator_entries = Arc::clone(&entries);
        std::thread::Builder::new()
            .name("flazsh-direnv-cache".into())
            .spawn(move || coordinate(receiver, jobs, coordinator_stop, coordinator_entries))
            .map_err(|_| {
                stopped.store(true, Ordering::Release);
                Error::Worker
            })?;
        Ok(Self {
            inner: Arc::new(Inner {
                sender,
                stopped,
                entries,
            }),
        })
    }
    /// Completed exports currently cached (a gauge).
    pub fn cache_entries(&self) -> usize {
        self.inner.entries.load(Ordering::Relaxed)
    }
    /// Queues `request` without blocking; fails if invalid, stopped, or the queue is full.
    pub fn try_request(&self, request: Request) -> Result<Reply, Error> {
        if !request.cwd.is_absolute() || request.cwd.as_os_str().len() > 4096 {
            return Err(Error::Invalid("absolute cwd required"));
        }
        if self.inner.stopped.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        let (reply, receiver) = oneshot::channel();
        self.inner
            .sender
            .try_send(Message::Resolve(Pending { request, reply }))
            .map_err(|error| match error {
                TrySendError::Full(_) => Error::Busy,
                TrySendError::Disconnected(_) => Error::Closed,
            })?;
        Ok(receiver)
    }
}
#[derive(Clone, PartialEq, Eq)]
struct Key {
    cwd: PathBuf,
    environment_hash: [u8; 32],
    invalidation: u64,
}
/// The full environment travels with the job only; a cached entry keeps its digest.
struct Job {
    key: Key,
    environment: Environment,
}
struct Completed {
    key: Key,
    result: process::Export,
}
struct Flight {
    key: Key,
    waiters: Vec<Pending>,
    previous: Option<Arc<Snapshot>>,
}
#[derive(Clone)]
struct Cached {
    key: Key,
    outcome: Outcome,
    bytes: usize,
}
fn inputs(outcome: &Outcome) -> &Arc<InputMetadata> {
    match outcome {
        Outcome::Fresh { snapshot, .. } => &snapshot.inputs,
        Outcome::Stale { inputs, .. } => inputs,
    }
}
fn previous(cache: &VecDeque<Cached>, key: &Key) -> Option<Arc<Snapshot>> {
    cache.iter().rev().find_map(|entry| {
        if entry.key.cwd == key.cwd && entry.key.environment_hash == key.environment_hash {
            match &entry.outcome {
                Outcome::Fresh { snapshot, .. } => Some(Arc::clone(snapshot)),
                Outcome::Stale { previous, .. } => previous.clone(),
            }
        } else {
            None
        }
    })
}
/// What a cached entry really holds: the digest key, the diff and the inputs. The
/// requesting environment is deliberately not retained.
fn entry_bytes(key: &Key, inputs: &InputMetadata, outcome: &Outcome) -> usize {
    std::mem::size_of::<Key>()
        + key.cwd.as_os_str().len()
        + inputs.bytes()
        + match outcome {
            Outcome::Fresh { snapshot, .. } => snapshot.diff.bytes(),
            Outcome::Stale { previous, .. } => previous.as_ref().map_or(0, |snapshot| {
                snapshot.diff.bytes() + snapshot.inputs.bytes()
            }),
        }
        + 256
}
fn coordinate(
    receiver: mpsc::Receiver<Message>,
    jobs: SyncSender<Job>,
    stopped: Arc<AtomicBool>,
    entries: Arc<AtomicUsize>,
) {
    let mut cache = VecDeque::<Cached>::new();
    let mut flights = Vec::<Flight>::new();
    let mut waiting = 0usize;
    while let Ok(message) = receiver.recv() {
        if stopped.load(Ordering::Acquire) {
            if let Message::Resolve(pending) = message {
                let _ = pending.reply.send(Err(Error::Closed));
            }
            break;
        }
        match message {
            Message::Shutdown => break,
            Message::Resolve(pending) => {
                let canonical = match std::fs::canonicalize(&pending.request.cwd) {
                    Ok(path) if path.is_dir() => path,
                    Ok(_) => {
                        let _ = pending.reply.send(Ok(Resolution {
                            request: pending.request,
                            outcome: Outcome::Stale {
                                previous: None,
                                failure: Failure::new(FailureKind::Io {
                                    errno: Some(libc::ENOTDIR),
                                }),
                                inputs: Arc::new(InputMetadata::default()),
                            },
                        }));
                        continue;
                    }
                    Err(error) => {
                        let _ = pending.reply.send(Ok(Resolution {
                            request: pending.request,
                            outcome: Outcome::Stale {
                                previous: None,
                                failure: Failure::io(error),
                                inputs: Arc::new(InputMetadata::default()),
                            },
                        }));
                        continue;
                    }
                };
                let key = Key {
                    cwd: canonical,
                    environment_hash: pending.request.environment.digest(),
                    invalidation: pending.request.invalidation_generation,
                };
                if let Some(position) = cache
                    .iter()
                    .position(|entry| entry.key == key && inputs(&entry.outcome).unchanged())
                {
                    let mut entry = cache.remove(position).unwrap();
                    if let Outcome::Fresh { cache_hit, .. } = &mut entry.outcome {
                        *cache_hit = true;
                    }
                    let _ = pending.reply.send(Ok(Resolution {
                        request: pending.request,
                        outcome: entry.outcome.clone(),
                    }));
                    cache.push_back(entry);
                    continue;
                }
                if waiting >= QUEUE {
                    let _ = pending.reply.send(Err(Error::Busy));
                    continue;
                }
                if let Some(flight) = flights.iter_mut().find(|flight| flight.key == key) {
                    flight.waiters.push(pending);
                    waiting += 1;
                    continue;
                }
                let old = previous(&cache, &key);
                match jobs.try_send(Job {
                    key: key.clone(),
                    environment: pending.request.environment.clone(),
                }) {
                    Ok(()) => {
                        flights.push(Flight {
                            key,
                            waiters: vec![pending],
                            previous: old,
                        });
                        waiting += 1;
                    }
                    Err(_) => {
                        let _ = pending.reply.send(Err(Error::Busy));
                    }
                }
            }
            Message::Completed(completed) => {
                let Some(position) = flights
                    .iter()
                    .position(|flight| flight.key == completed.key)
                else {
                    continue;
                };
                let flight = flights.swap_remove(position);
                waiting = waiting.saturating_sub(flight.waiters.len());
                let outcome = match completed.result.result {
                    Ok(diff) => Outcome::Fresh {
                        snapshot: Arc::new(Snapshot {
                            canonical_cwd: completed.key.cwd.clone(),
                            environment_hash: completed.key.environment_hash,
                            invalidation_generation: completed.key.invalidation,
                            diff,
                            inputs: Arc::clone(&completed.result.inputs),
                        }),
                        cache_hit: false,
                    },
                    Err(failure) => Outcome::Stale {
                        previous: flight.previous,
                        failure,
                        inputs: Arc::clone(&completed.result.inputs),
                    },
                };
                let bytes = entry_bytes(&completed.key, &completed.result.inputs, &outcome);
                if completed.result.inputs.complete && bytes <= MAX_CACHE_BYTES {
                    cache.retain(|entry| entry.key != completed.key);
                    while cache.len() >= MAX_ENTRIES
                        || cache.iter().map(|entry| entry.bytes).sum::<usize>() + bytes
                            > MAX_CACHE_BYTES
                    {
                        cache.pop_front();
                    }
                    cache.push_back(Cached {
                        key: completed.key,
                        outcome: outcome.clone(),
                        bytes,
                    });
                    entries.store(cache.len(), Ordering::Relaxed);
                }
                for pending in flight.waiters {
                    let _ = pending.reply.send(Ok(Resolution {
                        request: pending.request,
                        outcome: outcome.clone(),
                    }));
                }
            }
        }
    }
    stopped.store(true, Ordering::Release);
    for flight in flights {
        for pending in flight.waiters {
            let _ = pending.reply.send(Err(Error::Closed));
        }
    }
    for message in receiver.try_iter() {
        if let Message::Resolve(pending) = message {
            let _ = pending.reply.send(Err(Error::Closed));
        }
    }
}

/// Test support: the `#!/bin/sh` script `body` written once, mode 0700, at
/// `<directory>/fixture-<hash>.sh`.
/// macOS inspects a newly written executable on its first launch; with syspolicyd
/// busy that took 1–3 s, past the provider deadlines tests depend on. A content
/// addressed file that outlives the run pays it once instead of in every test.
#[doc(hidden)]
pub fn fixture_executable(
    directory: &std::path::Path,
    body: &str,
) -> std::io::Result<std::path::PathBuf> {
    use std::{os::unix::fs::PermissionsExt, sync::atomic::AtomicU64};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    // The launch below must not run the body: a fixture may block on a test's gate or
    // count its own runs. This line, right after the shebang, exits on that launch.
    const LAUNCH: &str = "--fixture-launch";
    let (shebang, rest) = body.split_once('\n').unwrap_or((body, ""));
    let script = format!("{shebang}\n[ \"$1\" = {LAUNCH} ] && exit 0\n{rest}");
    let hash: String = Sha256::digest(script.as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let path = directory.join(format!("fixture-{hash}.sh"));
    if !path.exists() {
        std::fs::create_dir_all(directory)?;
        let partial = directory.join(format!(
            ".fixture-{hash}.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&partial, script)?;
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o700))?;
        // link, not rename: a rename would replace the inode a concurrent test is already
        // running, which the export watch reads as an input that changed (InputsChanged).
        match std::fs::hard_link(&partial, &path) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                let _ = std::fs::remove_file(&partial);
                return Err(error);
            }
            _ => {}
        }
        std::fs::remove_file(&partial)?;
    }
    // A thread forking elsewhere can still hold the write fd until its exec, so the first exec of a fresh
    // script may fail with ETXTBSY; wait that out here rather than letting the caller's provider fail.
    for _ in 0..200 {
        match std::process::Command::new(&path).arg(LAUNCH).output() {
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => break,
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn making_a_fixture_never_runs_its_body() {
        let directory =
            std::env::temp_dir().join(format!("flazsh-fixture-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let ran = directory.join("ran");
        let body = format!("#!/bin/sh\necho x >> '{}'\n", ran.display());
        let script = fixture_executable(&directory, &body).unwrap();
        assert!(!ran.exists(), "the launch ran the body");
        assert!(std::process::Command::new(script)
            .status()
            .unwrap()
            .success());
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "x\n");
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn full_admission_never_waits_or_touches_filesystem() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        let service = Service {
            inner: Arc::new(Inner {
                sender,
                stopped: Arc::new(AtomicBool::new(false)),
                entries: Arc::new(AtomicUsize::new(0)),
            }),
        };
        let request = Request {
            cwd: PathBuf::from("/nonexistent-admission-fixture"),
            environment: Environment::new([]).unwrap(),
            generation: 1,
            invalidation_generation: 0,
        };
        let _first = service.try_request(request.clone()).unwrap();
        assert!(matches!(service.try_request(request), Err(Error::Busy)));
    }
    #[test]
    fn digest_distinguishes_where_a_name_ends_and_a_value_starts() {
        let env =
            |name: &str, value: &str| Environment::new([(name.into(), value.into())]).unwrap();
        assert_ne!(env("AB", "C").digest(), env("A", "BC").digest());
        let two = Environment::new([("A".into(), "BC".into()), ("D".into(), "".into())]).unwrap();
        let other = Environment::new([("A".into(), "B".into()), ("CD".into(), "".into())]).unwrap();
        assert_ne!(two.digest(), other.digest());
    }
    #[test]
    fn completed_entry_accounts_no_environment_bytes() {
        let big = Environment::new([("BIG".into(), "x".repeat(100 * 1024).into())]).unwrap();
        let key = Key {
            cwd: PathBuf::from("/work"),
            environment_hash: big.digest(),
            invalidation: 0,
        };
        let outcome = Outcome::Fresh {
            snapshot: Arc::new(Snapshot {
                canonical_cwd: key.cwd.clone(),
                environment_hash: key.environment_hash,
                invalidation_generation: 0,
                diff: Diff::default(),
                inputs: Arc::new(InputMetadata::default()),
            }),
            cache_hit: false,
        };
        let bytes = entry_bytes(&key, &InputMetadata::default(), &outcome);
        assert!(bytes < 512, "entry accounts {bytes} bytes");
    }
    #[test]
    fn environment_rejects_ambiguous_names_nul_and_duplicate_values() {
        assert!(Environment::new([("A=B".into(), "value".into())]).is_err());
        assert!(Environment::new([("A".into(), "contains\0nul".into())]).is_err());
        assert!(
            Environment::new([("A".into(), "one".into()), ("A".into(), "two".into())]).is_err()
        );
    }
}
