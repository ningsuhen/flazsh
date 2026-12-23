//! Shared daemon state: session registry, boot id, and the per-lane data the
//! reactor exposes. The reactor (current_thread) owns connections; the git and
//! history lanes (later steps) share this state via `Arc`.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

/// Wire protocol version. Bumped on incompatible framing/semantics changes.
pub const PROTOCOL_VERSION: u32 = 1;

/// A shell session (one persistent connection).
#[derive(Debug, Clone)]
pub struct Session {
    pub session_id: u64,
    pub token: String,
    /// Client pid (from HELLO).
    pub pid: u32,
    /// Client cwd at HELLO time.
    pub cwd: String,
    cwd_bytes: Vec<u8>,
    environment_revision: u64,
    environment_request: Option<u64>,
    environment_generation: u64,
    environment_epoch: u64,
    /// Client tty (from HELLO).
    pub tty: String,
    /// Exit status and background-job count of the session's last PROMPT_CONTEXT.
    prompt_exit: Option<i32>,
    prompt_jobs: u64,
}

impl Session {
    fn new(session_id: u64, pid: u32, cwd: String, tty: String, token: String) -> Self {
        Session {
            session_id,
            token,
            pid,
            cwd_bytes: cwd.as_bytes().to_vec(),
            cwd,
            environment_revision: 0,
            environment_request: None,
            environment_generation: 0,
            environment_epoch: 0,
            tty,
            prompt_exit: None,
            prompt_jobs: 0,
        }
    }
}

/// A session's last-known state for the STATUS op: its directory and the
/// exit status and background jobs of its most recent prompt.
#[derive(Debug, Clone)]
pub struct SessionStatus {
    pub cwd: String,
    pub prompt_exit: Option<i32>,
    pub prompt_jobs: u64,
}

/// The mutable core, guarded by a single lock. Kept small so the reactor never
/// holds it across disk/git (hard rule).
#[derive(Debug)]
pub struct Inner {
    boot_id: u64,
    next_session_id: u64,
    sessions: HashMap<u64, Session>,
}

impl Inner {
    fn new(boot_id: u64) -> Self {
        Inner {
            boot_id,
            next_session_id: 1,
            sessions: HashMap::new(),
        }
    }

    /// Register a new session; returns the assigned id.
    fn register(&mut self, pid: u32, cwd: String, tty: String, token: String) -> u64 {
        let id = self.next_session_id;
        self.next_session_id += 1;
        self.sessions
            .insert(id, Session::new(id, pid, cwd, tty, token));
        id
    }

    fn get_mut(&mut self, id: u64) -> Option<&mut Session> {
        self.sessions.get_mut(&id)
    }

    fn drop_session(&mut self, id: u64) {
        self.sessions.remove(&id);
    }

    fn session_count(&self) -> usize {
        self.sessions.len()
    }
}

/// Shared daemon state.
#[derive(Clone)]
pub struct DaemonState {
    inner: Arc<Mutex<Inner>>,
    pub prompt: Arc<crate::prompt::Prompt>,
    pub environment: Arc<crate::environment::Lane>,
    pub hints: Arc<crate::hints::Hints>,
    history: Arc<Mutex<Option<(flazsh_service::Service, bool)>>>,
    /// Frozen search tokens each connection still holds; closed on disconnect so
    /// a killed picker cannot exhaust the service's search slots.
    searches: Arc<Mutex<std::collections::HashMap<u64, Vec<u64>>>>,
    /// The STATUS op, off by default (`FLAZSH_STATUS=on` turns it on).
    status_enabled: Arc<std::sync::atomic::AtomicBool>,
}
impl std::fmt::Debug for DaemonState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DaemonState")
            .field("boot_id", &self.boot_id())
            .field("sessions", &self.session_count())
            .finish_non_exhaustive()
    }
}

impl DaemonState {
    /// Create state with a fresh boot id. The boot id seeds every generation
    /// number, so a restart starts cold (spec: "generations carry the daemon
    /// boot id").
    pub fn new(boot_id: u64) -> Self {
        DaemonState {
            inner: Arc::new(Mutex::new(Inner::new(boot_id))),
            prompt: Arc::new(crate::prompt::Prompt::default()),
            environment: Arc::new(crate::environment::Lane::default()),
            hints: Arc::default(),
            history: Arc::new(Mutex::new(None)),
            searches: Arc::default(),
            status_enabled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Turn the STATUS op on (`FLAZSH_STATUS=on`). Off by default.
    pub fn enable_status(&self) {
        self.status_enabled
            .store(true, std::sync::atomic::Ordering::Release);
    }
    pub fn status_enabled(&self) -> bool {
        self.status_enabled
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// The daemon boot id (stable for the process lifetime).
    pub fn boot_id(&self) -> u64 {
        self.inner.lock().boot_id
    }
    pub fn set_history(&self, service: flazsh_service::Service, writable: bool) {
        *self.history.lock() = Some((service, writable));
    }
    pub fn history(&self) -> Option<flazsh_service::Service> {
        self.history
            .lock()
            .as_ref()
            .map(|(service, _)| service.clone())
    }
    pub fn history_writable(&self) -> bool {
        self.history
            .lock()
            .as_ref()
            .is_some_and(|(_, writable)| *writable)
    }

    /// Number of live sessions.
    pub fn session_count(&self) -> usize {
        self.inner.lock().session_count()
    }

    /// Register a session. Called on HELLO.
    pub fn register_session(&self, pid: u32, cwd: String, tty: String, token: String) -> u64 {
        self.inner.lock().register(pid, cwd, tty, token)
    }
    pub fn register_session_bytes(&self, pid: u32, cwd: &[u8], tty: String, token: String) -> u64 {
        let mut inner = self.inner.lock();
        let id = inner.register(pid, String::from_utf8_lossy(cwd).into_owned(), tty, token);
        inner.get_mut(id).unwrap().cwd_bytes = cwd.to_vec();
        id
    }
    pub(crate) fn claim_environment(
        &self,
        id: u64,
        request_id: u64,
        cwd: &[u8],
        generation: u64,
        epoch: u64,
    ) -> Option<u64> {
        let mut inner = self.inner.lock();
        let session = inner.get_mut(id)?;
        if session.cwd_bytes != cwd
            || epoch < session.environment_epoch
            || generation < session.environment_generation
            || session
                .environment_request
                .is_some_and(|old| request_id <= old)
        {
            return None;
        }
        session.environment_request = Some(request_id);
        session.environment_generation = generation;
        session.environment_epoch = epoch;
        Some(session.environment_revision)
    }
    pub(crate) fn environment_revision(&self, id: u64) -> Option<u64> {
        self.inner
            .lock()
            .sessions
            .get(&id)
            .map(|s| s.environment_revision)
    }
    pub fn matches_token(&self, id: u64, token: &str) -> bool {
        self.inner
            .lock()
            .sessions
            .get(&id)
            .is_some_and(|session| session.token == token)
    }

    /// The session's last-known state (cwd, last prompt's exit status and jobs)
    /// for the STATUS op; `None` once the session is gone.
    pub fn session_status(&self, id: u64) -> Option<SessionStatus> {
        self.inner.lock().sessions.get(&id).map(|s| SessionStatus {
            cwd: s.cwd.clone(),
            prompt_exit: s.prompt_exit,
            prompt_jobs: s.prompt_jobs,
        })
    }

    /// The newest session whose shell has `pid` (tmux `#{pane_pid}`), so a status
    /// bar's own connection can read a pane's jobs and exit status.
    pub fn session_status_for_pid(&self, pid: u32) -> Option<SessionStatus> {
        let inner = self.inner.lock();
        inner
            .sessions
            .values()
            .filter(|s| s.pid == pid)
            .max_by_key(|s| s.session_id)
            .map(|s| SessionStatus {
                cwd: s.cwd.clone(),
                prompt_exit: s.prompt_exit,
                prompt_jobs: s.prompt_jobs,
            })
    }

    /// Record the exit status and background jobs of a session's PROMPT_CONTEXT.
    pub fn record_prompt_context(&self, id: u64, exit_status: i32, jobs: u64) {
        if let Some(s) = self.inner.lock().get_mut(id) {
            s.prompt_exit = Some(exit_status);
            s.prompt_jobs = jobs;
        }
    }

    /// Update a session's cwd (CHPWD).
    pub fn set_cwd(&self, id: u64, cwd: &str) {
        self.set_cwd_bytes(id, cwd.as_bytes());
    }
    pub fn set_cwd_bytes(&self, id: u64, cwd: &[u8]) {
        if let Some(s) = self.inner.lock().get_mut(id) {
            s.cwd = String::from_utf8_lossy(cwd).into_owned();
            s.cwd_bytes = cwd.to_vec();
            s.environment_revision = s.environment_revision.wrapping_add(1);
        }
        self.environment.discard(id);
    }

    /// Drop a session (connection closed).
    pub fn drop_session(&self, id: u64) {
        self.inner.lock().drop_session(id);
        self.environment.discard(id);
        let leaked = self.searches.lock().remove(&id).unwrap_or_default();
        if let Some(service) = self.history().filter(|_| !leaked.is_empty()) {
            for token in leaked {
                // Best effort: a full queue only delays reclaiming the slot.
                let _ = service.try_request(flazsh_service::Request::SearchClose { token });
            }
        }
    }
    pub(crate) fn track_search(&self, session: u64, token: u64) {
        let mut searches = self.searches.lock();
        let tokens = searches.entry(session).or_default();
        if !tokens.contains(&token) {
            tokens.push(token);
        }
    }
    pub(crate) fn untrack_search(&self, session: u64, token: u64) {
        let mut searches = self.searches.lock();
        if let Some(tokens) = searches.get_mut(&session) {
            tokens.retain(|held| *held != token);
            if tokens.is_empty() {
                searches.remove(&session);
            }
        }
    }
}

/// Derive a boot id from the current time + pid. Not cryptographic — just
/// unique per process start so generations don't collide across restarts.
pub fn fresh_boot_id() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    // Mix the two so distinct fast restarts differ.
    now ^ (pid.wrapping_mul(0x9E3779B97F4A7C15))
}
