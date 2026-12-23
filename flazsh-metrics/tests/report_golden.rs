//! Golden tests for the dashboard report output — empty, one session, many sessions,
//! and malformed input that must never panic. Fixtures live in `tests/fixtures/golden/`;
//! regenerate with `FLAZSH_GOLDEN_UPDATE=1` after an intended output change, then commit.
#![cfg(feature = "report")]

use std::path::{Path, PathBuf};

use flazsh_metrics::history::{AliasCandidates, HistoryAgg, ProgramDay, UNKNOWN};
use flazsh_metrics::model::{Histogram, Snapshot, BUCKETS};
use flazsh_metrics::report::{
    build, Dashboard, CORRECTIONS, ELIGIBLE, FOOTPRINT_KB, GIT_JOB_US, H_CONTEXT, H_GIT, H_REFRESH,
    PROMPTS, SAVED_KEYS, SHOWN, USEFUL, WATCH_RESTARTS,
};

const DAY: i64 = 86_400;
/// 2024-10-04 01:00 UTC, a fixed "now" so every golden is deterministic.
const NOW: i64 = 20_000 * DAY + 3600;
/// The local day index of `NOW` at offset 0.
const TODAY: i64 = 20_000;

fn snap(at_s: i64, boot_s: i64, build: &str, counters: &[(&str, u64)]) -> Snapshot {
    Snapshot {
        at_ms: at_s * 1000,
        boot_ms: boot_s * 1000,
        build: build.to_owned(),
        counters: counters
            .iter()
            .map(|(name, value)| ((*name).to_owned(), *value))
            .collect(),
        histograms: Vec::new(),
    }
}

fn hist(name: &str, buckets: &[(usize, u64)]) -> (String, Histogram) {
    let mut histogram = Histogram::default();
    for &(bucket, count) in buckets {
        histogram.buckets[bucket.min(BUCKETS - 1)] += count;
    }
    (name.to_owned(), histogram)
}

fn program(day: i64, program: &str, runs: u64, failures: u64, not_found: u64) -> ProgramDay {
    ProgramDay {
        day,
        program: program.to_owned(),
        runs,
        failures,
        not_found,
        retyped: 0,
        total_ms: runs.saturating_mul(100),
    }
}

/// Deterministic pseudo-random numbers, so the many-sessions golden never drifts.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

/// Build, serialize, and compare against the committed golden. `FLAZSH_GOLDEN_UPDATE=1`
/// rewrites the fixture instead (for an intended output change).
fn golden(name: &str, dashboard: &Dashboard) {
    let json = serde_json::to_string_pretty(dashboard).unwrap() + "\n";
    let path: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/golden")
        .join(format!("{name}.json"));
    if std::env::var_os("FLAZSH_GOLDEN_UPDATE").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &json).unwrap();
        return;
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("golden {name} missing ({error}); write it with FLAZSH_GOLDEN_UPDATE=1")
    });
    assert_eq!(json, committed, "golden {name} drifted");
    let back: Dashboard = serde_json::from_str(&json).unwrap();
    assert_eq!(&back, dashboard, "golden {name} does not round-trip");
}

#[test]
fn golden_empty() {
    let dashboard = build(&[], &HistoryAgg::default(), NOW * 1000, 0, "example");
    golden("empty", &dashboard);
}

#[test]
fn golden_one_session() {
    let boot = NOW - 7200;
    let mut snapshots = vec![
        snap(
            NOW - 3600,
            boot,
            "b1",
            &[
                (ELIGIBLE, 10),
                (SHOWN, 5),
                (USEFUL, 3),
                (SAVED_KEYS, 120),
                (CORRECTIONS, 1),
                (PROMPTS, 8),
                (GIT_JOB_US, 400_000),
                (WATCH_RESTARTS, 0),
                (FOOTPRINT_KB, 42_000),
            ],
        ),
        snap(
            NOW - 1800,
            boot,
            "b1",
            &[
                (ELIGIBLE, 22),
                (SHOWN, 11),
                (USEFUL, 7),
                (SAVED_KEYS, 300),
                (CORRECTIONS, 2),
                (PROMPTS, 15),
                (GIT_JOB_US, 900_000),
                (WATCH_RESTARTS, 1),
                (FOOTPRINT_KB, 43_000),
            ],
        ),
        snap(
            NOW - 600,
            boot,
            "b1",
            &[
                (ELIGIBLE, 30),
                (SHOWN, 15),
                (USEFUL, 10),
                (SAVED_KEYS, 500),
                (CORRECTIONS, 2),
                (PROMPTS, 21),
                (GIT_JOB_US, 1_400_000),
                (WATCH_RESTARTS, 1),
                (FOOTPRINT_KB, 43_500),
            ],
        ),
    ];
    for snapshot in &mut snapshots {
        snapshot.histograms = vec![
            hist(H_CONTEXT, &[(14, 9), (15, 2)]),
            hist(H_GIT, &[(12, 5), (13, 1)]),
            hist(H_REFRESH, &[(10, 3)]),
        ];
    }
    let history = HistoryAgg {
        program_days: vec![
            program(TODAY, "git", 10, 1, 0),
            program(TODAY, "cargo", 5, 0, 0),
            program(TODAY, UNKNOWN, 2, 0, 1),
        ],
        aliases: vec![AliasCandidates {
            program: "cargo".to_owned(),
            commands: 1,
            runs: 3,
            mean_len: 55.0,
        }],
    };
    let dashboard = build(&snapshots, &history, NOW * 1000, 0, "example");
    golden("one-session", &dashboard);
}

#[test]
fn golden_many_sessions() {
    let start = (TODAY - 9) * DAY;
    let boots = [
        (start, "a1"),
        (start + 3 * DAY, "b2"),
        (start + 6 * DAY, "c3"),
    ];
    let mut rng = Lcg(11);
    let mut snapshots = Vec::new();
    let mut boot_index = 0;
    let (mut eligible, mut shown, mut useful) = (0u64, 0u64, 0u64);
    let (mut saved, mut corrections, mut prompts) = (0u64, 0u64, 0u64);
    let (mut git_us, mut restarts) = (0u64, 0u64);
    for at in (start..NOW).step_by(1800) {
        while boot_index + 1 < boots.len() && boots[boot_index + 1].0 <= at {
            boot_index += 1;
            (prompts, git_us, restarts) = (0, 0, 0);
        }
        let (boot_s, build) = boots[boot_index];
        shown += 5 + rng.below(5);
        eligible += shown * 2;
        useful += shown / 2;
        corrections += rng.below(3);
        saved += 10 + rng.below(20);
        prompts += 3 + rng.below(4);
        git_us += 50_000 + rng.below(30_000);
        restarts += u64::from(rng.below(200) == 0);
        let mut snapshot = snap(
            at,
            boot_s,
            build,
            &[
                (ELIGIBLE, eligible),
                (SHOWN, shown),
                (USEFUL, useful),
                (SAVED_KEYS, saved),
                (CORRECTIONS, corrections),
                (PROMPTS, prompts),
                (GIT_JOB_US, git_us),
                (WATCH_RESTARTS, restarts),
                (FOOTPRINT_KB, 42_000 + rng.below(1000)),
            ],
        );
        snapshot.histograms = vec![
            hist(H_CONTEXT, &[(14, 4 + rng.below(3)), (15, 1)]),
            hist(H_GIT, &[(12, 2 + rng.below(2))]),
            hist(H_REFRESH, &[(10, 1)]),
        ];
        snapshots.push(snapshot);
    }
    let mut program_days = Vec::new();
    for day_offset in 0..10 {
        let day = start / DAY + day_offset;
        program_days.push(program(day, "git", 8 + rng.below(5), rng.below(2), 0));
        program_days.push(program(day, "cargo", 3 + rng.below(3), 0, 0));
        if day_offset % 3 == 0 {
            program_days.push(program(day, UNKNOWN, 1 + rng.below(2), 0, 1));
        }
    }
    let history = HistoryAgg {
        program_days,
        aliases: vec![AliasCandidates {
            program: "cargo".to_owned(),
            commands: 2,
            runs: 4,
            mean_len: 60.0,
        }],
    };
    let dashboard = build(&snapshots, &history, NOW * 1000, 0, "example");
    golden("many-sessions", &dashboard);
}

#[test]
fn golden_malformed_input_does_not_panic() {
    // What a corrupted snapshot store, a buggy writer or a hand-edited database could feed
    // the builder: out-of-order and negative times, duplicate and unknown names, an empty
    // build, counters and histogram buckets at u64::MAX, and history runs at u64::MAX. The
    // dashboard must build (never panic), stay deterministic, and round-trip.
    let boot = NOW - 7200;
    let mut snapshots = vec![
        // Newest first: the builder must sort, not trust the order. Every counter at the
        // ceiling, plus a duplicate key (the first wins) and an unknown one.
        snap(
            NOW - 600,
            boot,
            "b1",
            &[
                (ELIGIBLE, u64::MAX),
                (SHOWN, u64::MAX),
                (USEFUL, u64::MAX),
                (SAVED_KEYS, u64::MAX),
                (CORRECTIONS, u64::MAX),
                (PROMPTS, u64::MAX),
                (GIT_JOB_US, u64::MAX),
                (WATCH_RESTARTS, u64::MAX),
                (FOOTPRINT_KB, u64::MAX),
                (ELIGIBLE, 1),
                ("mystery_counter", 7),
            ],
        ),
        // Negative times and a boot stamped after the reading.
        snap(
            -(NOW / 2),
            -(NOW / 2) - 100,
            "",
            &[(ELIGIBLE, 5), (FOOTPRINT_KB, u64::MAX)],
        ),
        // Out of order within the boot, empty build, half-ceiling counters.
        snap(
            NOW - 3600,
            boot,
            "",
            &[
                (ELIGIBLE, 100),
                (SHOWN, 50),
                (PROMPTS, u64::MAX / 2),
                (GIT_JOB_US, u64::MAX / 2),
            ],
        ),
    ];
    // Histograms on the names the builder reads, with ceiling buckets: the deltas, merges
    // and quantiles must saturate, not overflow. An empty-named histogram is inert.
    snapshots[0].histograms = vec![
        hist(H_CONTEXT, &[(0, u64::MAX), (1, u64::MAX), (14, 10)]),
        hist(H_GIT, &[(2, u64::MAX)]),
        hist("mystery_hist", &[(5, 3)]),
    ];
    snapshots[2].histograms = vec![hist(H_CONTEXT, &[(14, 5)])];
    let history = HistoryAgg {
        program_days: vec![
            program(TODAY, "git", u64::MAX, 1, 0),
            program(TODAY - 1, "git", u64::MAX, 0, 0),
            program(TODAY, UNKNOWN, 3, 0, 1),
        ],
        aliases: vec![AliasCandidates {
            program: "cargo".to_owned(),
            commands: u64::MAX,
            runs: u64::MAX,
            mean_len: 1000.0,
        }],
    };
    let dashboard = build(&snapshots, &history, NOW * 1000, 0, "example");
    golden("malformed", &dashboard);
}
