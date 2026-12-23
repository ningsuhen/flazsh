//! Replay the failure-hint engine over a copy of a history database, in order.
//! A failure is judged only on the history before it.
//!
//! `cargo run --release -p flazsh-hints --example replay -- <history.db> [mode]`
//!   (no mode)  the report: every failure followed by a success
//!   `curve`    learning on, per 50,000-run bucket, against the engine frozen after the first bucket
//!   `typos`    synthetic typos of known subcommands (recall, false fixes, silence), and what the seed adds
//!   `wrapped`  failures that run behind a precommand (`sudo`, `env`, `timeout`...): how many, how many get a hint
//! Open a copy, never the live database. The default report prints command text.

use flazsh_hints::engine::{self, Candidate, Evidence};
use flazsh_hints::learned::{Corrections, Learned, Source};
use flazsh_hints::probe::{self, PathIndex};
use flazsh_hints::seed::{self, Seed};
use flazsh_hints::vocab::Vocabulary;
use flazsh_history::pairs::{correction_pairs, Run};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Row as SqlRow};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::Path;
use std::time::Instant;

/// The pairs rule's window, in milliseconds.
const WINDOW_MS: i64 = 60_000;
const SAMPLES: usize = 15;
/// Runs per bucket of the learning curve.
const BUCKET_RUNS: usize = 50_000;

struct Row {
    session: i64,
    session_bytes: Vec<u8>,
    started: i64,
    finished: i64,
    cwd: Vec<u8>,
    text: Vec<u8>,
    exit: Option<i32>,
}

impl Row {
    /// The row as a run, or `None` while it has no exit status.
    fn run(&self) -> Option<Run<'_>> {
        Some(Run {
            session: &self.session_bytes,
            started: self.started,
            finished: self.finished,
            cwd: &self.cwd,
            text: &self.text,
            exit_status: self.exit?,
        })
    }
}

fn bytes(row: &SqlRow<'_>, index: usize) -> rusqlite::Result<Vec<u8>> {
    match row.get_ref(index)? {
        ValueRef::Text(text) | ValueRef::Blob(text) => Ok(text.to_vec()),
        _ => Ok(Vec::new()),
    }
}

/// Every history row, oldest first: the query `scan.rs` reads, without its limit.
fn load(conn: &Connection) -> rusqlite::Result<Vec<Row>> {
    conn.prepare(
        "SELECT COALESCE(h.session, 0),
                COALESCE(t.started_ms, h.start_time * 1000),
                COALESCE(t.finished_ms, (h.start_time + COALESCE(h.duration, 0)) * 1000),
                COALESCE(p.dir, ''), COALESCE(c.argv, ''), h.exit_status
         FROM history h
         JOIN commands c ON c.id = h.command_id
         LEFT JOIN places p ON p.id = h.place_id
         LEFT JOIN flazsh_timing t ON t.history_id = h.id
         ORDER BY h.id",
    )?
    .query_map([], |row| {
        let session: i64 = row.get(0)?;
        Ok(Row {
            session,
            session_bytes: session.to_string().into_bytes(),
            started: row.get(1)?,
            finished: row.get(2)?,
            cwd: bytes(row, 3)?,
            text: bytes(row, 4)?,
            exit: row.get(5)?,
        })
    })?
    .collect()
}

/// For each row, the index of the next row in its session. A row still running
/// breaks the chain, as it does in `scan.rs`.
fn successors(rows: &[Row]) -> Vec<Option<usize>> {
    let mut next = vec![None; rows.len()];
    let mut last: HashMap<i64, usize> = HashMap::new();
    for (j, row) in rows.iter().enumerate() {
        if row.exit.is_none() {
            last.remove(&row.session);
        } else if let Some(i) = last.insert(row.session, j) {
            next[i] = Some(j);
        }
    }
    next
}

/// The pairs rule's failure test: a nonzero status up to 128.
fn is_failure(exit: i32) -> bool {
    exit != 0 && exit <= 128
}

/// Walks the runs in order. Each failure followed by a success is shown to
/// `visit` with the evidence as it stood before that failure, and whether the pair
/// is a correction. Learning stops once `freeze_after` runs have been judged.
/// Returns the evidence at the end of the walk.
/// The machine's seed, read once.
fn machine_seed() -> &'static Seed {
    static SEED: std::sync::OnceLock<Seed> = std::sync::OnceLock::new();
    SEED.get_or_init(|| {
        let mut seed = Seed::from_man(&seed::man_dirs());
        seed.merge(Seed::from_path(&probe::search_path()));
        seed
    })
}

fn walk<'r>(
    rows: &'r [Row],
    next: &[Option<usize>],
    freeze_after: Option<usize>,
    path_index: &PathIndex,
    home: Option<&Path>,
    mut visit: impl FnMut(usize, &Evidence<'_>, &'r Row, &'r Row, bool),
) -> (Vocabulary, Corrections) {
    let learned = Learned::default();
    let mut vocabulary = Vocabulary::default();
    let mut corrections = Corrections::default();
    let mut previous: HashMap<i64, usize> = HashMap::new();
    let mut ordinal = 0usize;
    for (i, row) in rows.iter().enumerate() {
        let Some(run) = row.run() else {
            previous.remove(&row.session);
            continue;
        };
        let exit = run.exit_status;
        let learning = freeze_after.is_none_or(|limit| ordinal < limit);
        if let (Some(j), true) = (next[i], is_failure(exit)) {
            let next_row = &rows[j];
            if let Some(next_run) = next_row.run() {
                let fixed =
                    next_run.exit_status == 0 && next_row.started - row.finished <= WINDOW_MS;
                if fixed {
                    let correction = !correction_pairs(&[run, next_run]).is_empty();
                    let evidence = Evidence {
                        vocabulary: &vocabulary,
                        corrections: &corrections,
                        learned: &learned,
                        path: path_index,
                        seed: machine_seed(),
                        home,
                    };
                    visit(ordinal, &evidence, row, next_row, correction);
                }
            }
        }
        // After judging this run: fold it into what later runs are judged on.
        if learning {
            vocabulary.record_exit(&row.text, exit, row.finished);
        }
        if let Some(before) = previous.insert(row.session, i) {
            if let (true, Some(earlier)) = (learning, rows[before].run()) {
                for pair in correction_pairs(&[earlier, run]) {
                    corrections.teach(
                        &pair.failed,
                        &pair.fixed,
                        pair.count,
                        pair.last_seen,
                        row.session as u64,
                    );
                }
            }
        }
        ordinal += 1;
    }
    (vocabulary, corrections)
}

#[derive(Default)]
struct Tally {
    total: u64,
    eligible: u64,
    with_candidate: u64,
    top1: u64,
    top3: u64,
}

impl Tally {
    fn line(&self, name: &str) -> String {
        let pct = |part: u64, whole: u64| {
            if whole == 0 {
                0.0
            } else {
                100.0 * part as f64 / whole as f64
            }
        };
        format!(
            "- {name}: {} total; eligible {} ({:.1}% of total); with candidate {} ({:.1}% of eligible); top-1 {} ({:.1}% of eligible); top-3 {} ({:.1}% of eligible); precision (top-1 / with candidate) {:.1}%",
            self.total,
            self.eligible,
            pct(self.eligible, self.total),
            self.with_candidate,
            pct(self.with_candidate, self.eligible),
            self.top1,
            pct(self.top1, self.eligible),
            self.top3,
            pct(self.top3, self.eligible),
            pct(self.top1, self.with_candidate),
        )
    }
}

/// One eligible failure, counted in a group.
fn count(tally: &mut Tally, first: Option<&Candidate>, top1: bool, top3: bool) {
    tally.eligible += 1;
    tally.with_candidate += u64::from(first.is_some());
    tally.top1 += u64::from(top1);
    tally.top3 += u64::from(top3);
}

/// Evenly spaced picks, so the samples do not all come from one part of history.
fn sample<T>(items: &[T]) -> impl Iterator<Item = &T> {
    let step = (items.len() / SAMPLES).max(1);
    items.iter().step_by(step).take(SAMPLES)
}

fn percentile(sorted: &[u128], pct: usize) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[(sorted.len() * pct / 100).min(sorted.len() - 1)]
}

fn printable(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        100.0 * part as f64 / whole as f64
    }
}

/// The default report: every failure followed by a success, with samples.
fn report(rows: &[Row], next: &[Option<usize>], path_index: &PathIndex, home: Option<&Path>) {
    let runs = rows.iter().filter(|row| row.exit.is_some()).count();
    let mut failure_group = Tally::default();
    let mut correction_group = Tally::default();
    let mut by_source: BTreeMap<&'static str, (u64, u64)> = BTreeMap::new();
    let mut text_only_shown = 0u64;
    // First candidate from a word fix on a failure with no exact pair before it: shown, top-1 hits.
    let mut generalized = (0u64, 0u64);
    let mut timings: Vec<(u128, &Row)> = Vec::new();
    let mut missed: Vec<(&[u8], &[u8])> = Vec::new();
    let mut wrong: Vec<(&[u8], Candidate, &[u8])> = Vec::new();

    let (_, corrections) = walk(
        rows,
        next,
        None,
        path_index,
        home,
        |_, evidence, row, next_row, is_correction| {
            let exit = row.exit.unwrap_or_default();
            failure_group.total += 1;
            if is_correction {
                correction_group.total += 1;
            }
            let failed = row.text.as_slice();
            let actual = next_row.text.as_slice();
            if engine::eligible(failed, exit, evidence.vocabulary) {
                let clock = Instant::now();
                let candidates = engine::suggest(failed, exit, &row.cwd, evidence);
                timings.push((clock.elapsed().as_micros(), row));
                let hit = |candidate: &Candidate| candidate.fix == actual;
                let top1 = candidates.first().is_some_and(hit);
                let top3 = candidates.iter().take(3).any(hit);
                let first = candidates.first();
                count(&mut failure_group, first, top1, top3);
                if let Some(first) = first {
                    if first.source == Source::Word && evidence.corrections.fixes(failed).is_empty()
                    {
                        generalized.0 += 1;
                        generalized.1 += u64::from(top1);
                    }
                    let entry = by_source
                        .entry(match first.source {
                            Source::Word => "rewrite (your history)",
                            other => other.label(),
                        })
                        .or_insert((0, 0));
                    entry.0 += 1;
                    entry.1 += u64::from(top1);
                    text_only_shown += u64::from(first.text_only);
                }
                if is_correction {
                    count(&mut correction_group, first, top1, top3);
                    if !top3 {
                        missed.push((failed, actual));
                    }
                    if let (Some(first), false) = (first, top1) {
                        wrong.push((failed, first.clone(), actual));
                    }
                }
            } else if is_correction {
                missed.push((failed, actual));
            }
        },
    );

    timings.sort_unstable_by_key(|(micros, _)| *micros);
    let micros: Vec<u128> = timings.iter().map(|(micros, _)| *micros).collect();
    let p50 = percentile(&micros, 50);
    let p99 = percentile(&micros, 99);
    let max = micros.last().copied().unwrap_or(0);

    println!("# Replay report\n");
    println!("- Runs with an exit status: {runs}");
    println!("- Failures followed by success: {}", failure_group.total);
    println!("- Corrections (pair rule): {}\n", correction_group.total);
    println!(
        "## Failures followed by success\n\n{}\n",
        failure_group.line("all")
    );
    println!(
        "## Corrections\n\n{}\n",
        correction_group.line("corrections")
    );
    println!("## First candidate by source (failures followed by success)\n");
    for (label, (shown, top1)) in &by_source {
        println!("- {label}: shown first {shown}; top-1 hits {top1}");
    }
    println!(
        "\n- Word fixes held at the end: {} keys",
        corrections.rewrites.len()
    );
    println!("- Text-only candidates shown: {text_only_shown}");
    println!(
        "- Generalized (word fix, no prior exact pair): shown first {}; top-1 hits {}\n",
        generalized.0, generalized.1
    );
    println!(
        "## suggest time (µs, eligible failures)\n\n- p50 {p50}, p99 {p99}, max {max}, calls {}\n",
        timings.len()
    );
    println!("## Missed corrections (sample of {SAMPLES})\n");
    for (failed, fixed) in sample(&missed) {
        println!("- {} → {}", printable(failed), printable(fixed));
    }
    println!("\n## First candidate wrong (sample of {SAMPLES})\n");
    for (failed, candidate, actual) in sample(&wrong) {
        println!(
            "- {} → {} → {}",
            printable(failed),
            printable(&candidate.fix),
            printable(actual)
        );
    }
    println!("\n## Slowest suggest calls\n");
    for (micros, row) in timings.iter().rev().take(5) {
        println!(
            "- {micros} µs, exit {}, cwd {}: {}",
            row.exit.unwrap_or_default(),
            printable(&row.cwd),
            printable(&row.text)
        );
    }
}

/// Learning on, against the same engine frozen after the first bucket: per
/// bucket, corrections, top-1 hits and precision.
fn curve(rows: &[Row], next: &[Option<usize>], path_index: &PathIndex, home: Option<&Path>) {
    let runs = rows.iter().filter(|row| row.exit.is_some()).count();
    let buckets = runs / BUCKET_RUNS + 1;
    let mut tables: Vec<(&str, Vec<Tally>)> = Vec::new();
    for (label, freeze) in [
        ("learning", None),
        ("frozen after bucket 1", Some(BUCKET_RUNS)),
    ] {
        let mut stats: Vec<Tally> = (0..buckets).map(|_| Tally::default()).collect();
        walk(
            rows,
            next,
            freeze,
            path_index,
            home,
            |ordinal, evidence, row, next_row, is_correction| {
                if !is_correction {
                    return;
                }
                let exit = row.exit.unwrap_or_default();
                let failed = row.text.as_slice();
                let actual = next_row.text.as_slice();
                let tally = &mut stats[ordinal / BUCKET_RUNS];
                tally.total += 1;
                if engine::eligible(failed, exit, evidence.vocabulary) {
                    let candidates = engine::suggest(failed, exit, &row.cwd, evidence);
                    let hit = |candidate: &Candidate| candidate.fix == actual;
                    let top1 = candidates.first().is_some_and(hit);
                    count(
                        tally,
                        candidates.first(),
                        top1,
                        candidates.iter().take(3).any(hit),
                    );
                }
            },
        );
        tables.push((label, stats));
    }
    println!("# Learning curve (corrections per {BUCKET_RUNS}-run bucket)\n");
    println!("| Runs | Engine | Corrections | Eligible | With candidate | Top-1 | Top-1 % of corrections | Precision |");
    println!("|---|---|---|---|---|---|---|---|");
    for bucket in 0..buckets {
        let (low, high) = (
            bucket * BUCKET_RUNS / 1000,
            (bucket + 1) * BUCKET_RUNS / 1000,
        );
        for (label, stats) in &tables {
            let tally = &stats[bucket];
            println!(
                "| {low}k–{high}k | {label} | {} | {} | {} | {} | {:.1}% | {:.1}% |",
                tally.total,
                tally.eligible,
                tally.with_candidate,
                tally.top1,
                percent(tally.top1, tally.total),
                percent(tally.top1, tally.with_candidate),
            );
        }
    }
}

/// Typo variants of a word: adjacent swap, one deletion, one doubled letter, and
/// one neighbouring key. Each is named by its kind.
fn typo_variants(word: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    const ROWS: [&[u8]; 3] = [b"qwertyuiop", b"asdfghjkl", b"zxcvbnm"];
    let mut out = Vec::new();
    let mid = word.len() / 2;
    if let Some(at) = (0..word.len().saturating_sub(1)).find(|&at| word[at] != word[at + 1]) {
        let mut swapped = word.to_vec();
        swapped.swap(at, at + 1);
        out.push(("swap", swapped));
    }
    if word.len() >= 3 {
        let mut deleted = word.to_vec();
        deleted.remove(mid);
        out.push(("delete", deleted));
    }
    if word.len() >= 2 {
        let mut doubled = word.to_vec();
        doubled.insert(mid, word[mid]);
        out.push(("double", doubled));
    }
    let key = word.get(mid).copied().unwrap_or_default();
    if let Some(row) = ROWS.iter().find(|row| row.contains(&key)) {
        let at = row.iter().position(|letter| *letter == key).unwrap_or(0);
        let neighbour = row
            .get(at + 1)
            .or_else(|| at.checked_sub(1).and_then(|left| row.get(left)));
        if let Some(neighbour) = neighbour {
            let mut replaced = word.to_vec();
            replaced[mid] = *neighbour;
            out.push(("neighbour", replaced));
        }
    }
    out.retain(|(_, typo)| typo != word);
    out
}

/// Synthetic typos of known subcommands, judged on the full history's evidence,
/// which the typos never feed. Then what the seed adds to the history.
fn typos(rows: &[Row], next: &[Option<usize>], path_index: &PathIndex, home: Option<&Path>) {
    let (vocabulary, corrections) = walk(rows, next, None, path_index, home, |_, _, _, _, _| {});
    let learned = Learned::default();
    let history: HashSet<&[u8]> = rows.iter().map(|row| row.text.as_slice()).collect();

    // (kind, the typed command, the intended fix)
    let mut cases: Vec<(&'static str, Vec<u8>, Vec<u8>)> = Vec::new();
    let mut programs: Vec<(&[u8], u32)> = vocabulary
        .programs()
        .filter(|(_, worked)| *worked >= 5)
        .collect();
    programs.sort_unstable();
    for (program, _) in programs {
        for (word, worked) in vocabulary.subcommands(program) {
            if worked < 2 {
                continue;
            }
            for (kind, typo) in typo_variants(word) {
                let command = [program, b" ", typo.as_slice()].concat();
                if history.contains(&command.as_slice())
                    || vocabulary.knows_subcommand(program, &typo)
                {
                    continue;
                }
                cases.push((kind, command, [program, b" ", word].concat()));
            }
        }
    }

    // kind -> (cases, top-1 is the intended fix, a different fix, silence)
    let mut outcomes: BTreeMap<&'static str, [u64; 4]> = BTreeMap::new();
    for (kind, command, intended) in &cases {
        let evidence = Evidence {
            vocabulary: &vocabulary,
            corrections: &corrections,
            learned: &learned,
            path: path_index,
            seed: machine_seed(),
            home,
        };
        let candidates = if engine::eligible(command, 1, &vocabulary) {
            engine::suggest(command, 1, b"/", &evidence)
        } else {
            Vec::new()
        };
        let row = outcomes.entry(kind).or_insert([0; 4]);
        row[0] += 1;
        match candidates.first() {
            None => row[3] += 1,
            Some(first) if first.fix == *intended => row[1] += 1,
            Some(_) => row[2] += 1,
        }
    }
    let total = outcomes.values().fold([0u64; 4], |mut sum, row| {
        for (into, add) in sum.iter_mut().zip(row) {
            *into += add;
        }
        sum
    });

    println!("# Synthetic typos (never learned from)\n");
    println!("| Kind | Typos | Recall (top-1 is the fix) | False fix (another word) | Silent |");
    println!("|---|---|---|---|---|");
    for (kind, [cases, recall, wrong, silent]) in &outcomes {
        println!(
            "| {kind} | {cases} | {:.1}% | {:.1}% | {:.1}% |",
            percent(*recall, *cases),
            percent(*wrong, *cases),
            percent(*silent, *cases),
        );
    }
    let [cases, recall, wrong, silent] = total;
    println!(
        "| all | {cases} | {:.1}% | {:.1}% | {:.1}% |\n",
        percent(recall, cases),
        percent(wrong, cases),
        percent(silent, cases),
    );

    // The seed: what the machine names that history never ran.
    let clock = Instant::now();
    let mut seeded = Seed::from_man(&seed::man_dirs());
    let man_time = clock.elapsed();
    let clock = Instant::now();
    let from_path = Seed::from_path(&probe::search_path());
    let path_time = clock.elapsed();
    seeded.merge(from_path);
    let (seed_programs, seed_words) = seeded.size();
    println!("# Seed\n");
    println!(
        "- from man pages {:.1} ms; from PATH {:.1} ms",
        man_time.as_secs_f64() * 1000.0,
        path_time.as_secs_f64() * 1000.0
    );
    println!(
        "- merged: {seed_programs} programs, {seed_words} words, about {} KiB of heap (estimate)\n",
        seeded.heap_bytes() / 1024
    );
    let mut top: Vec<(&[u8], u32)> = vocabulary.programs().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    println!(
        "| Program | Successes | History subcommands | Seed subcommands | Seed only (never ran) |"
    );
    println!("|---|---|---|---|---|");
    for (program, worked) in top.into_iter().take(10) {
        let history_words = vocabulary.subcommands(program).count();
        let seed_words = seeded.subcommands(program).count();
        let seed_only = seeded
            .subcommands(program)
            .filter(|word| !vocabulary.knows_subcommand(program, word))
            .count();
        println!(
            "| {} | {worked} | {history_words} | {seed_words} | {seed_only} |",
            printable(program)
        );
    }
}

/// The precommands whose first word makes a failure "wrapped".
const PRECOMMANDS: &[&str] = &[
    "sudo",
    "doas",
    "env",
    "nice",
    "timeout",
    "time",
    "exec",
    "command",
    "builtin",
    "noglob",
    "nocorrect",
    "nohup",
    "-",
];

/// The index of the program word among a command's words.
fn program_index(words: &[flazsh_hints::text::Token<'_>]) -> Option<usize> {
    flazsh_hints::text::program_at(words)
}

/// Failures that run behind a precommand: all of them, those followed by a success, and
/// how many of those get a hint, by the word the hint changes.
fn wrapped(rows: &[Row], next: &[Option<usize>], path_index: &PathIndex, home: Option<&Path>) {
    let is_wrapped = |text: &[u8]| {
        flazsh_hints::text::tokens(text)
            .next()
            .is_some_and(|first| PRECOMMANDS.iter().any(|name| name.as_bytes() == first.text))
    };
    let failures = rows
        .iter()
        .filter(|row| row.exit.is_some_and(is_failure) && is_wrapped(&row.text))
        .count();
    let all = rows
        .iter()
        .filter(|row| row.exit.is_some_and(is_failure))
        .count();
    println!("# Wrapped failures\n");
    println!("- failures (exit 1..=128): {all}; behind a precommand: {failures}");
    let (mut cohort, mut eligible, mut shown, mut text_only, mut top1) = (0, 0, 0, 0, 0);
    let (mut on_wrapper, mut on_program, mut on_argument) = (0, 0, 0);
    let mut sample: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = Vec::new();
    walk(
        rows,
        next,
        None,
        path_index,
        home,
        |_, evidence, row, next_row, _| {
            let failed = row.text.as_slice();
            if !is_wrapped(failed) {
                return;
            }
            cohort += 1;
            let exit = row.exit.unwrap_or_default();
            if !engine::eligible(failed, exit, evidence.vocabulary) {
                return;
            }
            eligible += 1;
            let candidates = engine::suggest(failed, exit, &row.cwd, evidence);
            let Some(first) = candidates.first() else {
                return;
            };
            shown += 1;
            text_only += usize::from(first.text_only);
            top1 += usize::from(first.fix == next_row.text);
            let before: Vec<_> = flazsh_hints::text::tokens(failed).collect();
            let after: Vec<_> = flazsh_hints::text::tokens(&first.fix).collect();
            let at = before
                .iter()
                .zip(&after)
                .position(|(a, b)| a.text != b.text)
                .unwrap_or(0);
            match program_index(&before) {
                Some(program) if at < program => on_wrapper += 1,
                Some(program) if at == program => on_program += 1,
                _ => on_argument += 1,
            }
            if sample.len() < 15 {
                sample.push((failed.to_vec(), first.fix.clone(), next_row.text.clone()));
            }
        },
    );
    println!("- followed by a success: {cohort}; eligible {eligible}; with a hint {shown} (text only {text_only}); top-1 hits {top1}");
    println!(
        "- the hint changes: the precommand {on_wrapper}, the program {on_program}, an argument {on_argument}"
    );
    println!("\n## Sample of hints\n");
    for (failed, fix, actual) in sample {
        println!(
            "- {} -> {} (ran {})",
            printable(&failed),
            printable(&fix),
            printable(&actual)
        );
    }
}

fn usage() -> ! {
    eprintln!("usage: replay <history.db> [curve|typos|wrapped]");
    std::process::exit(2);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let Some(path) = args.first() else {
        usage();
    };
    let mode = args.get(1).map(|mode| mode.to_string_lossy().into_owned());
    let started = Instant::now();
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let rows = load(&conn)?;
    let next = successors(&rows);
    let path_index = PathIndex::scan(&probe::search_path());
    let home = probe::home();
    let home = home.as_deref();
    match mode.as_deref() {
        None => report(&rows, &next, &path_index, home),
        Some("curve") => curve(&rows, &next, &path_index, home),
        Some("typos") => typos(&rows, &next, &path_index, home),
        Some("wrapped") => wrapped(&rows, &next, &path_index, home),
        Some(_) => usage(),
    }
    println!("\nElapsed: {:.1} s", started.elapsed().as_secs_f64());
    Ok(())
}
