//! Reactor-safe admission; all I/O, contextual preparation and index construction
//! run on native workers. Durable writes never wait for catalog reconstruction.
mod context;
mod memory;
#[doc(hidden)]
pub mod refit;
pub mod replay;
pub use memory::footprint_kb;
mod scopes;
pub use scopes::SearchScope;
mod utility;
pub use context::{Context, RecentCommand};
use context::{ContextCache, SharedContext};
use flazsh_history::feedback::Metrics;
use flazsh_history::{
    search::{self, Cursor, Directory, Index, Page},
    suggest::{Catalog, ContextSnapshot, Suggestion},
    Event, GapReceipt, History, RecordingGap, Watermark,
};
use flazsh_metrics::{model::AtomicHistogram, Histogram};
use rusqlite::params;
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
        mpsc::{self, SyncSender, TrySendError},
        Arc, Condvar, Mutex,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::oneshot;
pub use utility::UtilityEvent;

pub type Reply = oneshot::Receiver<Result<Response, Error>>;
const MAX_SEARCHES: usize = 32;
const MAX_INPUT: usize = 65536;
const MAX_QUEUED_REQUESTS: usize = 1024;
const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;
const MAX_CONTEXT_WAITERS: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    ReadWrite,
    ReadOnly,
}
#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error("history queue full")]
    Busy,
    #[error("optional history work cancelled")]
    Cancelled,
    #[error("history service stopped")]
    Closed,
    #[error("invalid request: {0}")]
    Invalid(&'static str),
    #[error("read-only history service")]
    ReadOnly,
    #[error("history operation: {0}")]
    Storage(String),
}
impl From<flazsh_history::Error> for Error {
    fn from(error: flazsh_history::Error) -> Self {
        Self::Storage(error.to_string())
    }
}
impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error.to_string())
    }
}

#[derive(Debug)]
pub enum Request {
    Commit(Vec<Event>),
    RecordGap(RecordingGap),
    Resume {
        session: String,
    },
    /// Directory evidence is computed here, never on the reactor. Tokens are
    /// caller-owned context identities; reusing one replaces its snapshot.
    PrepareContext {
        token: u64,
        directory: Vec<u8>,
    },
    PrepareContextRich {
        token: u64,
        context: Context,
    },
    /// Caller-provided identity remains stable across reconnects/replay.
    RecordUtility {
        session: String,
        event_id: u64,
        event: UtilityEvent,
    },
    Metrics,
    Suggest {
        context: Option<u64>,
        prefix: Vec<u8>,
    },
    PrepareSearchScope {
        token: u64,
        scope: SearchScope,
    },
    SearchScopedOpen {
        scope_token: u64,
        query: Vec<u8>,
        limit: usize,
    },
    SearchPrevious {
        token: u64,
        limit: usize,
    },
    SearchOpen {
        query: Vec<u8>,
        limit: usize,
    },
    SearchPage {
        token: u64,
        limit: usize,
    },
    SearchClose {
        token: u64,
    },
    Visit {
        directory: Vec<u8>,
        timestamp_ms: i64,
    },
    Jump {
        query: Vec<u8>,
        now: i64,
    },
    /// History commands that extend `prefix`, best first, at most `limit` (16).
    Completion {
        prefix: Vec<u8>,
        limit: usize,
    },
    /// Up/Down history: commands extending `prefix` (may be empty), newest first across
    /// every session, at most `limit` (32).
    Recent {
        prefix: Vec<u8>,
        limit: usize,
    },
    /// Exact original command bytes; occurrences ordered newest first. Offset
    /// pagination is deliberately read-only and not a frozen search session.
    Detail {
        history_id: i64,
    },
    Occurrences {
        command: Vec<u8>,
        offset: u32,
        limit: usize,
    },
    /// Explicit refresh supports shadowing a corpus written by another process.
    Refresh,
    /// Watch hints can skip a rebuild only when the same observer connection
    /// proves that both the committed data and exact aging second are unchanged.
    /// Replacing the database inode still requires restarting persistent readers;
    /// neither this hint nor forced Refresh reopens an already-held old file.
    RefreshIfChanged,
}
#[derive(Debug)]
pub enum Response {
    Ready,
    UtilityRecorded,
    Metrics(Metrics),
    Durable(Vec<Watermark>),
    GapRecorded(GapReceipt),
    Resumed(Watermark),
    ContextReady { token: u64, generation: u64 },
    ScopeReady { token: u64, generation: u64 },
    Suggestion(Option<Suggestion>),
    Search { token: u64, page: Page },
    Jump(Option<Vec<u8>>),
    Completion(Vec<Arc<[u8]>>),
    Detail(Vec<Occurrence>),
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    pub id: i64,
    pub command: Vec<u8>,
    pub host: Vec<u8>,
    pub directory: Vec<u8>,
    pub session: Option<i64>,
    pub started: Option<i64>,
    pub duration: Option<i64>,
    pub exit_status: Option<i32>,
}
#[derive(Clone, Default)]
struct Cancellation(Arc<AtomicBool>);
impl Cancellation {
    fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    fn check(&self) -> Result<(), Error> {
        if self.cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
}
#[derive(Default)]
struct QueryState {
    jobs: VecDeque<Pending>,
    closed: bool,
}
struct QueryQueue {
    state: Mutex<QueryState>,
    available: Condvar,
    capacity: usize,
    skipped: AtomicUsize,
    started: AtomicUsize,
}
struct QueryLifecycle(Arc<QueryQueue>);
impl Drop for QueryLifecycle {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().closed = true;
        self.0.available.notify_all();
    }
}
#[derive(Clone)]
struct QuerySender {
    queue: Arc<QueryQueue>,
    _lifecycle: Arc<QueryLifecycle>,
}
impl QuerySender {
    fn new(capacity: usize) -> (Self, Arc<QueryQueue>) {
        let queue = Arc::new(QueryQueue {
            state: Mutex::new(QueryState::default()),
            available: Condvar::new(),
            capacity,
            skipped: AtomicUsize::new(0),
            started: AtomicUsize::new(0),
        });
        (
            Self {
                queue: queue.clone(),
                _lifecycle: Arc::new(QueryLifecycle(queue.clone())),
            },
            queue,
        )
    }
    fn prune(&self) {
        let mut state = self.queue.state.lock().unwrap();
        let before = state.jobs.len();
        state.jobs.retain(|pending| !pending.cancelled());
        self.queue
            .skipped
            .fetch_add(before - state.jobs.len(), Ordering::AcqRel);
    }
    fn try_send(&self, pending: Pending) -> Result<(), Box<TrySendError<Pending>>> {
        self.prune();
        let mut state = self.queue.state.lock().unwrap();
        if state.closed {
            return Err(Box::new(TrySendError::Disconnected(pending)));
        }
        if state.jobs.len() >= self.queue.capacity {
            return Err(Box::new(TrySendError::Full(pending)));
        }
        state.jobs.push_back(pending);
        self.queue.available.notify_one();
        Ok(())
    }
}
impl QueryQueue {
    fn pop(&self) -> Option<Pending> {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(pending) = state.jobs.pop_front() {
                return Some(pending);
            }
            if state.closed {
                return None;
            }
            state = self.available.wait(state).unwrap();
        }
    }
    #[cfg(test)]
    fn try_recv(&self) -> Result<Pending, mpsc::TryRecvError> {
        self.state
            .lock()
            .unwrap()
            .jobs
            .pop_front()
            .ok_or(mpsc::TryRecvError::Empty)
    }
}
#[derive(Default)]
struct OptionalState {
    #[cfg(test)]
    query_pause: Mutex<Option<TestPause>>,
    #[cfg(test)]
    context_pause: Mutex<Option<TestPause>>,
    flights: Arc<Mutex<ContextFlights>>,
    /// Shared with the service thread so the daemon can sweep and count models.
    registry: Arc<Mutex<ContextCache>>,
    contexts_started: AtomicUsize,
    contexts_cancelled: AtomicUsize,
    /// EDITs answered from the global snapshot because the token had no live context.
    edits_global_fallback: AtomicUsize,
    context_preps: AtomicUsize,
    context_prep_us: AtomicUsize,
    context_prep_max_us: AtomicUsize,
    refreshes: AtomicUsize,
    refresh_us: AtomicUsize,
    refresh_max_us: AtomicUsize,
    context_prep_hist: AtomicHistogram,
    refresh_hist: AtomicHistogram,
}
impl OptionalState {
    fn record_prep(&self, started: Instant) {
        let us = started.elapsed().as_micros().min(usize::MAX as u128) as usize;
        self.context_preps.fetch_add(1, Ordering::AcqRel);
        self.context_prep_us.fetch_add(us, Ordering::AcqRel);
        self.context_prep_max_us.fetch_max(us, Ordering::AcqRel);
        self.context_prep_hist.record(us as u64);
    }
    fn record_refresh(&self, started: Instant) {
        let us = started.elapsed().as_micros().min(usize::MAX as u128) as usize;
        self.refreshes.fetch_add(1, Ordering::AcqRel);
        self.refresh_us.fetch_add(us, Ordering::AcqRel);
        self.refresh_max_us.fetch_max(us, Ordering::AcqRel);
        self.refresh_hist.record(us as u64);
    }
}
#[cfg(test)]
struct TestPause {
    entered: mpsc::SyncSender<()>,
    release: mpsc::Receiver<()>,
}
#[cfg(test)]
impl TestPause {
    fn wait(self) {
        let _ = self.entered.send(());
        let _ = self.release.recv();
    }
}
#[derive(Debug, Clone, Copy)]
pub struct OptionalStats {
    pub queued: usize,
    pub queries_started: usize,
    pub queries_cancelled: usize,
    pub contexts_started: usize,
    pub contexts_cancelled: usize,
    pub edits_global_fallback: usize,
    pub context_preps: usize,
    pub context_prep_us: usize,
    pub context_prep_max_us: usize,
    pub refreshes: usize,
    pub refresh_us: usize,
    pub refresh_max_us: usize,
    pub context_prep_hist: Histogram,
    pub refresh_hist: Histogram,
}
impl OptionalStats {
    /// Latency histograms, named as the snapshot store and the dashboard expect them.
    pub fn histograms(&self) -> Vec<(&'static str, Histogram)> {
        vec![
            ("context_prep", self.context_prep_hist),
            ("refresh", self.refresh_hist),
        ]
    }

    /// Stable `name -> value` view shared by the STATS op and the periodic log line.
    pub fn pairs(&self) -> [(&'static str, usize); 12] {
        [
            ("queries_started", self.queries_started),
            ("queries_cancelled", self.queries_cancelled),
            ("contexts_started", self.contexts_started),
            ("contexts_cancelled", self.contexts_cancelled),
            ("edits_global_fallback", self.edits_global_fallback),
            ("context_preps", self.context_preps),
            ("context_prep_us", self.context_prep_us),
            ("context_prep_max_us", self.context_prep_max_us),
            ("refreshes", self.refreshes),
            ("refresh_us", self.refresh_us),
            ("refresh_max_us", self.refresh_max_us),
            ("queued", self.queued),
        ]
    }
}
pub struct OptionalReply {
    receiver: Reply,
    cancellation: Cancellation,
    queries: QuerySender,
    state: Arc<OptionalState>,
}
impl std::future::Future for OptionalReply {
    type Output = Result<Result<Response, Error>, oneshot::error::RecvError>;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.receiver).poll(cx)
    }
}
impl Drop for OptionalReply {
    fn drop(&mut self) {
        self.cancellation.0.store(true, Ordering::Release);
        self.queries.prune();
        self.state.flights.lock().unwrap().prune();
    }
}

struct QueuePermit {
    bytes: usize,
    queued: Arc<AtomicUsize>,
}
impl Drop for QueuePermit {
    fn drop(&mut self) {
        self.queued.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}
struct Pending {
    request: Request,
    reply: oneshot::Sender<Result<Response, Error>>,
    permit: QueuePermit,
    cancellation: Option<Cancellation>,
}
impl Pending {
    fn cancelled(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(Cancellation::cancelled)
    }
}
#[derive(Clone)]
pub struct Service {
    sender: SyncSender<Pending>,
    suggestions: QuerySender,
    optional: Arc<OptionalState>,
    queued: Arc<AtomicUsize>,
}
impl Service {
    /// Returns immediately; await startup before admitting real traffic. A failed
    /// startup closes the lane. Dropping all handles drains admitted work and exits.
    pub fn start(path: impl Into<PathBuf>, mode: Mode) -> Result<(Self, Reply), Error> {
        let path = path.into();
        if path.as_os_str().is_empty() || path == Path::new(":memory:") {
            return Err(Error::Invalid("explicit file database path required"));
        }
        let (sender, receiver) = mpsc::sync_channel::<Pending>(MAX_QUEUED_REQUESTS);
        let (suggestions, query_queue) = QuerySender::new(MAX_QUEUED_REQUESTS);
        let optional = Arc::new(OptionalState::default());
        let optional_worker = optional.clone();
        let query_sender = suggestions.clone();
        let (ready, startup) = oneshot::channel();
        std::thread::Builder::new()
            .name("flazsh-history-service".into())
            .spawn(move || {
                if let Err(error) = run_service(
                    &path,
                    mode,
                    receiver,
                    ready,
                    query_sender,
                    query_queue,
                    optional_worker,
                ) {
                    // Startup failure drops the ready receiver; runtime failures
                    // are returned through individual request receipts.
                    let _ = error;
                }
            })
            .map_err(|error| Error::Storage(error.to_string()))?;
        Ok((
            Self {
                sender,
                suggestions,
                optional,
                queued: Arc::new(AtomicUsize::new(0)),
            },
            startup,
        ))
    }
    /// No waiting, disk access, SQLite, clocks or index building on the caller.
    /// Admission bounds both request count and each request's retained payload.
    pub fn try_request(&self, request: Request) -> Result<Reply, Error> {
        self.admit(request, None)
    }
    pub fn try_optional(&self, request: Request) -> Result<OptionalReply, Error> {
        if !matches!(
            request,
            Request::Suggest { .. }
                | Request::PrepareContext { .. }
                | Request::PrepareContextRich { .. }
        ) {
            return Err(Error::Invalid("non-optional request cannot be cancelled"));
        }
        let cancellation = Cancellation::default();
        let receiver = self.admit(request, Some(cancellation.clone()))?;
        Ok(OptionalReply {
            receiver,
            cancellation,
            queries: self.suggestions.clone(),
            state: self.optional.clone(),
        })
    }
    /// Drop idle suggestion models; the daemon calls this from its periodic tick.
    pub fn sweep_contexts(&self) {
        self.optional.registry.lock().unwrap().sweep(Instant::now());
    }
    pub fn context_models(&self) -> usize {
        self.optional.registry.lock().unwrap().len()
    }
    pub fn optional_stats(&self) -> OptionalStats {
        OptionalStats {
            queued: self.suggestions.queue.state.lock().unwrap().jobs.len(),
            queries_started: self.suggestions.queue.started.load(Ordering::Acquire),
            queries_cancelled: self.suggestions.queue.skipped.load(Ordering::Acquire),
            contexts_started: self.optional.contexts_started.load(Ordering::Acquire),
            contexts_cancelled: self.optional.contexts_cancelled.load(Ordering::Acquire),
            edits_global_fallback: self.optional.edits_global_fallback.load(Ordering::Acquire),
            context_preps: self.optional.context_preps.load(Ordering::Acquire),
            context_prep_us: self.optional.context_prep_us.load(Ordering::Acquire),
            context_prep_max_us: self.optional.context_prep_max_us.load(Ordering::Acquire),
            refreshes: self.optional.refreshes.load(Ordering::Acquire),
            refresh_us: self.optional.refresh_us.load(Ordering::Acquire),
            refresh_max_us: self.optional.refresh_max_us.load(Ordering::Acquire),
            context_prep_hist: self.optional.context_prep_hist.snapshot(),
            refresh_hist: self.optional.refresh_hist.snapshot(),
        }
    }
    fn admit(&self, request: Request, cancellation: Option<Cancellation>) -> Result<Reply, Error> {
        let bytes = validate(&request)? + std::mem::size_of::<Pending>();
        self.queued
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |queued| {
                queued
                    .checked_add(bytes)
                    .filter(|total| *total <= MAX_QUEUED_BYTES)
            })
            .map_err(|_| Error::Busy)?;
        let permit = QueuePermit {
            bytes,
            queued: Arc::clone(&self.queued),
        };
        let (reply, receiver) = oneshot::channel();
        // Ready snapshots need no writer ordering. Bypass its queue so typing
        // does not pay two thread wakeups or wait behind durable disk work.
        let pending = Pending {
            request,
            reply,
            permit,
            cancellation,
        };
        let result = if matches!(pending.request, Request::Suggest { .. }) {
            self.suggestions.try_send(pending)
        } else {
            self.sender.try_send(pending).map_err(Box::new)
        };
        result.map_err(|error| match *error {
            TrySendError::Full(_) => Error::Busy,
            TrySendError::Disconnected(_) => Error::Closed,
        })?;
        Ok(receiver)
    }
}
type Sender = oneshot::Sender<Result<Response, Error>>;

/// Drain only consecutive requests already queued. No batching timer, waiting
/// for peers, or reordering across a read/gap/context/utility operation.
fn queued_writes(
    first: Pending,
    receiver: &mpsc::Receiver<Pending>,
    deferred: &mut Option<Pending>,
) -> Vec<Pending> {
    let utility = matches!(first.request, Request::RecordUtility { .. });
    let mut count = match &first.request {
        Request::Commit(events) => events.len(),
        Request::RecordUtility { .. } => 1,
        _ => unreachable!(),
    };
    // Admission is conservative relative to History's exact persisted size.
    let payload = |pending: &Pending| pending.permit.bytes - std::mem::size_of::<Pending>();
    let mut bytes = payload(&first);
    let mut batch = vec![first];
    while batch.len() < 128 && count < 128 {
        let Ok(next) = receiver.try_recv() else { break };
        let fits = match &next.request {
            Request::Commit(events) if !utility => {
                events.len() <= 128 - count && payload(&next) <= MAX_INPUT - bytes
            }
            Request::RecordUtility { .. } if utility => payload(&next) <= MAX_INPUT - bytes,
            _ => false,
        };
        if !fits {
            *deferred = Some(next);
            break;
        }
        count += match &next.request {
            Request::Commit(events) => events.len(),
            _ => 1,
        };
        bytes += payload(&next);
        batch.push(next);
    }
    batch
}

fn utility_queued(mut store: Option<&mut utility::LocalStore>, batch: Vec<Pending>) {
    fn record(pending: &Pending) -> utility::Record<'_> {
        match &pending.request {
            Request::RecordUtility {
                session,
                event_id,
                event,
            } => utility::Record {
                session,
                event_id: *event_id,
                event,
            },
            _ => unreachable!(),
        }
    }
    let records: Vec<_> = batch.iter().map(record).collect();
    let result = match store.as_deref_mut() {
        Some(store) => store.record_batch(&records),
        None => Err(Error::ReadOnly),
    };
    if batch.len() == 1 {
        let pending = batch.into_iter().next().expect("one utility request");
        let _ = pending
            .reply
            .send(result.map(|_| Response::UtilityRecorded));
        return;
    }
    for pending in batch {
        let result = if result.is_ok() {
            Ok(Response::UtilityRecorded)
        } else {
            match store.as_deref_mut() {
                Some(store) => {
                    let item = record(&pending);
                    store
                        .record(item.session, item.event_id, item.event)
                        .map(|_| Response::UtilityRecorded)
                }
                None => Err(Error::ReadOnly),
            }
        };
        let _ = pending.reply.send(result);
    }
}

fn commit_queued(writer: &mut History, mode: Mode, batch: Vec<Pending>) -> bool {
    fn events(pending: &Pending) -> &[Event] {
        match &pending.request {
            Request::Commit(events) => events.as_slice(),
            _ => unreachable!(),
        }
    }
    let combined: Vec<_> = batch
        .iter()
        .flat_map(|pending| events(pending).iter().cloned())
        .collect();
    let committed = if mode == Mode::ReadOnly {
        Err(Error::ReadOnly)
    } else {
        writer.commit(&combined).map_err(Error::from)
    };
    match committed {
        Ok(watermarks) => {
            for pending in batch {
                let own = watermarks
                    .iter()
                    .filter(|mark| {
                        events(&pending)
                            .iter()
                            .any(|event| event.session == mark.session)
                    })
                    .cloned()
                    .collect();
                let _ = pending.reply.send(Ok(Response::Durable(own)));
            }
            true
        }
        Err(error) => {
            if batch.len() == 1 {
                let pending = batch.into_iter().next().expect("one history request");
                let _ = pending.reply.send(Err(error));
                return false;
            }
            // The combined transaction rolled back. Preserve the original
            // failure isolation: one malformed caller cannot reject its peers.
            let mut any = false;
            for pending in batch {
                let result = if mode == Mode::ReadOnly {
                    Err(Error::ReadOnly)
                } else {
                    writer
                        .commit(events(&pending))
                        .map(Response::Durable)
                        .map_err(Error::from)
                };
                any |= result.is_ok();
                let _ = pending.reply.send(result);
            }
            any
        }
    }
}

struct Generation {
    number: u64,
    index: Arc<Index>,
    catalog: Arc<Catalog>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CatalogStamp {
    version: i64,
    second: i64,
}
impl CatalogStamp {
    fn read(history: &History, second: i64) -> Result<Self, Error> {
        Ok(Self {
            version: history.data_version()?,
            second,
        })
    }
    /// Only the database change counter decides whether a rebuild is needed;
    /// the wall-clock second just labels which instant a catalog was scored at.
    /// Comparing it too made every `RefreshIfChanged` rebuild the whole catalog.
    fn stable(before: Self, after: Self) -> Option<Self> {
        (before.version == after.version).then_some(before)
    }
}
#[derive(Clone, Copy)]
#[repr(u8)]
enum RefreshPolicy {
    Force = 1,
    IfChanged = 2,
}
enum ComputeJob {
    Refresh,
    Prepare {
        id: u64,
        context: Arc<Context>,
        cancellation: Cancellation,
    },
}
struct ContextWaiter {
    token: u64,
    cancellation: Option<Cancellation>,
    reply: Sender,
}
struct ContextFlight {
    id: u64,
    cancellation: Cancellation,
    hash: u64,
    context: Arc<Context>,
    waiters: Vec<ContextWaiter>,
}
#[derive(Default)]
struct ContextFlights {
    flights: Vec<ContextFlight>,
    waiting: usize,
    next: u64,
}
impl ContextFlights {
    fn prune(&mut self) {
        for flight in &mut self.flights {
            flight.waiters.retain(|waiter| {
                !waiter.reply.is_closed()
                    && !waiter
                        .cancellation
                        .as_ref()
                        .is_some_and(Cancellation::cancelled)
            });
            if flight.waiters.is_empty() {
                flight.cancellation.0.store(true, Ordering::Release);
            }
        }
        self.waiting = self.flights.iter().map(|flight| flight.waiters.len()).sum();
    }
}
fn finish_context(
    registry: &Mutex<ContextCache>,
    flights: &Mutex<ContextFlights>,
    id: u64,
    result: Result<Arc<SharedContext>, Error>,
) {
    let flight = {
        let mut flights = flights.lock().unwrap();
        let Some(position) = flights.flights.iter().position(|flight| flight.id == id) else {
            return;
        };
        let flight = flights.flights.swap_remove(position);
        flights.waiting -= flight.waiters.len();
        flight
    };
    let mut replies = Vec::with_capacity(flight.waiters.len());
    {
        let mut cache = registry.lock().unwrap();
        for waiter in flight.waiters {
            if waiter.reply.is_closed()
                || waiter
                    .cancellation
                    .as_ref()
                    .is_some_and(Cancellation::cancelled)
            {
                continue;
            }
            let result = match &result {
                Ok(model) => cache.bind(waiter.token, model, Instant::now()).map(|_| {
                    Response::ContextReady {
                        token: waiter.token,
                        generation: model.snapshot.generation(),
                    }
                }),
                Err(error) => Err(error.clone()),
            };
            replies.push((waiter.reply, result));
        }
    }
    for (reply, result) in replies {
        let _ = reply.send(result);
    }
}
struct RefreshControl {
    signal: SyncSender<ComputeJob>,
    /// Context preparation runs on its own lane so a slow catalog refresh never blocks it.
    prep_signal: SyncSender<ComputeJob>,
    scope_signal: SyncSender<scopes::ScopeJob>,
    waiters: Arc<Mutex<Vec<Sender>>>,
    pending: Arc<AtomicBool>,
    work: Arc<AtomicU8>,
    contexts_pending: Arc<AtomicUsize>,
    registry: Arc<Mutex<ContextCache>>,
    flights: Arc<Mutex<ContextFlights>>,
}
impl RefreshControl {
    fn request(&self, waiter: Option<Sender>, policy: RefreshPolicy) {
        self.work.fetch_or(policy as u8, Ordering::AcqRel);
        if let Some(waiter) = waiter {
            let mut waiters = self.waiters.lock().unwrap();
            if waiters.len() >= 128 {
                let _ = waiter.send(Err(Error::Busy));
                return;
            }
            waiters.push(waiter);
        }
        if !self.pending.swap(true, Ordering::AcqRel) {
            // 32 pending preparations plus one coalesced refresh fit the queue.
            if self.signal.try_send(ComputeJob::Refresh).is_err() {
                self.pending.store(false, Ordering::Release);
            }
        }
    }
    fn prepare_scope(&self, token: u64, scope: SearchScope, reply: Sender) {
        if self
            .contexts_pending
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |count| {
                (count < 32).then_some(count + 1)
            })
            .is_err()
        {
            let _ = reply.send(Err(Error::Busy));
            return;
        }
        if let Err(error) = self.scope_signal.try_send(scopes::ScopeJob {
            token,
            scope,
            reply,
        }) {
            self.contexts_pending.fetch_sub(1, Ordering::AcqRel);
            let (job, failure) = match error {
                TrySendError::Full(job) => (job, Error::Busy),
                TrySendError::Disconnected(job) => (job, Error::Closed),
            };
            let _ = job.reply.send(Err(failure));
        }
    }
    fn prepare(
        &self,
        token: u64,
        context: Context,
        reply: Sender,
        cancellation: Option<Cancellation>,
    ) {
        if cancellation.as_ref().is_some_and(Cancellation::cancelled) || reply.is_closed() {
            return;
        }
        {
            let mut cache = self.registry.lock().unwrap();
            if let Some(model) = cache.find(&context, Instant::now()) {
                let result =
                    cache
                        .bind(token, &model, Instant::now())
                        .map(|_| Response::ContextReady {
                            token,
                            generation: model.snapshot.generation(),
                        });
                let _ = reply.send(result);
                return;
            }
        }
        let hash = context::context_hash(&context);
        let (id, context, flight_cancellation) = {
            let mut flights = self.flights.lock().unwrap();
            flights.prune();
            if flights.waiting >= MAX_CONTEXT_WAITERS {
                let _ = reply.send(Err(Error::Busy));
                return;
            }
            if let Some(flight) = flights.flights.iter_mut().find(|flight| {
                flight.hash == hash
                    && *flight.context == context
                    && !flight.cancellation.cancelled()
            }) {
                flight.waiters.push(ContextWaiter {
                    token,
                    reply,
                    cancellation,
                });
                flights.waiting += 1;
                return;
            }
            if self
                .contexts_pending
                .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |count| {
                    (count < 32).then_some(count + 1)
                })
                .is_err()
            {
                let _ = reply.send(Err(Error::Busy));
                return;
            }
            flights.next = flights.next.saturating_add(1);
            let id = flights.next;
            let context = Arc::new(context);
            let flight_cancellation = Cancellation::default();
            flights.flights.push(ContextFlight {
                id,
                cancellation: flight_cancellation.clone(),
                hash,
                context: Arc::clone(&context),
                waiters: vec![ContextWaiter {
                    token,
                    reply,
                    cancellation,
                }],
            });
            flights.waiting += 1;
            (id, context, flight_cancellation)
        };
        if let Err(error) = self.prep_signal.try_send(ComputeJob::Prepare {
            id,
            context,
            cancellation: flight_cancellation,
        }) {
            self.contexts_pending.fetch_sub(1, Ordering::AcqRel);
            let failure = match error {
                TrySendError::Full(_) => Error::Busy,
                TrySendError::Disconnected(_) => Error::Closed,
            };
            finish_context(&self.registry, &self.flights, id, Err(failure));
        }
    }
}
fn run_service(
    path: &Path,
    mode: Mode,
    receiver: mpsc::Receiver<Pending>,
    ready: Sender,
    queries: QuerySender,
    query_queue: Arc<QueryQueue>,
    optional: Arc<OptionalState>,
) -> Result<(), Error> {
    let opened = (|| {
        let writer = match mode {
            Mode::ReadWrite => History::open(path)?,
            Mode::ReadOnly => History::open_readonly(path)?,
        };
        let local = if mode == Mode::ReadWrite {
            Some(utility::LocalStore::open(path)?)
        } else {
            None
        };
        // data_version values are meaningful only on this same persistent
        // observer, which also reads the corpus: stamp it before the first load.
        let refresh_history = History::open_readonly(path)?;
        let before = CatalogStamp::read(&refresh_history, now())?;
        let corpus = refresh_history.corpus(before.second)?;
        let lane = Lane::open(path, &corpus)?;
        let initial_stamp =
            CatalogStamp::stable(before, CatalogStamp::read(&refresh_history, now())?);
        let prep_read = flazsh_history::Lean::open_readonly(path)?;
        Ok::<_, Error>((
            writer,
            local,
            lane,
            refresh_history,
            corpus,
            prep_read,
            initial_stamp,
        ))
    })();
    let (mut writer, mut local, mut lane, refresh_history, corpus, prep_read, initial_stamp) =
        match opened {
            Ok(value) => value,
            Err(error) => {
                let _ = ready.send(Err(error));
                return Ok(());
            }
        };
    let published = Arc::new(Mutex::new(Arc::new(Generation {
        number: lane.generation,
        index: Arc::clone(&lane.index),
        catalog: Arc::clone(&lane.catalog),
    })));
    let (signal, refresh_queue) = mpsc::sync_channel::<ComputeJob>(33);
    let (prep_signal, prep_queue) = mpsc::sync_channel::<ComputeJob>(33);
    let waiters: Arc<Mutex<Vec<Sender>>> = Arc::new(Mutex::new(Vec::new()));
    let registry = Arc::clone(&optional.registry);
    let flights = optional.flights.clone();
    let contexts_pending = Arc::new(AtomicUsize::new(0));
    let scope_cache = Arc::new(Mutex::new(scopes::ScopeCache::new()));
    let scope_signal = scopes::spawn_worker(
        path.to_path_buf(),
        Arc::clone(&scope_cache),
        {
            let published = Arc::clone(&published);
            move || Arc::clone(&published.lock().unwrap().index)
        },
        Arc::clone(&contexts_pending),
    )?;
    let refresh = RefreshControl {
        signal,
        prep_signal,
        scope_signal,
        waiters: Arc::clone(&waiters),
        pending: Arc::new(AtomicBool::new(false)),
        work: Arc::new(AtomicU8::new(0)),
        contexts_pending: Arc::clone(&contexts_pending),
        registry: Arc::clone(&registry),
        flights: Arc::clone(&flights),
    };
    let compute_pending = Arc::clone(&refresh.pending);
    let refresh_work = Arc::clone(&refresh.work);
    let contexts_pending = Arc::clone(&refresh.contexts_pending);
    let publication = Arc::clone(&published);
    let refresh_registry = Arc::clone(&registry);
    let compute_optional = optional.clone();
    let prep_registry = Arc::clone(&refresh_registry);
    let prep_flights = Arc::clone(&flights);
    let prep_publication = Arc::clone(&publication);
    let prep_optional = compute_optional.clone();
    let prep_pending = Arc::clone(&contexts_pending);
    std::thread::Builder::new()
        .name("flazsh-context-prep".into())
        .spawn(move || {
            let refresh_read = prep_read;
            let flights = prep_flights;
            let refresh_registry = prep_registry;
            let publication = prep_publication;
            let compute_optional = prep_optional;
            let contexts_pending = prep_pending;
            let mut context_version = 1u64;
            for job in prep_queue {
                match job {
                    ComputeJob::Prepare {
                        id,
                        context,
                        cancellation,
                    } => {
                        #[cfg(test)]
                        if let Some(pause) = compute_optional.context_pause.lock().unwrap().take() {
                            pause.wait();
                        }
                        flights.lock().unwrap().prune();
                        let alive = || !cancellation.cancelled();
                        if !alive() {
                            contexts_pending.fetch_sub(1, Ordering::AcqRel);
                            compute_optional
                                .contexts_cancelled
                                .fetch_add(1, Ordering::AcqRel);
                            finish_context(&refresh_registry, &flights, id, Err(Error::Cancelled));
                            continue;
                        }
                        compute_optional
                            .contexts_started
                            .fetch_add(1, Ordering::AcqRel);
                        let generation = Arc::clone(&publication.lock().unwrap());
                        let prep_started = Instant::now();
                        let result = (|| {
                            cancellation.check()?;
                            if let Some(model) = refresh_registry
                                .lock()
                                .unwrap()
                                .find(&context, Instant::now())
                            {
                                if model.catalog_generation == generation.number {
                                    return Ok(model);
                                }
                            }
                            context_version = context_version.saturating_add(1);
                            let snapshot = Arc::new(generation.catalog.prepare(
                                context_version,
                                &context::evidence_cancellable(&refresh_read, &context, || {
                                    !alive()
                                })?,
                            ));
                            if !alive() {
                                return Err(Error::Cancelled);
                            }
                            refresh_registry.lock().unwrap().install(
                                context,
                                snapshot,
                                generation.number,
                                Instant::now(),
                            )
                        })();
                        if matches!(result, Err(Error::Cancelled)) {
                            compute_optional
                                .contexts_cancelled
                                .fetch_add(1, Ordering::AcqRel);
                        } else if result.is_ok() {
                            compute_optional.record_prep(prep_started);
                        }
                        contexts_pending.fetch_sub(1, Ordering::AcqRel);
                        finish_context(&refresh_registry, &flights, id, result);
                    }
                    ComputeJob::Refresh => {}
                }
            }
        })
        .map_err(|error| Error::Storage(error.to_string()))?;
    std::thread::Builder::new()
        .name("flazsh-history-refresh".into())
        .spawn(move || {
            let mut number = 1u64;
            let mut catalog_stamp = initial_stamp;
            let mut corpus = corpus;
            // A failed load or advance may leave the corpus partly applied.
            let mut reload = false;
            for job in refresh_queue {
                match job {
                    // Preparations are routed to the context lane, never here.
                    ComputeJob::Prepare { .. } => {}
                    ComputeJob::Refresh => {
                        compute_pending.store(false, Ordering::Release);
                        let waiting = std::mem::take(&mut *waiters.lock().unwrap());
                        let work = refresh_work.swap(0, Ordering::AcqRel);
                        let refresh_started = Instant::now();
                        let result = (|| {
                            let before = CatalogStamp::read(&refresh_history, now())?;
                            let force = reload || work & RefreshPolicy::Force as u8 != 0;
                            if !force
                                && (work & RefreshPolicy::IfChanged as u8 == 0
                                    || catalog_stamp.map(|stamp| stamp.version)
                                        == Some(before.version))
                            {
                                return Ok(());
                            }
                            // Failure or concurrent writes must never grant
                            // freshness credit to an unverified snapshot.
                            catalog_stamp = None;
                            // Force reloads in full; a change folds in only the appended
                            // rows (deletions fall back to a full reload inside `advance`).
                            reload = true;
                            let changed = if force {
                                corpus = refresh_history.corpus(before.second)?;
                                true
                            } else {
                                refresh_history.advance(&mut corpus, before.second)?
                            };
                            reload = false;
                            let after = CatalogStamp::read(&refresh_history, now())?;
                            if !changed {
                                catalog_stamp = CatalogStamp::stable(before, after);
                                return Ok(());
                            }
                            number = number.saturating_add(1);
                            let index = Arc::new(Index::from_usage(number, corpus.usage()));
                            let catalog =
                                Catalog::new(number, corpus.scored_at(), corpus.usage().to_vec());
                            let previous = std::mem::replace(
                                &mut *publication.lock().unwrap(),
                                Arc::new(Generation {
                                    number,
                                    index,
                                    catalog: Arc::clone(&catalog),
                                }),
                            );
                            drop(previous);
                            // Never re-prepare cached contexts here: that cost scaled with open
                            // shells and starved CONTEXT. Overlays only move onto the new catalog
                            // (no SQL) so old catalogs are freed; the next CONTEXT re-prepares.
                            refresh_registry
                                .lock()
                                .unwrap()
                                .advance_generation(number, &catalog);
                            memory::release_free_pages();
                            catalog_stamp = CatalogStamp::stable(before, after);
                            Ok::<_, Error>(())
                        })();
                        if result.is_ok() {
                            compute_optional.record_refresh(refresh_started);
                        }
                        for waiter in waiting {
                            let result = match &result {
                                Ok(()) => Ok(Response::Ready),
                                Err(error) => Err(Error::Storage(error.to_string())),
                            };
                            let _ = waiter.send(result);
                        }
                    }
                }
            }
        })
        .map_err(|error| Error::Storage(error.to_string()))?;
    let query_optional = optional.clone();
    std::thread::Builder::new()
        .name("flazsh-history-query".into())
        .spawn(move || {
            while let Some(pending) = query_queue.pop() {
                #[cfg(test)]
                if pending.cancellation.is_some() {
                    if let Some(pause) = query_optional.query_pause.lock().unwrap().take() {
                        pause.wait();
                    }
                }
                if pending
                    .cancellation
                    .as_ref()
                    .is_some_and(|token| token.check().is_err())
                {
                    query_queue.skipped.fetch_add(1, Ordering::AcqRel);
                    continue;
                }
                if pending.cancellation.is_some() {
                    query_queue.started.fetch_add(1, Ordering::AcqRel);
                }
                let latest = Arc::clone(&published.lock().unwrap());
                if latest.number != lane.generation {
                    lane.generation = latest.number;
                    lane.index = Arc::clone(&latest.index);
                    lane.catalog = Arc::clone(&latest.catalog);
                    // Context generation 0 marks a global-only answer (no or evicted context).
                    lane.global = lane.catalog.prepare(0, &[]);
                    // The lane held the last reference to the previous index.
                    memory::release_free_pages();
                }
                let result = match pending.request {
                    Request::SearchScopedOpen {
                        scope_token,
                        query,
                        limit,
                    } => {
                        let index = scope_cache.lock().unwrap().index(scope_token, &lane.index);
                        index
                            .ok_or(Error::Invalid("unknown search scope"))
                            .and_then(|index| lane.search_open(index, query, limit))
                    }
                    Request::Suggest {
                        context: None,
                        prefix,
                    } => Ok(Response::Suggestion(
                        lane.global
                            .suggest_cancellable(&prefix, || {
                                pending
                                    .cancellation
                                    .as_ref()
                                    .is_some_and(Cancellation::cancelled)
                            })
                            .filter(|suggestion| suggestion.confident(&prefix)),
                    )),
                    Request::Suggest {
                        context: Some(token),
                        prefix,
                    } => {
                        // EDIT is total: an unbound or evicted context answers
                        // from the global snapshot instead of erroring, so ghost
                        // text never dies for the rest of the line.
                        let snapshot = registry.lock().unwrap().snapshot(token, Instant::now());
                        let cancelled = || {
                            pending
                                .cancellation
                                .as_ref()
                                .is_some_and(Cancellation::cancelled)
                        };
                        Ok(Response::Suggestion(
                            match snapshot {
                                Some(snapshot) => snapshot.suggest_cancellable(&prefix, cancelled),
                                None => {
                                    query_optional
                                        .edits_global_fallback
                                        .fetch_add(1, Ordering::AcqRel);
                                    lane.global.suggest_cancellable(&prefix, cancelled)
                                }
                            }
                            .filter(|suggestion| suggestion.confident(&prefix)),
                        ))
                    }
                    request => lane.handle(request),
                };
                if pending
                    .cancellation
                    .as_ref()
                    .is_some_and(Cancellation::cancelled)
                {
                    query_queue.skipped.fetch_add(1, Ordering::AcqRel);
                    continue;
                }
                let _ = pending.reply.send(result);
            }
        })
        .map_err(|error| Error::Storage(error.to_string()))?;
    let _ = ready.send(Ok(Response::Ready));
    let mut deferred = None;
    loop {
        let pending = match deferred.take() {
            Some(pending) => pending,
            None => match receiver.recv() {
                Ok(pending) => pending,
                Err(_) => break,
            },
        };
        if pending.cancelled() {
            optional.contexts_cancelled.fetch_add(1, Ordering::AcqRel);
            continue;
        }
        if matches!(
            pending.request,
            Request::Commit(_) | Request::RecordUtility { .. }
        ) {
            let batch = queued_writes(pending, &receiver, &mut deferred);
            if matches!(batch[0].request, Request::Commit(_)) {
                if commit_queued(&mut writer, mode, batch) {
                    refresh.request(None, RefreshPolicy::IfChanged);
                }
            } else {
                utility_queued(local.as_mut(), batch);
            }
            continue;
        }
        match pending.request {
            Request::RecordGap(gap) => {
                let result = if mode == Mode::ReadOnly {
                    Err(Error::ReadOnly)
                } else {
                    writer
                        .record_gap(&gap)
                        .map(Response::GapRecorded)
                        .map_err(Error::from)
                };
                let _ = pending.reply.send(result);
            }
            Request::Resume { session } if mode == Mode::ReadWrite => {
                let result = writer
                    .watermark(&session)
                    .map(|sequence| Response::Resumed(Watermark { session, sequence }))
                    .map_err(Error::from);
                let _ = pending.reply.send(result);
            }
            Request::Visit {
                directory,
                timestamp_ms,
            } => {
                let result = if mode == Mode::ReadOnly {
                    Err(Error::ReadOnly)
                } else {
                    writer
                        .visit(&directory, timestamp_ms)
                        .map(|_| Response::Ready)
                        .map_err(Error::from)
                };
                let _ = pending.reply.send(result);
            }
            Request::PrepareSearchScope { token, scope } => {
                refresh.prepare_scope(token, scope, pending.reply)
            }
            Request::PrepareContext { token, directory } => refresh.prepare(
                token,
                Context::directory(directory),
                pending.reply,
                pending.cancellation,
            ),
            Request::PrepareContextRich { token, context } => {
                let label = match &local {
                    Some(store) => store.label(&context),
                    None => Ok(false),
                };
                match label {
                    Ok(changed) => {
                        if changed {
                            refresh.registry.lock().unwrap().invalidate();
                        }
                        refresh.prepare(token, context, pending.reply, pending.cancellation)
                    }
                    Err(error) => {
                        let _ = pending.reply.send(Err(error));
                    }
                }
            }
            Request::Refresh => refresh.request(Some(pending.reply), RefreshPolicy::Force),
            Request::RefreshIfChanged => {
                refresh.request(Some(pending.reply), RefreshPolicy::IfChanged)
            }
            request => {
                if let Err(error) = queries.try_send(Pending {
                    request,
                    reply: pending.reply,
                    permit: pending.permit,
                    cancellation: pending.cancellation,
                }) {
                    match *error {
                        TrySendError::Full(pending) => {
                            let _ = pending.reply.send(Err(Error::Busy));
                        }
                        TrySendError::Disconnected(pending) => {
                            let _ = pending.reply.send(Err(Error::Closed));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
fn validate(request: &Request) -> Result<usize, Error> {
    let size = match request {
        Request::RecordGap(gap) => {
            gap.validate()?;
            gap.session.len() + 32
        }
        Request::Commit(events) => {
            if events.len() > 128 {
                return Err(Error::Invalid("at most 128 events"));
            }
            events
                .iter()
                .try_fold(0usize, |size, event| {
                    let bytes = match &event.kind {
                        flazsh_history::EventKind::Begin {
                            command,
                            host,
                            directory,
                            ..
                        } => command
                            .len()
                            .checked_add(host.len())?
                            .checked_add(directory.len())?,
                        _ => 32,
                    };
                    size.checked_add(event.session.len())?
                        .checked_add(bytes)?
                        .checked_add(40)
                })
                .ok_or(Error::Invalid("payload overflow"))?
        }
        Request::Resume { session } => {
            if session.is_empty() || session.len() > 128 {
                return Err(Error::Invalid("session size"));
            }
            session.len()
        }
        Request::PrepareContext { directory, .. } => {
            if directory.len() > 4096 {
                return Err(Error::Invalid("directory size"));
            }
            directory.len()
        }
        Request::PrepareContextRich { context, .. } => context.validate()?,
        Request::RecordUtility {
            session,
            event_id,
            event,
        } => {
            utility::validate(session, *event_id, event)?;
            256
        }
        Request::Visit { directory, .. } => directory.len(),
        Request::Suggest { prefix, .. } => {
            if prefix.len() > 512 {
                return Err(Error::Invalid("prefix size"));
            }
            prefix.len()
        }
        // Read-op query bounds as typed errors. COMPLETION ranks a UTF-8
        // catalog, so its prefix must be UTF-8; RECENT matches raw bytes (a
        // truncated multi-byte prefix is legitimate), but NUL is refused in both,
        // as VISIT refuses it in directories.
        Request::Completion { prefix, .. } => {
            if prefix.len() > 512 {
                return Err(Error::Invalid("prefix size"));
            }
            if prefix.contains(&0) {
                return Err(Error::Invalid("completion prefix contains NUL"));
            }
            if std::str::from_utf8(prefix).is_err() {
                return Err(Error::Invalid("completion prefix must be UTF-8"));
            }
            prefix.len()
        }
        Request::Recent { prefix, .. } => {
            if prefix.len() > 512 {
                return Err(Error::Invalid("prefix size"));
            }
            if prefix.contains(&0) {
                return Err(Error::Invalid("recent prefix contains NUL"));
            }
            prefix.len()
        }
        Request::PrepareSearchScope { scope, .. } => scope.validate()?,
        Request::SearchOpen { query, .. }
        | Request::SearchScopedOpen { query, .. }
        | Request::Jump { query, .. } => query.len(),
        Request::Occurrences { command, .. } => command.len(),
        _ => 0,
    };
    if size > MAX_INPUT {
        return Err(Error::Invalid("payload exceeds 64 KiB"));
    }
    Ok(size)
}
struct Frozen {
    index: Arc<Index>,
    query: Vec<u8>,
    cursor: Option<Cursor>,
    checkpoints: Vec<(Cursor, usize)>,
    position: usize,
}
struct Lane {
    history: History,
    generation: u64,
    index: Arc<Index>,
    catalog: Arc<Catalog>,
    global: ContextSnapshot,
    searches: HashMap<u64, Frozen>,
    next_search: u64,
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .min(i64::MAX as u64) as i64
}
impl Lane {
    fn open(path: &Path, corpus: &flazsh_history::Corpus) -> Result<Self, Error> {
        let history = History::open_readonly(path)?;
        let index = Arc::new(Index::from_usage(1, corpus.usage()));
        let catalog = Catalog::new(1, corpus.scored_at(), corpus.usage().to_vec());
        let global = catalog.prepare(0, &[]);
        Ok(Self {
            history,
            generation: 1,
            index,
            catalog,
            global,
            searches: HashMap::new(),
            next_search: 1,
        })
    }
    fn handle(&mut self, request: Request) -> Result<Response, Error> {
        match request {
            Request::Commit(_) | Request::RecordGap(_) | Request::Visit { .. } => {
                Err(Error::ReadOnly)
            }
            Request::Resume { session } => {
                let exists: bool = self.history.connection().query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='flazsh_sessions')",
                    [],
                    |row| row.get(0),
                )?;
                let sequence = if exists {
                    self.history.watermark(&session)?
                } else {
                    0
                };
                Ok(Response::Resumed(Watermark { session, sequence }))
            }
            Request::Refresh | Request::RefreshIfChanged => {
                Err(Error::Invalid("refresh must use background worker"))
            }
            Request::PrepareContext { .. }
            | Request::PrepareContextRich { .. }
            | Request::RecordUtility { .. } => {
                Err(Error::Invalid("request requires background worker"))
            }
            Request::Metrics => Ok(Response::Metrics(utility::metrics(
                self.history.connection(),
            )?)),
            Request::Suggest {
                context: None,
                prefix,
            } => Ok(Response::Suggestion(
                self.global
                    .suggest(&prefix)
                    .filter(|suggestion| suggestion.confident(&prefix)),
            )),
            Request::Suggest {
                context: Some(_), ..
            } => Err(Error::Invalid("context must use prepared snapshot")),
            Request::PrepareSearchScope { .. } | Request::SearchScopedOpen { .. } => Err(
                Error::Invalid("scope requires prepared background snapshot"),
            ),
            Request::SearchOpen { query, limit } => {
                self.search_open(Arc::clone(&self.index), query, limit)
            }
            Request::SearchPage { token, limit } => self.search_page(token, limit, false),
            Request::SearchPrevious { token, limit } => self.search_page(token, limit, true),
            Request::SearchClose { token } => {
                self.searches.remove(&token);
                Ok(Response::Ready)
            }
            Request::Completion { prefix, limit } => {
                Ok(Response::Completion(self.global.complete(&prefix, limit)))
            }
            Request::Recent { prefix, limit } => {
                Ok(Response::Completion(self.global.recent(&prefix, limit)))
            }
            Request::Jump { query, now } => {
                let directories = self.directories()?;
                Ok(Response::Jump(
                    search::jump(&directories, &query, now, |path| {
                        use std::os::unix::ffi::OsStrExt;
                        std::path::Path::new(std::ffi::OsStr::from_bytes(path)).is_dir()
                    })
                    .map(Vec::from),
                ))
            }
            Request::Occurrences {
                command,
                offset,
                limit,
            } => self.detail(&command, offset, limit),
            Request::Detail { history_id } => self.detail_id(history_id),
        }
    }
    fn search_open(
        &mut self,
        index: Arc<Index>,
        query: Vec<u8>,
        limit: usize,
    ) -> Result<Response, Error> {
        if self.searches.len() >= MAX_SEARCHES {
            return Err(Error::Busy);
        }
        let token = self.next_search;
        self.next_search = self
            .next_search
            .checked_add(1)
            .ok_or(Error::Invalid("search token exhausted"))?;
        let limit = limit.clamp(1, 20);
        let page = index.search(&query, Cursor::default(), limit);
        self.searches.insert(
            token,
            Frozen {
                index,
                query,
                cursor: page.next,
                checkpoints: vec![(Cursor::default(), limit)],
                position: 0,
            },
        );
        Ok(Response::Search { token, page })
    }
    fn search_page(&mut self, token: u64, limit: usize, previous: bool) -> Result<Response, Error> {
        let frozen = self
            .searches
            .get_mut(&token)
            .ok_or(Error::Invalid("unknown search"))?;
        if previous {
            frozen.position = frozen.position.saturating_sub(1);
        } else if frozen.position + 1 < frozen.checkpoints.len() {
            frozen.position += 1;
        } else if let Some(cursor) = frozen.cursor {
            frozen.checkpoints.push((cursor, limit.clamp(1, 20)));
            frozen.position += 1;
        } else {
            return Ok(Response::Search {
                token,
                page: Page {
                    generation: frozen.index.generation(),
                    commands: vec![],
                    next: None,
                },
            });
        }
        let (cursor, limit) = frozen.checkpoints[frozen.position];
        let page = frozen.index.search(&frozen.query, cursor, limit);
        frozen.cursor = page.next;
        Ok(Response::Search { token, page })
    }
    fn directories(&self) -> Result<Vec<Directory>, Error> {
        // Derive from legacy history too: read-only shadow must work before any
        // flazsh-specific migrations, including the visits table, exist.
        let mut statement = self.history.connection().prepare("SELECT p.dir,COUNT(*),MAX(h.start_time) FROM history h JOIN places p ON p.id=h.place_id GROUP BY p.dir")?;
        let mut values = statement
            .query_map([], |row| {
                Ok(Directory {
                    path: row.get_ref(0)?.as_bytes()?.to_vec(),
                    visits: row.get::<_, i64>(1)?.max(0) as u64,
                    last_seen: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_visits: bool = self.history.connection().query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='flazsh_visits')", [], |row| row.get(0))?;
        if has_visits {
            for visit in self.history.directories()? {
                if let Some(existing) = values.iter_mut().find(|old| old.path == visit.path) {
                    existing.visits = existing.visits.saturating_add(visit.visits);
                    existing.last_seen = existing.last_seen.max(visit.last_seen);
                } else {
                    values.push(visit);
                }
            }
        }
        Ok(values)
    }
    fn detail_id(&self, history_id: i64) -> Result<Response, Error> {
        let mut statement = self.history.connection().prepare("SELECT h.id,c.argv,p.host,p.dir,h.session,h.start_time,h.duration,h.exit_status FROM history h JOIN commands c ON c.id=h.command_id LEFT JOIN places p ON p.id=h.place_id WHERE h.id=?1")?;
        let rows = statement
            .query_map([history_id], occurrence)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Response::Detail(rows))
    }
    fn detail(&self, command: &[u8], offset: u32, limit: usize) -> Result<Response, Error> {
        let mut statement = self.history.connection().prepare("SELECT h.id,c.argv,p.host,p.dir,h.session,h.start_time,h.duration,h.exit_status FROM history h JOIN commands c ON c.id=h.command_id LEFT JOIN places p ON p.id=h.place_id WHERE c.argv=CAST(?1 AS TEXT) ORDER BY h.start_time DESC,h.id DESC LIMIT ?2 OFFSET ?3")?;
        let rows = statement
            .query_map(params![command, limit.min(100) as i64, offset], occurrence)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Response::Detail(rows))
    }
}

fn occurrence(row: &rusqlite::Row<'_>) -> rusqlite::Result<Occurrence> {
    Ok(Occurrence {
        id: row.get(0)?,
        command: row.get_ref(1)?.as_bytes()?.to_vec(),
        host: row.get_ref(2)?.as_bytes().unwrap_or_default().to_vec(),
        directory: row.get_ref(3)?.as_bytes().unwrap_or_default().to_vec(),
        session: row.get(4)?,
        started: row.get(5)?,
        duration: row.get(6)?,
        exit_status: row.get(7)?,
    })
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn observer_stamp_requires_stability_across_snapshot_and_exact_aging_second() {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!(
            "catalog-stamp-{}-{}.sqlite",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut writer = History::open(&path).unwrap();
        let observer = History::open_readonly(&path).unwrap();
        let before = CatalogStamp::read(&observer, 1000).unwrap();
        let stale_snapshot = writer.commands().unwrap();
        writer.commit(&[event("changed-during-load", 1)]).unwrap();
        let after = CatalogStamp::read(&observer, 1000).unwrap();
        assert!(stale_snapshot.is_empty());
        assert_ne!(before.version, after.version);
        assert_eq!(
            CatalogStamp::stable(before, after),
            None,
            "a concurrent commit cannot make an old snapshot fresh"
        );
        let fresh_snapshot = writer.commands().unwrap();
        let stable = CatalogStamp::read(&observer, 1000).unwrap();
        assert_eq!(fresh_snapshot.len(), 1);
        assert_eq!(CatalogStamp::stable(after, stable), Some(stable));
        assert_eq!(
            CatalogStamp::stable(
                stable,
                CatalogStamp {
                    second: 1001,
                    ..stable
                }
            ),
            Some(stable),
            "the clock second alone must not trigger a rebuild"
        );
    }
    fn event(session: &str, sequence: u64) -> Event {
        Event {
            session: session.into(),
            sequence,
            kind: flazsh_history::EventKind::Begin {
                command: format!("{session}-{sequence}").into_bytes(),
                host: b"fixture".to_vec(),
                directory: b"/fixture".to_vec(),
                started: 1,
            },
        }
    }
    fn pending(request: Request, queued: &Arc<AtomicUsize>) -> (Pending, Reply) {
        let bytes = validate(&request).unwrap() + std::mem::size_of::<Pending>();
        queued.fetch_add(bytes, Ordering::AcqRel);
        let (reply, receive) = oneshot::channel();
        (
            Pending {
                request,
                reply,
                cancellation: None,
                permit: QueuePermit {
                    bytes,
                    queued: Arc::clone(queued),
                },
            },
            receive,
        )
    }
    #[test]
    fn queued_commit_batch_has_no_wait_and_preserves_noncommit_fifo_barrier() {
        let queued = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = mpsc::sync_channel(4);
        let mut deferred = None;
        let (first, _) = pending(Request::Commit(vec![event("a", 1)]), &queued);
        assert_eq!(queued_writes(first, &receiver, &mut deferred).len(), 1);
        assert!(deferred.is_none());
        let (first, _) = pending(Request::Commit(vec![event("a", 1)]), &queued);
        for request in [
            Request::Commit(vec![event("b", 1)]),
            Request::Resume {
                session: "a".into(),
            },
            Request::Commit(vec![event("c", 1)]),
        ] {
            sender.send(pending(request, &queued).0).unwrap();
        }
        let batch = queued_writes(first, &receiver, &mut deferred);
        assert_eq!(batch.len(), 2);
        assert!(matches!(
            deferred.as_ref().unwrap().request,
            Request::Resume { .. }
        ));
        assert!(matches!(
            receiver.try_recv().unwrap().request,
            Request::Commit(_)
        ));
        drop(batch);
        drop(deferred);
        assert_eq!(queued.load(Ordering::Acquire), 0);
    }
    #[test]
    fn queued_write_batches_do_not_mix_history_with_counts_and_readonly_counts_are_not_acked() {
        let queued = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = mpsc::sync_channel(4);
        let mut deferred = None;
        let request = || Request::RecordUtility {
            session: "a".into(),
            event_id: 1,
            event: UtilityEvent::EligibleCommand,
        };
        let (first, _) = pending(request(), &queued);
        sender
            .send(pending(Request::Commit(vec![event("a", 1)]), &queued).0)
            .unwrap();
        sender.send(pending(request(), &queued).0).unwrap();
        assert_eq!(queued_writes(first, &receiver, &mut deferred).len(), 1);
        assert!(matches!(
            deferred.as_ref().unwrap().request,
            Request::Commit(_)
        ));
        drop(deferred.take());
        drop(receiver.try_recv().unwrap());
        let (first, _) = pending(Request::Commit(vec![event("a", 1)]), &queued);
        sender.send(pending(request(), &queued).0).unwrap();
        assert_eq!(queued_writes(first, &receiver, &mut deferred).len(), 1);
        assert!(matches!(
            deferred.as_ref().unwrap().request,
            Request::RecordUtility { .. }
        ));
        drop(deferred.take());
        let (request, reply) = pending(request(), &queued);
        utility_queued(None, vec![request]);
        assert!(matches!(
            reply.blocking_recv().unwrap(),
            Err(Error::ReadOnly)
        ));
        assert_eq!(queued.load(Ordering::Acquire), 0);
    }
    #[test]
    fn queued_commit_batch_respects_event_and_payload_bounds_without_dropping_next_request() {
        let queued = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = mpsc::sync_channel(2);
        let mut deferred = None;
        let (first, _) = pending(
            Request::Commit((1..=64).map(|n| event("a", n)).collect()),
            &queued,
        );
        sender
            .send(
                pending(
                    Request::Commit((1..=65).map(|n| event("b", n)).collect()),
                    &queued,
                )
                .0,
            )
            .unwrap();
        assert_eq!(queued_writes(first, &receiver, &mut deferred).len(), 1);
        assert!(
            matches!(&deferred.as_ref().unwrap().request,Request::Commit(events) if events.len()==65)
        );
        drop(deferred.take());
        let mut large = event("large", 1);
        if let flazsh_history::EventKind::Begin { command, .. } = &mut large.kind {
            *command = vec![b'x'; 40000];
        }
        let (first, _) = pending(Request::Commit(vec![large.clone()]), &queued);
        sender
            .send(pending(Request::Commit(vec![large]), &queued).0)
            .unwrap();
        assert_eq!(queued_writes(first, &receiver, &mut deferred).len(), 1);
        assert!(deferred.is_some());
        drop(deferred);
        assert_eq!(queued.load(Ordering::Acquire), 0);
    }
    #[test]
    fn combined_commit_scopes_receipts_and_refunds_every_callers_permit() {
        let mut writer = History::open(":memory:").unwrap();
        let queued = Arc::new(AtomicUsize::new(0));
        let mut batch = Vec::new();
        let mut replies = Vec::new();
        for item in [event("a", 1), event("b", 1), event("a", 2)] {
            let (request, reply) = pending(Request::Commit(vec![item]), &queued);
            batch.push(request);
            replies.push(reply);
        }
        assert!(commit_queued(&mut writer, Mode::ReadWrite, batch));
        for (reply, (session, sequence)) in replies.into_iter().zip([("a", 2), ("b", 1), ("a", 2)])
        {
            let Response::Durable(marks) = reply.blocking_recv().unwrap().unwrap() else {
                panic!("missing durable receipt")
            };
            assert_eq!(
                marks,
                vec![Watermark {
                    session: session.into(),
                    sequence
                }]
            );
        }
        assert_eq!(queued.load(Ordering::Acquire), 0);
    }
    #[test]
    fn failed_combined_transaction_isolates_original_requests_and_readonly_never_acks() {
        let mut writer = History::open(":memory:").unwrap();
        writer.commit(&[event("existing", 1)]).unwrap();
        let mut conflict = event("existing", 1);
        if let flazsh_history::EventKind::Begin { command, .. } = &mut conflict.kind {
            command.push(b'x');
        }
        let end = Event {
            session: "valid".into(),
            sequence: 2,
            kind: flazsh_history::EventKind::End {
                begin_sequence: 1,
                exit_status: 7,
                finished: 1000,
            },
        };
        let queued = Arc::new(AtomicUsize::new(0));
        let mut batch = Vec::new();
        let mut replies = Vec::new();
        for item in [event("valid", 1), conflict, end] {
            let (request, reply) = pending(Request::Commit(vec![item]), &queued);
            batch.push(request);
            replies.push(reply);
        }
        assert!(commit_queued(&mut writer, Mode::ReadWrite, batch));
        let results: Vec<_> = replies
            .into_iter()
            .map(|reply| reply.blocking_recv().unwrap())
            .collect();
        assert!(results[0].is_ok());
        assert!(results[1].is_err());
        assert!(results[2].is_ok());
        assert_eq!(writer.watermark("valid").unwrap(), 2);
        assert_eq!(
            writer.commands().unwrap().len(),
            2,
            "failed combined writes must roll back before isolated retries"
        );
        let (request, reply) = pending(Request::Commit(vec![event("readonly", 1)]), &queued);
        assert!(!commit_queued(&mut writer, Mode::ReadOnly, vec![request]));
        assert!(matches!(
            reply.blocking_recv().unwrap(),
            Err(Error::ReadOnly)
        ));
        assert_eq!(writer.watermark("readonly").unwrap(), 0);
        assert_eq!(queued.load(Ordering::Acquire), 0);
    }
    #[test]
    fn suggestion_admission_bypasses_full_writer_queue_and_refunds_same_byte_budget() {
        let (sender, writes) = mpsc::sync_channel(1);
        let (suggestions, reads) = QuerySender::new(1);
        let queued = Arc::new(AtomicUsize::new(0));
        let service = Service {
            sender,
            suggestions,
            optional: Default::default(),
            queued: Arc::clone(&queued),
        };
        let _write = service.try_request(Request::Refresh).unwrap();
        assert!(matches!(
            service.try_request(Request::Refresh),
            Err(Error::Busy)
        ));
        let write_bytes = queued.load(Ordering::Acquire);
        let _read = service
            .try_request(Request::Suggest {
                context: None,
                prefix: b"cl".to_vec(),
            })
            .unwrap();
        assert!(queued.load(Ordering::Acquire) > write_bytes);
        let pending = reads.try_recv().unwrap();
        assert!(matches!(pending.request, Request::Suggest { .. }));
        drop(pending);
        assert_eq!(queued.load(Ordering::Acquire), write_bytes);
        assert!(matches!(
            writes.try_recv().unwrap().request,
            Request::Refresh
        ));
        assert_eq!(queued.load(Ordering::Acquire), 0);
    }
    #[test]
    fn full_queue_returns_busy_without_a_worker_or_wait() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        let service = Service {
            suggestions: QuerySender::new(1).0,
            optional: Default::default(),
            sender,
            queued: Arc::new(AtomicUsize::new(0)),
        };
        let _first = service.try_request(Request::Refresh).unwrap();
        assert!(matches!(
            service.try_request(Request::Refresh),
            Err(Error::Busy)
        ));
    }
    #[test]
    fn byte_quota_is_bounded_and_released_on_full_or_closed_channels() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let queued = Arc::new(AtomicUsize::new(0));
        let service = Service {
            suggestions: QuerySender::new(1).0,
            optional: Default::default(),
            sender,
            queued: Arc::clone(&queued),
        };
        let _first = service.try_request(Request::Refresh).unwrap();
        let occupied = queued.load(Ordering::Acquire);
        assert!(occupied > 0);
        assert!(matches!(
            service.try_request(Request::Refresh),
            Err(Error::Busy)
        ));
        assert_eq!(queued.load(Ordering::Acquire), occupied);
        drop(receiver);
        assert_eq!(queued.load(Ordering::Acquire), 0);
        assert!(matches!(
            service.try_request(Request::Refresh),
            Err(Error::Closed)
        ));
        assert_eq!(queued.load(Ordering::Acquire), 0);
        queued.store(MAX_QUEUED_BYTES, Ordering::Release);
        assert!(matches!(
            service.try_request(Request::Refresh),
            Err(Error::Busy)
        ));
        assert_eq!(queued.load(Ordering::Acquire), MAX_QUEUED_BYTES);
    }
    fn preparation_control() -> (RefreshControl, mpsc::Receiver<ComputeJob>) {
        let (signal, receiver) = mpsc::sync_channel(33);
        let (scope_signal, _scopes) = mpsc::sync_channel(33);
        (
            RefreshControl {
                prep_signal: signal.clone(),
                signal,
                scope_signal,
                waiters: Arc::new(Mutex::new(vec![])),
                pending: Arc::new(AtomicBool::new(false)),
                work: Arc::new(AtomicU8::new(0)),
                contexts_pending: Arc::new(AtomicUsize::new(0)),
                registry: Arc::new(Mutex::new(ContextCache::new())),
                flights: Arc::new(Mutex::new(ContextFlights::default())),
            },
            receiver,
        )
    }
    #[test]
    fn refresh_coalescing_preserves_force_independent_of_watch_checks() {
        let (control, receiver) = preparation_control();
        control.request(None, RefreshPolicy::IfChanged);
        control.request(None, RefreshPolicy::Force);
        assert!(matches!(receiver.try_recv().unwrap(), ComputeJob::Refresh));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        let work = control.work.load(Ordering::Acquire);
        for policy in [RefreshPolicy::Force, RefreshPolicy::IfChanged] {
            assert_ne!(work & policy as u8, 0);
        }
    }
    #[test]
    fn identical_waiters_are_bounded_and_share_one_background_job() {
        let (control, receiver) = preparation_control();
        let mut replies = Vec::new();
        for token in 0..1024 {
            let (reply, receive) = oneshot::channel();
            control.prepare(token, Context::directory(b"/same".to_vec()), reply, None);
            replies.push(receive);
        }
        assert_eq!(control.contexts_pending.load(Ordering::Acquire), 1);
        assert_eq!(control.flights.lock().unwrap().waiting, 1024);
        let ComputeJob::Prepare { id, context, .. } = receiver.try_recv().unwrap() else {
            panic!()
        };
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        let (reply, receive) = oneshot::channel();
        control.prepare(1025, Context::directory(b"/same".to_vec()), reply, None);
        assert!(matches!(receive.blocking_recv().unwrap(), Err(Error::Busy)));
        let snapshot = Arc::new(Catalog::new(1, 0, vec![]).prepare(8, &[]));
        let model = control
            .registry
            .lock()
            .unwrap()
            .install(context, snapshot, 1, Instant::now())
            .unwrap();
        finish_context(&control.registry, &control.flights, id, Ok(model));
        for receive in replies {
            assert!(matches!(
                receive.blocking_recv().unwrap(),
                Ok(Response::ContextReady { generation: 8, .. })
            ));
        }
        assert_eq!(control.flights.lock().unwrap().waiting, 0);
    }
    #[test]
    fn different_preparations_still_respect_compute_budget_without_rejecting_existing_waiters() {
        let (control, _receiver) = preparation_control();
        let mut replies = Vec::new();
        for token in 0..32 {
            let (reply, receive) = oneshot::channel();
            control.prepare(
                token,
                Context::directory(format!("/different/{token}").into_bytes()),
                reply,
                None,
            );
            replies.push(receive);
        }
        let (reply, receive) = oneshot::channel();
        control.prepare(99, Context::directory(b"/overload".to_vec()), reply, None);
        assert!(matches!(receive.blocking_recv().unwrap(), Err(Error::Busy)));
        let (reply, receive) = oneshot::channel();
        control.prepare(
            100,
            Context::directory(b"/different/0".to_vec()),
            reply,
            None,
        );
        replies.push(receive);
        assert_eq!(control.contexts_pending.load(Ordering::Acquire), 32);
        assert_eq!(control.flights.lock().unwrap().waiting, 33);
    }
    #[test]
    fn explicit_file_required() {
        assert!(matches!(
            Service::start(":memory:", Mode::ReadWrite),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            Service::start("", Mode::ReadWrite),
            Err(Error::Invalid(_))
        ));
    }
    fn optional_fixture(label: &str) -> Service {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!(
            "optional-{label}-{}-{}.sqlite",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let (service, ready) = Service::start(path, Mode::ReadWrite).unwrap();
        ready.blocking_recv().unwrap().unwrap();
        service
    }
    fn pause(slot: &Mutex<Option<TestPause>>) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
        let (entered, reached) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        *slot.lock().unwrap() = Some(TestPause {
            entered,
            release: released,
        });
        (reached, release)
    }
    #[test]
    fn delayed_query_physically_prunes_old_typing_keeps_latest_and_other_client() {
        let service = optional_fixture("typing");
        let (reached, release) = pause(&service.optional.query_pause);
        let old = service
            .try_optional(Request::Suggest {
                context: None,
                prefix: b"old".to_vec(),
            })
            .unwrap();
        reached.recv_timeout(Duration::from_secs(3)).unwrap();
        drop(old);
        let independent = service
            .try_optional(Request::Suggest {
                context: None,
                prefix: b"independent".to_vec(),
            })
            .unwrap();
        let mut latest = None;
        for generation in 0..100 {
            drop(latest.take());
            latest = Some(
                service
                    .try_optional(Request::Suggest {
                        context: None,
                        prefix: format!("typing-{generation}").into_bytes(),
                    })
                    .unwrap(),
            );
            assert_eq!(service.optional_stats().queued, 2);
        }
        assert_eq!(service.optional_stats().queries_started, 0);
        assert!(service.optional_stats().queries_cancelled >= 99);
        release.send(()).unwrap();
        let mut independent = independent;
        std::mem::replace(&mut independent.receiver, oneshot::channel().1)
            .blocking_recv()
            .unwrap()
            .unwrap();
        let mut latest = latest.take().unwrap();
        std::mem::replace(&mut latest.receiver, oneshot::channel().1)
            .blocking_recv()
            .unwrap()
            .unwrap();
        assert_eq!(service.optional_stats().queries_started, 2);
        assert_eq!(service.optional_stats().queued, 0);
    }
    #[test]
    fn context_waiter_cancellation_preserves_other_clients_and_stops_abandoned_flights() {
        let service = optional_fixture("contexts");
        let (reached, release) = pause(&service.optional.context_pause);
        let first = service
            .try_optional(Request::PrepareContext {
                token: 1,
                directory: b"/fixture/shared".to_vec(),
            })
            .unwrap();
        reached.recv_timeout(Duration::from_secs(3)).unwrap();
        let mut second = service
            .try_optional(Request::PrepareContext {
                token: 2,
                directory: b"/fixture/shared".to_vec(),
            })
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while service.optional.flights.lock().unwrap().waiting != 2 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        drop(first);
        assert!(!service.optional.flights.lock().unwrap().flights[0]
            .cancellation
            .cancelled());
        release.send(()).unwrap();
        assert!(matches!(
            std::mem::replace(&mut second.receiver, oneshot::channel().1)
                .blocking_recv()
                .unwrap()
                .unwrap(),
            Response::ContextReady { token: 2, .. }
        ));
        let (reached, release) = pause(&service.optional.context_pause);
        let abandoned = service
            .try_optional(Request::PrepareContext {
                token: 3,
                directory: b"/fixture/obsolete".to_vec(),
            })
            .unwrap();
        reached.recv_timeout(Duration::from_secs(3)).unwrap();
        drop(abandoned);
        assert!(service.optional.flights.lock().unwrap().flights[0]
            .cancellation
            .cancelled());
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while service.optional_stats().contexts_cancelled == 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(service.optional_stats().contexts_started, 1);
    }
}

#[cfg(test)]
mod histogram_tests {
    use super::*;

    #[test]
    fn prep_and_refresh_samples_land_in_their_histograms() {
        let state = OptionalState::default();
        state.record_prep(Instant::now());
        state.record_refresh(Instant::now());
        state.record_refresh(Instant::now());
        assert_eq!(state.context_prep_hist.snapshot().count(), 1);
        assert_eq!(state.refresh_hist.snapshot().count(), 2);
        assert_eq!(state.context_preps.load(Ordering::Acquire), 1);
    }
}
