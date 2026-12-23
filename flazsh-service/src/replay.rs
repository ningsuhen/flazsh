//! Offline replay of the suggestion ranker over a copy of the history, for
//! evaluation only: it never writes and never runs in the daemon.
//!
//! Commands from the last `days` are replayed in time order. For each sampled
//! run, the catalog is the one the daemon would have built at the start of that
//! day, and the context evidence comes only from rows before the run, with the
//! previous commands taken from the same shell session. The ranker is asked for
//! a suggestion after each prefix length; the report holds counts only, never
//! command text. The project label is the live one for the run's directory
//! (`flazsh_context_labels`), as the daemon's context would carry it.
use crate::context::{evidence_before, evidence_before_in, Context, RecentCommand, Window};
use flazsh_history::{
    suggest::{Catalog, Gate, GATE_SIGNALS, POLICY_VERSION},
    History,
};
use rusqlite::{Connection, OpenFlags};
use std::{collections::HashMap, path::Path, sync::Arc};

#[derive(Debug, Clone)]
pub struct Options {
    /// Replay the newest `days` of history.
    pub days: i64,
    /// Evenly spaced runs to score (each costs one evidence pass).
    pub samples: usize,
    /// Prefix lengths, in characters.
    pub prefixes: Vec<usize>,
    /// Write one numeric row per shown suggestion (features and whether it was
    /// right) for fitting a show gate. Numbers only, never command text.
    pub features: Option<std::path::PathBuf>,
    /// Apply the show gate, as the daemon does.
    pub gate: bool,
    /// Keep every suggestion's gate signals and outcome in the report, for `refit`.
    pub rows: bool,
    /// Replay only the runs of the command typed most often in the window among those of
    /// at least this many characters. The command is never reported, only counts.
    pub top_long: Option<usize>,
    /// Load the evidence sample once for all runs instead of one query per run. The same
    /// evidence either way; false is the reference the tests compare against.
    pub windowed: bool,
    /// Keep each run's gate rows here, keyed by run id and policy version, and replay only
    /// runs not in it. Needs `rows`. A run's rows never change once computed, so a cached
    /// replay returns the same rows; the per-prefix statistics then cover computed runs only.
    pub cache: Option<std::path::PathBuf>,
    /// Which ranker built the cached rows: the cache is read only when this matches the one
    /// that wrote it. Ranker code changes without a policy bump, so callers pass the identity
    /// of the running binary ([`build_identity`]).
    pub identity: String,
    /// Pick the runs whose id is a multiple of a power-of-two stride, not every n-th run of
    /// the window: the same runs on the next day, so the cache holds them.
    pub stable_sample: bool,
}

/// One suggestion as the gate saw it: when it ran, its signals, and whether it was right.
#[derive(Debug, Clone)]
pub struct GateRow {
    pub started: i64,
    pub signals: [f64; GATE_SIGNALS],
    pub right: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PrefixStats {
    /// Runs long enough to have this prefix and something after it.
    pub cases: u64,
    /// The ranker had a suggestion, before the show gate.
    pub ghosts: u64,
    /// That suggestion was exactly the command that ran.
    pub ghosts_right: u64,
    /// A suggestion was shown (after the gate, when it is on).
    pub shown: u64,
    /// The suggestion was exactly the command that ran.
    pub correct: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub holdout_runs: u64,
    pub scored_runs: u64,
    pub by_prefix: Vec<(usize, PrefixStats)>,
    /// Characters typed in total by the scored runs.
    pub typed: u64,
    /// Characters a user would not have typed, accepting the first correct
    /// suggestion among the prefix lengths.
    pub saved: u64,
    /// Every suggestion, gate or not, when `Options::rows` is set.
    pub rows: Vec<GateRow>,
}

struct Run {
    id: i64,
    session: Option<i64>,
    text: Vec<u8>,
    directory: Vec<u8>,
    started: i64,
}

/// The first `count` characters of `text` as bytes, or None if it has no more than that.
/// Project labels, longest root first, so a nested project wins over its parent.
fn project_labels(read: &Connection) -> Vec<(Vec<u8>, String)> {
    let mut labels: Vec<(Vec<u8>, String)> = read
        .prepare("SELECT project_root,project_type FROM flazsh_context_labels")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get(1)?)))?
                .collect()
        })
        .unwrap_or_default();
    labels.sort_by_key(|(root, _)| std::cmp::Reverse(root.len()));
    labels
}

fn project_of<'a>(
    labels: &'a [(Vec<u8>, String)],
    directory: &[u8],
) -> Option<&'a (Vec<u8>, String)> {
    labels.iter().find(|(root, _)| {
        directory.starts_with(root)
            && (directory.len() == root.len() || directory.get(root.len()) == Some(&b'/'))
    })
}

/// The runs of the command run most often among those of at least `minimum` characters.
fn only_top_long(runs: Vec<Run>, minimum: usize) -> Vec<Run> {
    let mut counts: std::collections::HashMap<&[u8], u64> = std::collections::HashMap::new();
    for run in &runs {
        if run.text.len() >= minimum {
            *counts.entry(&run.text).or_default() += 1;
        }
    }
    let top = counts
        .into_iter()
        .max_by_key(|(text, count)| (*count, std::cmp::Reverse(*text)))
        .map(|(text, _)| text.to_vec());
    match top {
        Some(top) => runs.into_iter().filter(|run| run.text == top).collect(),
        None => Vec::new(),
    }
}

fn prefix(text: &[u8], count: usize) -> Option<&[u8]> {
    let text_str = std::str::from_utf8(text).ok()?;
    let end = text_str.char_indices().nth(count).map(|(index, _)| index)?;
    Some(&text[..end])
}

pub fn evaluate(path: &Path, options: &Options) -> Result<Report, Box<dyn std::error::Error>> {
    let history = History::open_readonly(path)?;
    let read = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let newest: i64 = read.query_row(
        "SELECT COALESCE(MAX(start_time),0) FROM history",
        [],
        |row| row.get(0),
    )?;
    let start = newest - options.days * 86400;
    let mut statement = read.prepare(
        "SELECT h.id,h.session,c.argv,p.dir,h.start_time FROM history h
         JOIN commands c ON c.id=h.command_id JOIN places p ON p.id=h.place_id
         WHERE h.start_time>=?1 AND c.argv IS NOT NULL ORDER BY h.start_time,h.id",
    )?;
    let runs: Vec<Run> = statement
        .query_map([start], |row| {
            Ok(Run {
                id: row.get(0)?,
                session: row.get(1)?,
                text: row.get_ref(2)?.as_bytes()?.to_vec(),
                directory: row
                    .get_ref(3)?
                    .as_bytes_or_null()?
                    .unwrap_or_default()
                    .to_vec(),
                started: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(statement);
    let runs = match options.top_long {
        Some(minimum) => only_top_long(runs, minimum),
        None => runs,
    };
    let mut report = Report {
        holdout_runs: runs.len() as u64,
        by_prefix: options
            .prefixes
            .iter()
            .map(|&length| (length, PrefixStats::default()))
            .collect(),
        ..Report::default()
    };
    if runs.is_empty() || options.samples == 0 {
        return Ok(report);
    }
    let step = (runs.len() / options.samples).max(1);
    let chosen: Vec<&Run> = if options.stable_sample {
        let stride = runs
            .len()
            .div_ceil(options.samples)
            .max(1)
            .next_power_of_two() as i64;
        runs.iter().filter(|run| run.id % stride == 0).collect()
    } else {
        runs.iter().step_by(step).take(options.samples).collect()
    };
    let mut cached = match (&options.cache, options.rows) {
        (Some(path), true) => read_cache(path, &options.prefixes, &options.identity),
        _ => HashMap::new(),
    };
    let wanted: Vec<i64> = chosen
        .iter()
        .map(|run| run.id)
        .filter(|id| !cached.contains_key(id))
        .collect();
    let window = match (options.windowed, wanted.iter().min(), wanted.iter().max()) {
        (true, Some(&lowest), Some(&highest)) => Some(Window::load(
            &read,
            lowest,
            highest,
            crate::context::MAX_ROWS,
        )?),
        _ => None,
    };
    let mut kept: Vec<(i64, Vec<GateRow>)> = Vec::new();
    let recents = match (options.windowed, wanted.iter().min()) {
        (true, Some(&lowest)) => Some(Recents::load(&read, (lowest - 20_000).max(0))?),
        _ => None,
    };
    let mut recent_statement = read.prepare(
        "SELECT c.argv,h.exit_status FROM history h JOIN commands c ON c.id=h.command_id
         WHERE h.session=?1 AND h.id<?2 ORDER BY h.id DESC LIMIT 8",
    )?;
    let mut cutoff_statement =
        read.prepare("SELECT COALESCE(MAX(id),0) FROM history WHERE start_time<?1")?;
    let labels = project_labels(&read);
    let mut catalog: Option<(i64, Arc<Catalog>)> = None;
    let mut features = match &options.features {
        Some(path) => {
            let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
            use std::io::Write;
            writeln!(
                file,
                "prefix,score,gap,candidates,contextual,remaining,correct"
            )?;
            Some(file)
        }
        None => None,
    };
    for run in chosen {
        if let Some(rows) = cached.remove(&run.id) {
            report.rows.extend(rows.iter().cloned());
            kept.push((run.id, rows));
            continue;
        }
        let rows_before = report.rows.len();
        let day = run.started.div_euclid(86400) * 86400;
        if catalog.as_ref().map(|(at, _)| *at) != Some(day) {
            let cutoff: i64 = cutoff_statement.query_row([day], |row| row.get(0))?;
            let usage = history.usage_as_of(cutoff, day)?;
            catalog = Some((day, Catalog::new(day as u64, day, usage)));
        }
        let (_, built) = catalog.as_ref().expect("catalog for this day");
        let recent: Vec<RecentCommand> = match run.session {
            Some(session) => match recents
                .as_ref()
                .and_then(|index| index.before(session, run.id))
            {
                Some(recent) => recent,
                None => {
                    let mut recent: Vec<RecentCommand> = recent_statement
                        .query_map(rusqlite::params![session, run.id], |row| {
                            Ok(RecentCommand {
                                command: row.get_ref(0)?.as_bytes()?.to_vec(),
                                exit_status: row.get(1)?,
                            })
                        })?
                        .collect::<rusqlite::Result<_>>()?;
                    recent.reverse();
                    recent
                }
            },
            None => Vec::new(),
        };
        let project = project_of(&labels, &run.directory);
        let context = Context {
            directory: run.directory.clone(),
            project_root: project.map(|(root, _)| root.clone()),
            project_type: project.map(|(_, kind)| kind.clone()),
            recent,
        };
        let evidence = match &window {
            Some(window) => evidence_before_in(&read, window, &context, run.id, run.started)?,
            None => evidence_before(&read, &context, run.id, run.started)?,
        };
        let snapshot = built.prepare(1, &evidence);
        report.scored_runs += 1;
        let characters =
            std::str::from_utf8(&run.text).map_or(run.text.len(), |text| text.chars().count());
        report.typed += characters as u64;
        let mut saved = 0;
        for (length, stats) in &mut report.by_prefix {
            let Some(typed) = prefix(&run.text, *length) else {
                continue;
            };
            stats.cases += 1;
            let suggestion = snapshot.suggest(typed);
            if let Some(suggestion) = &suggestion {
                stats.ghosts += 1;
                stats.ghosts_right += u64::from(&*suggestion.text == run.text.as_slice());
            }
            if options.rows {
                if let Some(suggestion) = &suggestion {
                    report.rows.push(GateRow {
                        started: run.started,
                        signals: suggestion.gate_signals(typed),
                        right: &*suggestion.text == run.text.as_slice(),
                    });
                }
            }
            if let Some(suggestion) = suggestion.filter(|suggestion| {
                !options.gate
                    || Gate::DEFAULT.probability(&suggestion.gate_signals(typed))
                        >= Gate::DEFAULT.threshold
            }) {
                stats.shown += 1;
                let right = &*suggestion.text == run.text.as_slice();
                if let Some(file) = features.as_mut() {
                    use std::io::Write;
                    let remaining = suggestion.text.len().saturating_sub(typed.len());
                    writeln!(
                        file,
                        "{length},{:.4},{:.4},{},{},{remaining},{}",
                        suggestion.score,
                        suggestion.gap.min(99.0),
                        suggestion.candidates,
                        u8::from(suggestion.contextual),
                        u8::from(right),
                    )?;
                }
                if right {
                    stats.correct += 1;
                    if saved == 0 {
                        saved = characters - *length;
                    }
                }
            }
        }
        report.saved += saved as u64;
        if options.cache.is_some() {
            kept.push((run.id, report.rows[rows_before..].to_vec()));
        }
    }
    if let (Some(path), true) = (&options.cache, options.rows) {
        write_cache(path, &kept, &options.prefixes, &options.identity)?;
    }
    Ok(report)
}

/// The commands each session ran, loaded once from row `floor` on: a run's eight previous
/// commands come from here, not from a scan of the history per run (it has no index on session).
/// A history row of a session: id, command, exit status.
type Ran = (i64, Vec<u8>, Option<i32>);

struct Recents {
    /// Sessions with a row older than `floor`: only theirs can be short of rows.
    older: std::collections::HashSet<i64>,
    /// Per session, by id ascending: (id, command, exit status).
    by_session: HashMap<i64, Vec<Ran>>,
}

impl Recents {
    fn load(read: &Connection, floor: i64) -> rusqlite::Result<Self> {
        let mut statement = read.prepare(
            "SELECT h.id,h.session,c.argv,h.exit_status FROM history h
             JOIN commands c ON c.id=h.command_id WHERE h.id>=?1 AND h.session IS NOT NULL
             ORDER BY h.id",
        )?;
        let mut by_session: HashMap<i64, Vec<_>> = HashMap::new();
        let mut rows = statement.query([floor])?;
        while let Some(row) = rows.next()? {
            let Some(command) = row.get_ref(2)?.as_bytes_or_null()? else {
                continue;
            };
            by_session.entry(row.get(1)?).or_default().push((
                row.get(0)?,
                command.to_vec(),
                row.get(3)?,
            ));
        }
        let older = read
            .prepare("SELECT DISTINCT session FROM history WHERE id<?1 AND session IS NOT NULL")?
            .query_map([floor], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self { older, by_session })
    }

    /// The session's last eight commands before row `before`, oldest first, as the query gives
    /// them; None when the loaded rows may be missing older ones the query would find.
    fn before(&self, session: i64, before: i64) -> Option<Vec<RecentCommand>> {
        let rows = self.by_session.get(&session).map_or(&[][..], Vec::as_slice);
        let end = rows.partition_point(|(id, ..)| *id < before);
        let from = end.saturating_sub(8);
        if end - from < 8 && self.older.contains(&session) {
            return None;
        }
        Some(
            rows[from..end]
                .iter()
                .map(|(_, command, exit_status)| RecentCommand {
                    command: command.clone(),
                    exit_status: *exit_status,
                })
                .collect(),
        )
    }
}

/// SHA-256 of the running executable: any rebuild or deploy changes it. None when it cannot be
/// read, and then nothing is cached.
pub fn build_identity() -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(std::env::current_exe().ok()?).ok()?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).ok()?;
    Some(
        hash.finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

fn cache_header(prefixes: &[usize], identity: &str) -> String {
    let prefixes: Vec<String> = prefixes.iter().map(usize::to_string).collect();
    format!(
        "gate-rows policy {} signals {GATE_SIGNALS} prefixes {} build {identity}",
        POLICY_VERSION,
        prefixes.join(",")
    )
}

/// The rows of earlier replays by run id. Anything unreadable or from another policy is no
/// cache: the runs are replayed. Counts and numbers only; no command text is stored.
fn read_cache(path: &Path, prefixes: &[usize], identity: &str) -> HashMap<i64, Vec<GateRow>> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let mut lines = text.lines();
    if lines.next() != Some(cache_header(prefixes, identity).as_str()) {
        return HashMap::new();
    }
    let mut cache = HashMap::new();
    while let Some(line) = lines.next() {
        let mut parts = line.split(' ');
        let (Some("r"), Some(id), Some(count)) = (parts.next(), parts.next(), parts.next()) else {
            return HashMap::new();
        };
        let (Ok(id), Ok(count)) = (id.parse::<i64>(), count.parse::<usize>()) else {
            return HashMap::new();
        };
        let mut rows = Vec::with_capacity(count);
        for _ in 0..count {
            let Some(row) = lines.next().and_then(parse_row) else {
                return HashMap::new();
            };
            rows.push(row);
        }
        cache.insert(id, rows);
    }
    cache
}

fn parse_row(line: &str) -> Option<GateRow> {
    let mut parts = line.split(' ');
    let started = parts.next()?.parse().ok()?;
    let right = parts.next()? == "1";
    let mut signals = [0.0; GATE_SIGNALS];
    for signal in &mut signals {
        *signal = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(GateRow {
        started,
        signals,
        right,
    })
}

/// Atomically replace the cache with the runs of this replay (older ones drop out).
fn write_cache(
    path: &Path,
    runs: &[(i64, Vec<GateRow>)],
    prefixes: &[usize],
    identity: &str,
) -> std::io::Result<()> {
    use std::fmt::Write;
    let mut text = cache_header(prefixes, identity);
    text.push('\n');
    for (id, rows) in runs {
        let _ = writeln!(text, "r {id} {}", rows.len());
        for row in rows {
            let _ = write!(text, "{} {}", row.started, u8::from(row.right));
            for signal in row.signals {
                let _ = write!(text, " {signal}");
            }
            text.push('\n');
        }
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    std::fs::write(&temporary, text)?;
    std::fs::rename(temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_takes_the_label_of_its_nearest_project_root() {
        let mut labels = vec![
            (b"/w/app".to_vec(), "node".to_string()),
            (b"/w/app/crates/core".to_vec(), "rust".to_string()),
        ];
        labels.sort_by_key(|(root, _)| std::cmp::Reverse(root.len()));
        let kind = |directory: &[u8]| project_of(&labels, directory).map(|(_, kind)| kind.as_str());
        assert_eq!(kind(b"/w/app/crates/core/src"), Some("rust"));
        assert_eq!(kind(b"/w/app/web"), Some("node"));
        assert_eq!(kind(b"/w/app"), Some("node"));
        assert_eq!(
            kind(b"/w/application"),
            None,
            "a root matches whole path segments only"
        );
        assert_eq!(kind(b"/elsewhere"), None);
    }

    #[test]
    fn prefixes_count_characters_not_bytes_and_need_something_after() {
        assert_eq!(prefix(b"git status", 3), Some(&b"git"[..]));
        assert_eq!(prefix("ls é".as_bytes(), 3), Some("ls ".as_bytes()));
        assert_eq!(prefix(b"ls", 2), None);
        assert_eq!(prefix(b"ls", 5), None);
    }

    /// Three days of runs in two sessions, enough for catalogs and evidence to differ per run.
    fn synthetic(path: &Path) {
        let history = flazsh_history::History::open(path).unwrap();
        drop(history);
        let write = Connection::open(path).unwrap();
        for (id, dir) in [(1, "/w/app"), (2, "/w/lib")] {
            write
                .execute("INSERT INTO places VALUES (?1, 'h', ?2)", (id, dir))
                .unwrap();
        }
        for id in 1..=12 {
            write
                .execute(
                    "INSERT INTO commands VALUES (?1, ?2)",
                    (id, format!("cargo build --package crate{id}")),
                )
                .unwrap();
        }
        let mut state = 7u64;
        for id in 1..=360i64 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let pick = (state >> 33) as i64;
            write
                .execute(
                    "INSERT INTO history VALUES (?1, ?2, ?3, ?4, 0, ?5, 1)",
                    (
                        id,
                        1 + id % 2,
                        1 + pick % 12,
                        1 + (pick / 12) % 2,
                        1_000_000 + id * 600,
                    ),
                )
                .unwrap();
        }
    }

    fn options(path: Option<std::path::PathBuf>, windowed: bool) -> Options {
        with_identity(path, windowed, "build-a")
    }

    fn with_identity(path: Option<std::path::PathBuf>, windowed: bool, identity: &str) -> Options {
        Options {
            days: 30,
            samples: 100,
            prefixes: vec![1, 3, 6],
            features: None,
            gate: false,
            rows: true,
            top_long: None,
            windowed,
            cache: path,
            identity: identity.into(),
            stable_sample: true,
        }
    }

    fn bits(report: &Report) -> Vec<(i64, Vec<u64>, bool)> {
        report
            .rows
            .iter()
            .map(|row| {
                (
                    row.started,
                    row.signals.iter().map(|signal| signal.to_bits()).collect(),
                    row.right,
                )
            })
            .collect()
    }

    #[test]
    fn windowed_and_cached_replays_give_the_rows_of_the_plain_one() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".tmp")
            .join(format!("replay-rows-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let history = directory.join("history.db");
        synthetic(&history);
        let cache = directory.join("history.db.gate.rows");
        let identity = build_identity().expect("the test binary is readable");
        assert_eq!(identity.len(), 64);

        let plain = evaluate(&history, &options(None, false)).unwrap();
        assert!(plain.rows.len() > 100, "{}", plain.rows.len());
        let windowed = evaluate(&history, &options(None, true)).unwrap();
        assert_eq!(bits(&windowed), bits(&plain));

        // Cold: computes and writes the cache. Warm: reads every run back, computing none.
        let cold = evaluate(&history, &options(Some(cache.clone()), true)).unwrap();
        assert_eq!(bits(&cold), bits(&plain));
        let warm = evaluate(&history, &options(Some(cache.clone()), true)).unwrap();
        assert_eq!(bits(&warm), bits(&plain));
        assert_eq!(warm.scored_runs, 0, "a warm replay computes nothing");
        assert!(cold.scored_runs > 0);
        let written = std::fs::read_to_string(&cache).unwrap();

        // Another build of the ranker is no cache either, and its rows replace the old ones.
        let rebuilt = evaluate(
            &history,
            &with_identity(Some(cache.clone()), true, "build-b"),
        )
        .unwrap();
        assert_eq!(bits(&rebuilt), bits(&plain));
        assert!(rebuilt.scored_runs > 0);
        let after = evaluate(
            &history,
            &with_identity(Some(cache.clone()), true, "build-b"),
        )
        .unwrap();
        assert_eq!(after.scored_runs, 0);
        std::fs::write(&cache, &written).unwrap();

        // A cache from another policy or prefix list is no cache.
        std::fs::write(&cache, written.replacen("policy", "policy 9000 was", 1)).unwrap();
        let stale = evaluate(&history, &options(Some(cache.clone()), true)).unwrap();
        assert_eq!(bits(&stale), bits(&plain));
        assert!(stale.scored_runs > 0);
        assert_eq!(std::fs::read_to_string(&cache).unwrap(), written);

        // Newer runs: only they are computed; the old ones come from the cache.
        let write = Connection::open(&history).unwrap();
        for id in 361..=400i64 {
            write
                .execute(
                    "INSERT INTO history VALUES (?1, 1, 1, 1, 0, ?2, 1)",
                    (id, 1_000_000 + id * 600),
                )
                .unwrap();
        }
        drop(write);
        let grown = evaluate(&history, &options(Some(cache), true)).unwrap();
        let reference = evaluate(&history, &options(None, false)).unwrap();
        assert_eq!(bits(&grown), bits(&reference));
        assert!(grown.scored_runs > 0 && grown.scored_runs < reference.scored_runs);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recent_commands_from_memory_are_the_ones_the_query_finds() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".tmp")
            .join(format!("replay-recents-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let history = directory.join("history.db");
        synthetic(&history);
        let read = Connection::open(&history).unwrap();
        let mut query = read
            .prepare(
                "SELECT c.argv,h.exit_status FROM history h JOIN commands c ON c.id=h.command_id
                 WHERE h.session=?1 AND h.id<?2 ORDER BY h.id DESC LIMIT 8",
            )
            .unwrap();
        for floor in [0, 100] {
            let recents = Recents::load(&read, floor).unwrap();
            let (mut answered, mut declined) = (0, 0);
            for id in 1..=361i64 {
                let session = 1 + id % 2;
                let mut expected: Vec<RecentCommand> = query
                    .query_map([session, id], |row| {
                        Ok(RecentCommand {
                            command: row.get_ref(0)?.as_bytes()?.to_vec(),
                            exit_status: row.get(1)?,
                        })
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                expected.reverse();
                match recents.before(session, id) {
                    Some(found) => {
                        assert_eq!(found, expected, "floor {floor} id {id}");
                        answered += 1;
                    }
                    None => declined += 1,
                }
            }
            assert!(answered > 200, "{answered}");
            // Early runs would need rows older than the floor: the query answers them.
            assert_eq!(declined > 0, floor > 0);
        }
        drop(query);
        drop(read);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
