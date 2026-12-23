//! Snapshot capture: the daemon's cumulative counters and latency histograms, appended to
//! the snapshot file beside the history database. Never the history database itself.
use crate::{history, state::DaemonState};
use flazsh_metrics::{store, Histogram, Snapshot};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A snapshot is also written at least this often when no counter moved (gauges drift).
const HOURLY: Duration = Duration::from_secs(60 * 60);
/// Shutdown never waits longer than this for the final snapshot.
const EXIT_WAIT: Duration = Duration::from_millis(200);
/// How long the 5-minute tick waits for the suggestion counters.
pub const UTILITY_WAIT: Duration = Duration::from_secs(2);
/// The same wait at shutdown, kept inside the exit budget.
const UTILITY_WAIT_AT_EXIT: Duration = Duration::from_millis(100);

/// Set once at start by [`start_build_id`]; read by every snapshot.
static BUILD_ID: OnceLock<String> = OnceLock::new();

/// The daemon's boot time, set once at start. STATS reports it so a live reading can be
/// matched to the stored snapshots of the same boot.
static BOOT_MS: OnceLock<i64> = OnceLock::new();

pub fn start_boot(boot_ms: i64) {
    let _ = BOOT_MS.set(boot_ms);
}

pub fn boot_ms() -> Option<i64> {
    BOOT_MS.get().copied()
}

/// Where and as which boot the daemon writes its snapshots.
#[derive(Debug, Clone)]
pub struct Sink {
    pub path: PathBuf,
    pub boot_ms: i64,
}

impl Sink {
    /// Beside the history database; `None` when no history is served (nothing to measure).
    pub fn beside(history: Option<&Path>, boot_ms: i64) -> Option<Self> {
        history.map(|history| Self {
            path: store::default_path(history),
            boot_ms,
        })
    }
}

/// Hashes the running binary off the reactor. Until it finishes, snapshots carry the
/// `CARGO_PKG_VERSION` fallback.
pub fn start_build_id() {
    tokio::task::spawn_blocking(|| {
        if let Some(id) = binary_build_id() {
            let _ = BUILD_ID.set(id);
        }
    });
}

fn binary_build_id() -> Option<String> {
    let file = std::fs::File::open(std::env::current_exe().ok()?).ok()?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut std::io::BufReader::new(file), &mut hasher).ok()?;
    Some(
        hasher.finalize()[..6]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

pub fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// The snapshot as the daemon sees it now.
pub fn capture(state: &DaemonState, service: &flazsh_service::Service, boot_ms: i64) -> Snapshot {
    let counters = history::stats_pairs(state, service)
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
    let histograms = service
        .optional_stats()
        .histograms()
        .into_iter()
        .chain(state.prompt.git_histograms())
        .map(|(name, histogram)| (name.to_owned(), histogram))
        .collect();
    assemble(
        unix_ms(),
        boot_ms,
        BUILD_ID
            .get()
            .cloned()
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned()),
        counters,
        histograms,
    )
}

fn assemble(
    at_ms: i64,
    boot_ms: i64,
    build: String,
    counters: Vec<(String, u64)>,
    histograms: Vec<(String, Histogram)>,
) -> Snapshot {
    Snapshot {
        at_ms,
        boot_ms,
        build,
        counters,
        histograms,
    }
}

/// The persistent suggestion counters `flazsh-ctl metrics` prints, under the same names.
/// Empty when the service cannot answer within `wait`: the dashboard then skips them for
/// this snapshot rather than reading zeros.
pub async fn utility(service: &flazsh_service::Service, wait: Duration) -> Vec<(String, u64)> {
    let Ok(reply) = service.try_request(flazsh_service::Request::Metrics) else {
        return Vec::new();
    };
    let Ok(Ok(Ok(flazsh_service::Response::Metrics(metrics)))) =
        tokio::time::timeout(wait, reply).await
    else {
        return Vec::new();
    };
    [
        ("eligible_commands", metrics.eligible_commands),
        ("shown_episodes", metrics.shown_episodes),
        ("useful_executed_accepts", metrics.useful_executed_accepts),
        (
            "estimated_saved_keys",
            metrics.estimated_saved_keys.max(0) as u64,
        ),
        ("correction_actions", metrics.correction_actions),
        ("cancelled_episodes", metrics.cancelled_episodes),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

/// Appends one snapshot. A failure logs one WARN and changes nothing else.
pub fn write(path: &Path, snapshot: &Snapshot) {
    let result = store::Store::open(path).and_then(|store| store.append(snapshot));
    if let Err(error) = result {
        tracing::warn!(%error, "snapshot write failed");
    }
}

/// The final snapshot on graceful shutdown, waiting at most [`EXIT_WAIT`].
pub async fn write_at_exit(state: &DaemonState, sink: &Sink) {
    let Some(service) = state.history() else {
        return;
    };
    let mut snapshot = capture(state, &service, sink.boot_ms);
    snapshot
        .counters
        .extend(utility(&service, UTILITY_WAIT_AT_EXIT).await);
    let (done, wait) = std::sync::mpsc::channel();
    let path = sink.path.clone();
    std::thread::spawn(move || {
        write(&path, &snapshot);
        let _ = done.send(());
    });
    if wait.recv_timeout(EXIT_WAIT).is_err() {
        tracing::warn!("snapshot not written before exit");
    }
}

/// Tracks when a snapshot was last written so the hourly one is not missed.
#[derive(Debug, Default)]
pub struct Cadence {
    last_written: Option<Instant>,
}

impl Cadence {
    /// True when a counter moved or the last write is an hour old; records the write.
    pub fn due(&mut self, moved: bool) -> bool {
        let due = moved || self.last_written.is_none_or(|at| at.elapsed() >= HOURLY);
        if due {
            self.last_written = Some(Instant::now());
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flazsh_metrics::model::AtomicHistogram;

    fn temp_db(name: &str) -> PathBuf {
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("snapshot-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory.join("flazsh-metrics.db")
    }

    #[test]
    fn daemon_snapshot_reads_back_with_boot_build_counters_and_histograms() {
        let path = temp_db("read-back");
        let (context_prep, refresh, git_job) = (
            AtomicHistogram::default(),
            AtomicHistogram::default(),
            AtomicHistogram::default(),
        );
        context_prep.record(300);
        refresh.record(5_000);
        refresh.record(5_000);
        git_job.record(0);
        let histograms = [
            ("context_prep", context_prep.snapshot()),
            ("refresh", refresh.snapshot()),
            ("git_job", git_job.snapshot()),
        ]
        .map(|(name, histogram)| (name.to_owned(), histogram))
        .to_vec();
        let written = assemble(
            7_000,
            1_234,
            "0123456789ab".into(),
            vec![("refreshes".into(), 2), ("git_jobs".into(), 1)],
            histograms,
        );
        write(&path, &written);

        let read = store::Store::open(&path).unwrap().read_since(0).unwrap();
        assert_eq!(read, vec![written]);
        assert_eq!(read[0].boot_ms, 1_234);
        assert_eq!(read[0].build, "0123456789ab");
        assert_eq!(read[0].counter("refreshes"), Some(2));
        assert_eq!(read[0].histogram("refresh").unwrap().count(), 2);
        assert_eq!(read[0].histogram("context_prep").unwrap().count(), 1);
        assert_eq!(read[0].histogram("git_job").unwrap().count(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn utility_counters_use_the_metrics_names() {
        let path = temp_db("utility").with_file_name("history.db");
        drop(flazsh_history::History::open(&path).unwrap());
        let (service, ready) =
            flazsh_service::Service::start(&path, flazsh_service::Mode::ReadWrite).unwrap();
        ready.await.unwrap().unwrap();
        let names: Vec<String> = utility(&service, UTILITY_WAIT)
            .await
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            names,
            [
                "eligible_commands",
                "shown_episodes",
                "useful_executed_accepts",
                "estimated_saved_keys",
                "correction_actions",
                "cancelled_episodes",
            ]
        );
    }

    #[test]
    fn cadence_writes_on_movement_and_first_tick_only_otherwise() {
        let mut cadence = Cadence::default();
        assert!(cadence.due(false), "the first tick always writes");
        assert!(!cadence.due(false));
        assert!(cadence.due(true));
    }

    #[test]
    fn sink_sits_beside_history_and_needs_one() {
        assert!(Sink::beside(None, 1).is_none());
        let sink = Sink::beside(Some(Path::new("/x/history.db")), 9).unwrap();
        assert_eq!(sink.path, PathBuf::from("/x/flazsh-metrics.db"));
        assert_eq!(sink.boot_ms, 9);
    }
}
