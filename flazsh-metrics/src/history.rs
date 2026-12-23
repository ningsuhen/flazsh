//! Privacy-safe aggregates over the history database. Used by the dashboard.
//!
//! Rule: nothing leaves this module but counts, durations, dates and the program
//! (first word of argv). Full command lines never reach the dashboard.
//!
//! The history file is opened read-only. Its `history.start_time` is unix seconds.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, OpenFlags};

/// Exit statuses that are interrupts, not failures (SIGINT, and 148 from the same family).
const INTERRUPTS: [i64; 2] = [130, 148];
/// The shell found no such command.
const NOT_FOUND: i64 = 127;
/// A failure followed by another command in the same session this soon is a retype.
const RETYPE_WINDOW_S: i64 = 60;
const WEEK_S: i64 = 7 * 86_400;
/// Alias candidates: commands at least this long (bytes), run at least `ALIAS_MIN_RUNS` times.
const ALIAS_MIN_LEN: usize = 40;
const ALIAS_MIN_RUNS: u64 = 3;
/// A program word longer than this is not a program name.
const MAX_PROGRAM_LEN: usize = 32;
/// What a word that is not a program name, or a name that never ran, is reported as.
pub const UNKNOWN: &str = "(unknown)";
/// A name that never succeeded is shown only after this many runs: one-off typed text (a
/// pasted secret answered by "command not found") must never become a program name.
const MIN_RUNS_UNPROVEN: u64 = 3;
const DAY_S: i64 = 86_400;

/// One row per (local day, program).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProgramDay {
    /// Local day index: days since 1970-01-01 in the requested UTC offset.
    pub day: i64,
    /// Program name (first word of the command).
    pub program: String,
    /// Commands run (count).
    pub runs: u64,
    /// Runs that exited non-zero (count).
    pub failures: u64,
    /// Runs that failed with "command not found" (count).
    pub not_found: u64,
    /// Failures that were followed by another command in the same session within 60 s.
    pub retyped: u64,
    /// Total wall time across runs (milliseconds).
    pub total_ms: u64,
}

/// Commands at least 40 bytes long, run 3+ times in the last 7 days, grouped by program.
#[derive(Debug, Clone, PartialEq)]
pub struct AliasCandidates {
    /// Program name (first word of the command).
    pub program: String,
    /// Distinct long commands for this program.
    pub commands: u64,
    /// Their runs in the last 7 days.
    pub runs: u64,
    /// Mean command length in bytes.
    pub mean_len: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
/// Aggregates scanned from the shell history.
pub struct HistoryAgg {
    /// Per-day, per-program totals.
    pub program_days: Vec<ProgramDay>,
    /// Programs with repeated long commands worth aliasing.
    pub aliases: Vec<AliasCandidates>,
}

/// The previous row of the scan, to decide retypes.
struct Previous {
    session: Option<i64>,
    end: i64,
    failed: bool,
    key: (i64, String),
}

impl HistoryAgg {
    /// Scan the history from `since_ms` (unix ms). Days are local to `utc_offset_s`; the
    /// alias window is the 7 days before `now_ms`.
    pub fn load(path: &Path, since_ms: i64, now_ms: i64, utc_offset_s: i32) -> Result<Self> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let offset = i64::from(utc_offset_s);
        let since_s = since_ms.div_euclid(1000);
        let alias_since_s = now_ms.div_euclid(1000) - WEEK_S;
        let mut statement = connection.prepare(
            "SELECT h.session, h.start_time, h.duration, h.exit_status, c.argv
             FROM history h JOIN commands c ON c.id = h.command_id
             WHERE h.start_time >= ?1 ORDER BY h.session, h.start_time, h.id",
        )?;
        let mut rows = statement.query([since_s])?;
        let mut days: BTreeMap<(i64, String), ProgramDay> = BTreeMap::new();
        // Long commands of the alias window, as argv → runs. Text stays inside this function.
        let mut recent: BTreeMap<String, u64> = BTreeMap::new();
        let mut previous: Option<Previous> = None;
        while let Some(row) = rows.next()? {
            let session = row.get::<_, Option<i64>>(0)?;
            let Some(start) = row.get::<_, Option<i64>>(1)? else {
                continue;
            };
            let duration = row.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0);
            let exit = row.get::<_, Option<i64>>(3)?;
            // zsh records raw bytes: a command that is not UTF-8 is counted, decoded lossily.
            let argv = match row.get_ref(4)? {
                rusqlite::types::ValueRef::Text(bytes) | rusqlite::types::ValueRef::Blob(bytes) => {
                    String::from_utf8_lossy(bytes).into_owned()
                }
                _ => String::new(),
            };
            let failed = exit.is_some_and(|code| code != 0 && !INTERRUPTS.contains(&code));
            let day = (start + offset).div_euclid(DAY_S);
            let key = (day, program_of(&argv).to_owned());

            if let Some(prior) = previous.take() {
                if prior.failed && prior.session == session && start - prior.end <= RETYPE_WINDOW_S
                {
                    days.entry(prior.key).or_default().retyped += 1;
                }
            }
            let entry = days.entry(key.clone()).or_default();
            entry.runs += 1;
            entry.failures += u64::from(failed);
            entry.not_found += u64::from(exit == Some(NOT_FOUND));
            entry.total_ms += duration as u64 * 1000;
            previous = Some(Previous {
                session,
                end: start + duration,
                failed,
                key,
            });

            if start >= alias_since_s && argv.len() >= ALIAS_MIN_LEN {
                *recent.entry(argv).or_default() += 1;
            }
        }

        // A name is shown only once proven: it succeeded at least once, or recurred.
        let mut proof: BTreeMap<&str, (u64, bool)> = BTreeMap::new();
        for ((_, program), row) in &days {
            let slot = proof.entry(program.as_str()).or_default();
            slot.0 += row.runs;
            slot.1 |= row.runs > row.failures;
        }
        let proven: std::collections::BTreeSet<String> = proof
            .into_iter()
            .filter(|(program, (runs, ok))| {
                *program != UNKNOWN && (*ok || *runs >= MIN_RUNS_UNPROVEN)
            })
            .map(|(program, _)| program.to_owned())
            .collect();
        let mut merged: BTreeMap<(i64, String), ProgramDay> = BTreeMap::new();
        for ((day, program), row) in days {
            let program = if proven.contains(&program) {
                program
            } else {
                UNKNOWN.to_owned()
            };
            let slot = merged.entry((day, program)).or_default();
            slot.runs += row.runs;
            slot.failures += row.failures;
            slot.not_found += row.not_found;
            slot.retyped += row.retyped;
            slot.total_ms += row.total_ms;
        }
        let program_days = merged
            .into_iter()
            .map(|((day, program), mut row)| {
                row.day = day;
                row.program = program;
                row
            })
            .collect();

        // program → (distinct commands, runs, summed length)
        let mut grouped: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
        for (argv, runs) in recent.iter().filter(|(_, runs)| **runs >= ALIAS_MIN_RUNS) {
            let program = program_of(argv);
            let program = if proven.contains(program) {
                program
            } else {
                UNKNOWN
            };
            let slot = grouped.entry(program.to_owned()).or_default();
            slot.0 += 1;
            slot.1 += runs;
            slot.2 += argv.len() as u64;
        }
        let aliases = grouped
            .into_iter()
            .map(|(program, (commands, runs, length))| AliasCandidates {
                program,
                commands,
                runs,
                mean_len: length as f64 / commands as f64,
            })
            .collect();

        Ok(Self {
            program_days,
            aliases,
        })
    }
}

/// The program of a command line: the basename of the first word after leading
/// `NAME=value` words (a typed path would carry the user's home). Anything that does not
/// look like a program name (`[A-Za-z0-9._+-]`, at most 32 bytes) is [`UNKNOWN`].
pub fn program_of(argv: &str) -> &str {
    let mut words = argv.split_whitespace().peekable();
    while words.next_if(|word| is_assignment(word)).is_some() {}
    let word = words.next().unwrap_or("");
    let name = word.rsplit('/').next().unwrap_or("");
    let plausible = !name.is_empty()
        && name.len() <= MAX_PROGRAM_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
    if plausible {
        name
    } else {
        UNKNOWN
    }
}

fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}
