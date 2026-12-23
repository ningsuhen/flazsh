//! Dashboard builder tests (feature `report`): synthetic snapshots, a synthetic history
//! database under the repo's `.tmp/`, the privacy leak check, and the committed fixture.
#![cfg(feature = "report")]

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use flazsh_metrics::history::{program_of, HistoryAgg, UNKNOWN};
use flazsh_metrics::model::{Histogram, Snapshot, BUCKETS};
use flazsh_metrics::report::{
    build, Dashboard, CORRECTIONS, ELIGIBLE, FOOTPRINT_KB, GIT_JOB_US, H_CONTEXT, H_GIT, H_REFRESH,
    PROMPTS, SAVED_KEYS, SHOWN, USEFUL, WATCH_RESTARTS,
};
use rusqlite::{params, Connection};

const DAY: i64 = 86_400;
/// 2024-10-04, a day index that makes the date strings easy to check.
const BASE_DAY: i64 = 20_000;

/// A scratch directory under the repo's `.tmp/`, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp/flazsh-metrics-tests")
            .join(format!("{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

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

/// One history row: session, start (unix s), duration (s), exit status, command line.
struct Row {
    session: i64,
    start: i64,
    duration: i64,
    exit: Option<i64>,
    argv: String,
}

fn row(session: i64, start: i64, duration: i64, exit: Option<i64>, argv: &str) -> Row {
    Row {
        session,
        start,
        duration,
        exit,
        argv: argv.to_owned(),
    }
}

/// A history database with the histdb schema, written under `dir`.
fn history_db(dir: &Path, rows: &[Row]) -> PathBuf {
    let path = dir.join("history.db");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE commands (id INTEGER PRIMARY KEY AUTOINCREMENT, argv TEXT,
               UNIQUE(argv) ON CONFLICT IGNORE);
             CREATE TABLE places (id INTEGER PRIMARY KEY AUTOINCREMENT, host TEXT, dir TEXT);
             CREATE TABLE history (id INTEGER PRIMARY KEY AUTOINCREMENT, session INT,
               command_id INT REFERENCES commands(id), place_id INT REFERENCES places(id),
               exit_status INT, start_time INT, duration INT);
             INSERT INTO places(id, host, dir) VALUES (1, 'fixture', 'fixture');
             BEGIN;",
        )
        .unwrap();
    for row in rows {
        insert(&connection, row);
    }
    connection.execute_batch("COMMIT;").unwrap();
    path
}

fn insert(connection: &Connection, row: &Row) {
    connection
        .execute(
            "INSERT OR IGNORE INTO commands(argv) VALUES (?1)",
            params![row.argv],
        )
        .unwrap();
    let command_id: i64 = connection
        .query_row(
            "SELECT id FROM commands WHERE argv = ?1",
            params![row.argv],
            |found| found.get(0),
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO history(session, command_id, place_id, exit_status, start_time, duration)
             VALUES (?1, ?2, 1, ?3, ?4, ?5)",
            params![row.session, command_id, row.exit, row.start, row.duration],
        )
        .unwrap();
}

fn load(path: &Path, since_s: i64, now_s: i64, offset: i32) -> HistoryAgg {
    HistoryAgg::load(path, since_s * 1000, now_s * 1000, offset).unwrap()
}

/// Sum of one program's (runs, failures, not_found, retyped) over the whole history.
fn totals(history: &HistoryAgg, program: &str) -> (u64, u64, u64, u64) {
    history
        .program_days
        .iter()
        .filter(|row| row.program == program)
        .fold((0, 0, 0, 0), |acc, row| {
            (
                acc.0 + row.runs,
                acc.1 + row.failures,
                acc.2 + row.not_found,
                acc.3 + row.retyped,
            )
        })
}

#[test]
fn empty_input_gives_an_empty_dashboard() {
    let now = BASE_DAY * DAY + 3600;
    let dashboard = build(&[], &HistoryAgg::default(), now * 1000, 0, "example");
    assert!(dashboard.days.is_empty());
    assert!(dashboard.releases.is_empty());
    assert!(dashboard.areas.is_empty());
    assert_eq!(dashboard.kpis.len(), 8);
    assert_eq!(dashboard.kpis[0].previous, None);
    assert_eq!(dashboard.since, "2024-10-04");
}

#[test]
fn reset_mid_day_counts_each_boot_from_zero() {
    let base = BASE_DAY * DAY;
    let snapshots = [
        snap(base + 3600, base, "b1", &[(WATCH_RESTARTS, 10)]),
        snap(base + 7200, base, "b1", &[(WATCH_RESTARTS, 30)]),
        snap(base + 10_800, base + 10_000, "b1", &[(WATCH_RESTARTS, 5)]),
        snap(base + 14_400, base + 10_000, "b1", &[(WATCH_RESTARTS, 12)]),
    ];
    let dashboard = build(
        &snapshots,
        &HistoryAgg::default(),
        (base + 20_000) * 1000,
        0,
        "example",
    );
    assert_eq!(dashboard.days.len(), 1);
    let day = &dashboard.days[0];
    // 10 (first of boot A) + 20 + 5 (first of boot B) + 7; never diffed across boots.
    assert_eq!(day.watch_restarts, 42);
    assert_eq!(day.daemon_restarts, 2);
}

#[test]
fn counter_drop_inside_a_boot_skips_that_interval() {
    let base = BASE_DAY * DAY;
    let snapshots = [
        snap(base + 3600, base, "b1", &[(WATCH_RESTARTS, 10)]),
        snap(base + 7200, base, "b1", &[(WATCH_RESTARTS, 30)]),
        snap(base + 10_800, base, "b1", &[(WATCH_RESTARTS, 20)]),
        snap(base + 14_400, base, "b1", &[(WATCH_RESTARTS, 25)]),
    ];
    let dashboard = build(
        &snapshots,
        &HistoryAgg::default(),
        (base + 20_000) * 1000,
        0,
        "example",
    );
    // 10 + 20, the 30 -> 20 interval is skipped, then 20 -> 25.
    assert_eq!(dashboard.days[0].watch_restarts, 35);
}

#[test]
fn build_change_marks_a_release() {
    let base = BASE_DAY * DAY;
    let snapshots = [
        snap(base + 3600, base, "b1", &[]),
        snap(base + 7200, base, "b1", &[]),
        snap(base + 10_800, base + 9000, "b2", &[]),
    ];
    let dashboard = build(
        &snapshots,
        &HistoryAgg::default(),
        (base + 20_000) * 1000,
        0,
        "example",
    );
    assert_eq!(dashboard.releases.len(), 1);
    assert_eq!(dashboard.releases[0].at_ms, (base + 10_800) * 1000);
    assert_eq!(dashboard.releases[0].build, "b2");
}

#[test]
fn local_day_boundary_follows_the_utc_offset() {
    let base = BASE_DAY * DAY;
    let offset = 5 * 3600;
    // 18:30 UTC is 23:30 local on BASE_DAY; 19:30 UTC is 00:30 local on the next day.
    let snapshots = [
        snap(base + 66_600, base, "b1", &[(WATCH_RESTARTS, 10)]),
        snap(base + 70_200, base, "b1", &[(WATCH_RESTARTS, 25)]),
    ];
    let dashboard = build(
        &snapshots,
        &HistoryAgg::default(),
        (base + 80_000) * 1000,
        offset,
        "example",
    );
    let dates: Vec<(&str, u64)> = dashboard
        .days
        .iter()
        .map(|day| (day.date.as_str(), day.watch_restarts))
        .collect();
    assert_eq!(dates, [("2024-10-04", 10), ("2024-10-05", 15)]);
}

#[test]
fn retypes_failures_and_interrupts_from_history() {
    let dir = Scratch::new("retypes");
    let base = BASE_DAY * DAY;
    let path = history_db(
        &dir.0,
        &[
            row(1, base + 100, 0, Some(127), "gti status"),
            row(1, base + 110, 1, Some(0), "git status"),
            row(1, base + 500, 2, Some(130), "cat"),
            row(1, base + 600, 3, Some(1), "make build"),
            row(1, base + 700, 1, Some(1), "make build"),
            row(1, base + 900, 1, Some(0), "ls"),
            row(2, base + 620, 1, Some(0), "ls"),
        ],
    );
    let history = load(&path, base - 30 * DAY, base + 1000, 0);
    // Names that never succeeded and ran under 3 times (gti, make) are not shown by name;
    // their counts stay under UNKNOWN.
    assert_eq!(totals(&history, UNKNOWN), (3, 3, 1, 1));
    assert_eq!(totals(&history, "make"), (0, 0, 0, 0));
    assert_eq!(totals(&history, "cat"), (1, 0, 0, 0));
    assert_eq!(totals(&history, "git"), (1, 0, 0, 0));
}

#[test]
fn alias_candidates_need_three_runs_in_the_week_and_forty_bytes() {
    let dir = Scratch::new("aliases");
    let now = BASE_DAY * DAY + 40 * DAY;
    let long = "cargo test -p flazsh-metrics --all-features -- --nocapture";
    let mut rows: Vec<Row> = (0..3)
        .map(|i| row(1, now - DAY + i * 100, 1, Some(0), long))
        .collect();
    rows.push(row(
        1,
        now - DAY,
        1,
        Some(0),
        "rg --type rust retype_window_policy_for_rows",
    ));
    rows.push(row(
        1,
        now - 2 * DAY,
        1,
        Some(0),
        "rg --type rust retype_window_policy_for_rows",
    ));
    for i in 0..4 {
        rows.push(row(
            1,
            now - 20 * DAY + i,
            1,
            Some(0),
            "cargo build --release --workspace --all-features --verbose",
        ));
    }
    let path = history_db(&dir.0, &rows);
    let history = load(&path, now - 30 * DAY, now, 0);
    assert_eq!(history.aliases.len(), 1);
    let alias = &history.aliases[0];
    assert_eq!(alias.program, "cargo");
    assert_eq!(alias.commands, 1);
    assert_eq!(alias.runs, 3);
    assert_eq!(alias.mean_len, long.len() as f64);
}

#[test]
fn program_is_the_first_word_after_leading_assignments() {
    assert_eq!(program_of("FOO=1 BAR=x git status"), "git");
    assert_eq!(program_of("git FOO=1 status"), "git");
    // A typed path keeps only its basename: the directories can carry the user's home.
    assert_eq!(program_of("./bin/tool --x"), "tool");
    assert_eq!(program_of("/data/someone/bin/web-server --x"), "web-server");
    assert_eq!(program_of("A=1"), UNKNOWN);
    assert_eq!(program_of(&"x".repeat(100)), UNKNOWN);
    assert_eq!(program_of("🙂 hi"), UNKNOWN);
    assert_eq!(program_of("'quoted"), UNKNOWN);
}

#[test]
fn a_name_that_never_ran_is_unknown_until_it_recurs() {
    let dir = Scratch::new("unproven");
    let base = BASE_DAY * DAY;
    let mut rows = vec![
        // A secret pasted at the prompt: one "command not found".
        row(1, base + 100, 0, Some(127), "hunter2pasted"),
        row(1, base + 200, 1, Some(0), "git status"),
    ];
    for at in [300, 400, 500] {
        rows.push(row(1, base + at, 0, Some(127), "gti status"));
    }
    let path = history_db(&dir.0, &rows);
    let history = load(&path, base - DAY, base + 1000, 0);
    let programs: Vec<&str> = history
        .program_days
        .iter()
        .map(|day| day.program.as_str())
        .collect();
    assert!(!programs.contains(&"hunter2pasted"));
    assert!(programs.contains(&UNKNOWN) && programs.contains(&"git"));
    assert!(programs.contains(&"gti"), "a recurring typo stays visible");
}

#[test]
fn leak_check_keeps_arguments_and_assignments_out_of_the_json() {
    let dir = Scratch::new("leak");
    let base = BASE_DAY * DAY;
    let path = history_db(
        &dir.0,
        &[
            row(
                1,
                base + 100,
                1,
                Some(0),
                "curl --token=SEKRET123 https://example.invalid/api",
            ),
            row(
                1,
                base + 200,
                1,
                Some(1),
                "TOKEN=SEKRET999 mytool --password=SEKRET777",
            ),
        ],
    );
    let history = load(&path, base - DAY, base + 1000, 0);
    let snapshots = [snap(base + 3600, base, "b1", &[(USEFUL, 1)])];
    let dashboard = build(&snapshots, &history, (base + 5000) * 1000, 0, "example");
    let json = serde_json::to_string(&dashboard).unwrap();
    for secret in ["SEKRET", "--token", "example.invalid", "--password"] {
        assert!(!json.contains(secret), "leaked {secret}");
    }
    // curl succeeded, so it is named; mytool only ever failed once, so it is not.
    assert!(json.contains("\"curl\"") && !json.contains("mytool"));
}

/// Deterministic pseudo-random numbers for the synthetic run.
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

fn bump(histogram: &mut Histogram, bucket: usize, count: u64) {
    histogram.buckets[bucket.min(BUCKETS - 1)] += count;
}

/// A 30-day run: 3 releases (one per build change) and one daemon restart mid-run.
/// Returns the snapshots, the history rows, and the time to build the dashboard at.
fn synthetic_run() -> (Vec<Snapshot>, Vec<Row>, i64) {
    let start = BASE_DAY * DAY;
    let end = start + 30 * DAY;
    let boots = [
        (start, "a1"),
        (start + 5 * DAY, "b2"),
        (start + 11 * DAY + 3 * 3600, "b2"),
        (start + 15 * DAY, "c3"),
        (start + 24 * DAY, "d4"),
    ];
    let mut rng = Lcg(7);
    let mut snapshots = Vec::new();
    let mut boot_index = 0;
    let (mut eligible, mut shown, mut useful, mut saved) = (0u64, 0u64, 0u64, 0u64);
    let (mut corrections, mut prompts, mut git_us, mut restarts) = (0u64, 0u64, 0u64, 0u64);
    let mut context = Histogram::default();
    let mut git = Histogram::default();
    let mut refresh = Histogram::default();
    for at in (start..end).step_by(900) {
        while boot_index + 1 < boots.len() && boots[boot_index + 1].0 <= at {
            boot_index += 1;
            (prompts, git_us, restarts) = (0, 0, 0);
            (context, git, refresh) = (
                Histogram::default(),
                Histogram::default(),
                Histogram::default(),
            );
        }
        let (boot_s, build) = boots[boot_index];
        let day = (at - start) / DAY;
        let shown_inc = 20 + rng.below(10);
        shown += shown_inc;
        eligible += shown_inc * 2;
        useful += shown_inc * (30 + day as u64 / 2) / 100;
        corrections += shown_inc * (12 - day as u64 / 5) / 100;
        saved += 5 + rng.below(5);
        prompts += 25 + rng.below(10);
        git_us += 40_000 + rng.below(20_000);
        restarts += u64::from(rng.below(200) == 0);
        bump(&mut context, 14, 20 + rng.below(5));
        bump(&mut context, 15, 6);
        if day >= 15 {
            bump(&mut context, 16, 5);
        }
        bump(&mut git, 12, 10 + rng.below(4));
        bump(&mut git, 13, 3);
        bump(&mut refresh, 10, 5);
        let footprint = 42_000 + (day as u64).pow(2) * 60;
        let counters = [
            (ELIGIBLE, eligible),
            (SHOWN, shown),
            (USEFUL, useful),
            (SAVED_KEYS, saved),
            (CORRECTIONS, corrections),
            (PROMPTS, prompts),
            (GIT_JOB_US, git_us),
            (WATCH_RESTARTS, restarts),
            (FOOTPRINT_KB, footprint),
        ];
        let mut snapshot = snap(at, boot_s, build, &counters);
        snapshot.histograms = vec![
            (H_CONTEXT.to_owned(), context),
            (H_GIT.to_owned(), git),
            (H_REFRESH.to_owned(), refresh),
        ];
        snapshots.push(snapshot);
    }

    let commands = [
        ("git status", 0),
        ("ls -la", 0),
        ("cd src", 0),
        ("vim src/report.rs", 0),
        ("make build", 1),
        ("gti status", 127),
        (
            "cargo test -p flazsh-metrics --all-features -- --nocapture",
            0,
        ),
        ("rg --type rust retype_window_policy_for_history_rows", 0),
    ];
    let mut rows = Vec::new();
    for day in 0..30 {
        for _ in 0..120 {
            let (argv, exit) = commands[rng.below(commands.len() as u64) as usize];
            let exit = match (exit, rng.below(10)) {
                (0, 0) => Some(1),
                (1, 0..=5) => Some(0),
                (0, 9) => Some(130),
                (code, _) => Some(code),
            };
            rows.push(Row {
                session: 1 + rng.below(3) as i64,
                start: start + day * DAY + rng.below(DAY as u64 - 10) as i64,
                duration: rng.below(4) as i64,
                exit,
                argv: argv.to_owned(),
            });
        }
    }
    (snapshots, rows, end - 60)
}

#[test]
fn committed_fixture_matches_the_synthetic_run() {
    let dir = Scratch::new("fixture");
    let (snapshots, rows, now) = synthetic_run();
    let path = history_db(&dir.0, &rows);
    let history = load(&path, BASE_DAY * DAY - DAY, now + 60, 0);
    let dashboard = build(&snapshots, &history, now * 1000, 0, "example");

    assert_eq!(dashboard.days.len(), 30);
    assert_eq!(dashboard.releases.len(), 3);
    assert_eq!(dashboard.kpis.len(), 8);
    assert!(dashboard
        .areas
        .iter()
        .any(|area| area.id == "prompt-latency"));
    assert!(dashboard
        .areas
        .iter()
        .any(|area| area.id == "memory-growth"));
    assert!(dashboard
        .areas
        .windows(2)
        .all(|pair| pair[0].impact_s_week >= pair[1].impact_s_week));

    let json = serde_json::to_string_pretty(&dashboard).unwrap() + "\n";
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dashboard.json");
    std::fs::write(&fixture, &json).unwrap();
    let back: Dashboard = serde_json::from_str(&json).unwrap();
    assert_eq!(back, dashboard);
}

#[test]
fn utility_counters_persist_across_boots() {
    let base = BASE_DAY * DAY;
    // Eligible is all-time: the boot change must not restart its count.
    let snapshots = [
        snap(base + 3600, base, "b1", &[(ELIGIBLE, 100)]),
        snap(base + 7200, base, "b1", &[(ELIGIBLE, 110)]),
        snap(base + 10_800, base + 9000, "b1", &[(ELIGIBLE, 115)]),
        // A drop inside the persistent series is skipped; the next interval is taken from it.
        snap(base + 14_400, base + 9000, "b1", &[(ELIGIBLE, 105)]),
        snap(base + 18_000, base + 9000, "b1", &[(ELIGIBLE, 120)]),
    ];
    let dashboard = build(
        &snapshots,
        &HistoryAgg::default(),
        (base + 20_000) * 1000,
        0,
        "example",
    );
    // 10 (boot A) + 5 (boot B) + skipped drop + 15 = 30, never 125 from a boot-B baseline.
    assert_eq!(dashboard.days[0].eligible, 30);
}

#[test]
fn a_snapshot_without_utility_counters_is_not_read_as_zeros() {
    let base = BASE_DAY * DAY;
    let snapshots = [
        snap(base + 3600, base, "b1", &[(ELIGIBLE, 5000)]),
        // The daemon could not read the utility table in time: no utility counters at all.
        snap(base + 7200, base, "b1", &[]),
        snap(base + 10_800, base, "b1", &[(ELIGIBLE, 5010)]),
    ];
    let dashboard = build(
        &snapshots,
        &HistoryAgg::default(),
        (base + 20_000) * 1000,
        0,
        "example",
    );
    assert_eq!(dashboard.days[0].eligible, 10);
}

fn with_histogram(mut snapshot: Snapshot, bucket: usize, count: u64) -> Snapshot {
    let mut histogram = Histogram::default();
    histogram.buckets[bucket] = count;
    snapshot.histograms = vec![("context_prep".to_owned(), histogram)];
    snapshot
}

#[test]
fn live_snapshot_without_histograms_is_no_delta_not_a_reset() {
    let base = BASE_DAY * DAY;
    let snapshots = [
        with_histogram(
            snap(base + 3600, base, "b1", &[(WATCH_RESTARTS, 10)]),
            5,
            10,
        ),
        // The live reading: counters only, no histograms.
        snap(base + 7200, base, "live", &[(WATCH_RESTARTS, 14)]),
        with_histogram(
            snap(base + 10_800, base, "b1", &[(WATCH_RESTARTS, 20)]),
            5,
            25,
        ),
    ];
    let dashboard = build(
        &snapshots,
        &HistoryAgg::default(),
        (base + 20_000) * 1000,
        0,
        "example",
    );
    // Counters: 10 first, then 4 and 6 across the live reading; none of it is a reset.
    assert_eq!(dashboard.days[0].watch_restarts, 20);
    // Latency: 10 from the first snapshot, then 15 from the last stored baseline; the live
    // reading adds no samples and does not replace the baseline.
    let context = dashboard
        .latency
        .iter()
        .find(|stat| stat.name == "context_prep")
        .expect("context_prep latency");
    assert_eq!(context.buckets[5], 25);
}

#[test]
fn a_live_reading_never_marks_a_release() {
    let base = BASE_DAY * DAY;
    let snapshots = [
        snap(base + 3600, base, "b1", &[]),
        // Restart on the same build; the dashboard's live reading has no stored name yet.
        snap(
            base + 7200,
            base + 7000,
            flazsh_metrics::model::LIVE_BUILD,
            &[],
        ),
        snap(base + 10_800, base + 7000, "b1", &[]),
        snap(base + 14_400, base + 7000, "b2", &[]),
    ];
    let dashboard = build(
        &snapshots,
        &HistoryAgg::default(),
        (base + 20_000) * 1000,
        0,
        "example",
    );
    let builds: Vec<&str> = dashboard
        .releases
        .iter()
        .map(|r| r.build.as_str())
        .collect();
    assert_eq!(builds, ["b2"]);
}
