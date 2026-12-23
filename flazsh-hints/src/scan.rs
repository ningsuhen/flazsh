//! One pass over recent history at start, off the hot path: what worked before,
//! and the corrections the user made that were not hints they applied.

use crate::learned::{Corrections, Learned};
use crate::rewrite::Rewrites;
use crate::vocab::Vocabulary;
use flazsh_history::pairs::{correction_pairs, Run};
use rusqlite::{params, Connection, Row as SqlRow};
use std::collections::HashMap;

#[derive(Clone)]
struct Row {
    id: i64,
    session: i64,
    started: i64,
    finished: i64,
    cwd: Vec<u8>,
    text: Vec<u8>,
    exit_status: Option<i32>,
}

fn bytes(row: &SqlRow<'_>, index: usize) -> rusqlite::Result<Vec<u8>> {
    Ok(row.get_ref(index)?.as_bytes()?.to_vec())
}

/// The most recent `limit` history rows, oldest first. Rows still running (no
/// exit status) are kept only to break a session's chain of runs.
fn recent(conn: &Connection, limit: usize) -> rusqlite::Result<Vec<Row>> {
    conn.prepare_cached(
        "SELECT h.id, COALESCE(h.session, 0),
                COALESCE(t.started_ms, h.start_time * 1000),
                COALESCE(t.finished_ms, (h.start_time + COALESCE(h.duration, 0)) * 1000),
                COALESCE(p.dir, ''), COALESCE(c.argv, ''), h.exit_status
         FROM (SELECT * FROM history ORDER BY id DESC LIMIT ?1) h
         JOIN commands c ON c.id = h.command_id
         LEFT JOIN places p ON p.id = h.place_id
         LEFT JOIN flazsh_timing t ON t.history_id = h.id
         ORDER BY h.id",
    )?
    .query_map(params![limit as i64], row_of)?
    .collect()
}

fn row_of(row: &SqlRow<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: row.get(0)?,
        session: row.get(1)?,
        started: row.get(2)?,
        finished: row.get(3)?,
        cwd: bytes(row, 4)?,
        text: bytes(row, 5)?,
        exit_status: row.get(6)?,
    })
}

/// What one pass over history after row `from` found: words only, never arguments.
pub struct Mined {
    /// History rows read in this pass (a count).
    pub rows: u64,
    /// The highest history row id seen (`from` if there were none).
    pub through: i64,
}

/// Fold every finished run after history row `from` into the vocabulary, and each
/// hand correction into the word fixes. Streams the rows: memory stays flat however
/// long the history. A run the user applied from a hint is taken off the count first.
pub fn mine_words(
    conn: &Connection,
    from: i64,
    learned: &Learned,
    vocabulary: &mut Vocabulary,
    rewrites: &mut Rewrites,
) -> rusqlite::Result<Mined> {
    let mut statement = conn.prepare_cached(
        "SELECT h.id, COALESCE(h.session, 0),
                COALESCE(t.started_ms, h.start_time * 1000),
                COALESCE(t.finished_ms, (h.start_time + COALESCE(h.duration, 0)) * 1000),
                COALESCE(p.dir, ''), COALESCE(c.argv, ''), h.exit_status
         FROM history h
         JOIN commands c ON c.id = h.command_id
         LEFT JOIN places p ON p.id = h.place_id
         LEFT JOIN flazsh_timing t ON t.history_id = h.id
         WHERE h.id > ?1
         ORDER BY h.id",
    )?;
    let mut mined = Mined {
        rows: 0,
        through: from,
    };
    let mut previous: HashMap<i64, Row> = HashMap::new();
    let mut applied: HashMap<(Vec<u8>, Vec<u8>), u32> = HashMap::new();
    let mut rows = statement.query(params![from])?;
    while let Some(sql) = rows.next()? {
        let row = row_of(sql)?;
        mined.rows += 1;
        mined.through = row.id;
        let Some(status) = row.exit_status else {
            previous.remove(&row.session);
            continue;
        };
        vocabulary.record_exit(&row.text, status, row.finished);
        let Some(earlier) = previous.insert(row.session, row.clone()) else {
            continue;
        };
        let (a, b) = (earlier.session.to_le_bytes(), row.session.to_le_bytes());
        let runs = [
            run_of(&earlier, earlier.exit_status.unwrap_or(0), &a),
            run_of(&row, status, &b),
        ];
        for pair in correction_pairs(&runs) {
            let budget = applied
                .entry((pair.failed.clone(), pair.fixed.clone()))
                .or_insert_with(|| learned.applied_ok(&pair.failed, &pair.fixed));
            if *budget > 0 {
                *budget -= 1;
            } else {
                rewrites.learn(
                    &pair.failed,
                    &pair.fixed,
                    pair.count,
                    pair.last_seen,
                    row.session as u64,
                );
            }
        }
    }
    Ok(mined)
}

fn run_of<'a>(row: &'a Row, exit_status: i32, session: &'a [u8]) -> Run<'a> {
    Run {
        session,
        started: row.started,
        finished: row.finished,
        cwd: &row.cwd,
        text: &row.text,
        exit_status,
    }
}

/// Vocabulary from every finished run; corrections mined from each run and the
/// one before it in the same session, less those the user applied as hints.
pub fn scan(
    conn: &Connection,
    limit: usize,
    learned: &Learned,
) -> rusqlite::Result<(Vocabulary, Corrections)> {
    let rows = recent(conn, limit)?;
    let mut vocabulary = Vocabulary::default();
    let mut corrections = Corrections::default();
    let mut mined: HashMap<(Vec<u8>, Vec<u8>), (u32, i64)> = HashMap::new();
    // Runs applied from a hint come off the count first: they never teach a word.
    let mut applied: HashMap<(Vec<u8>, Vec<u8>), u32> = HashMap::new();
    let mut previous: HashMap<i64, usize> = HashMap::new();
    for (at, row) in rows.iter().enumerate() {
        let Some(status) = row.exit_status else {
            previous.remove(&row.session);
            continue;
        };
        vocabulary.record_exit(&row.text, status, row.finished);
        let Some(before) = previous.insert(row.session, at) else {
            continue;
        };
        let earlier = &rows[before];
        let earlier_status = earlier.exit_status.unwrap_or(0);
        let (session_a, session_b) = (earlier.session.to_le_bytes(), row.session.to_le_bytes());
        let runs = [
            Run {
                session: &session_a,
                started: earlier.started,
                finished: earlier.finished,
                cwd: &earlier.cwd,
                text: &earlier.text,
                exit_status: earlier_status,
            },
            Run {
                session: &session_b,
                started: row.started,
                finished: row.finished,
                cwd: &row.cwd,
                text: &row.text,
                exit_status: status,
            },
        ];
        for pair in correction_pairs(&runs) {
            let budget = applied
                .entry((pair.failed.clone(), pair.fixed.clone()))
                .or_insert_with(|| learned.applied_ok(&pair.failed, &pair.fixed));
            if *budget > 0 {
                *budget -= 1;
            } else {
                corrections.rewrites.learn(
                    &pair.failed,
                    &pair.fixed,
                    pair.count,
                    pair.last_seen,
                    row.session as u64,
                );
            }
            let entry = mined.entry((pair.failed, pair.fixed)).or_insert((0, 0));
            entry.0 = entry.0.saturating_add(pair.count);
            entry.1 = entry.1.max(pair.last_seen);
        }
    }
    for ((failed, fixed), (count, last_seen)) in mined {
        // Runs the user applied from a hint are already learned; they are not new corrections.
        let count = count.saturating_sub(learned.applied_ok(&failed, &fixed));
        corrections.add(&failed, &fixed, count, last_seen);
    }
    Ok((vocabulary, corrections))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learned::Source;
    use flazsh_history::History;

    /// One history row with its timing. `exit` of `None` is a run still in progress.
    fn insert(
        conn: &Connection,
        session: i64,
        command: &str,
        exit: Option<i32>,
        started: i64,
        finished: Option<i64>,
    ) {
        conn.execute("INSERT OR IGNORE INTO commands(argv) VALUES(?1)", [command])
            .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO places(host, dir) VALUES('host', '/work')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO history(session, command_id, place_id, exit_status, start_time, duration)
             VALUES(?1, (SELECT id FROM commands WHERE argv=?2), (SELECT id FROM places WHERE dir='/work'), ?3, ?4, 0)",
            params![session, command, exit, started / 1000],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO flazsh_timing(history_id, started_ms, finished_ms) VALUES(?1, ?2, ?3)",
            params![id, started, finished],
        )
        .unwrap();
    }

    fn history_with_runs() -> History {
        let history = History::open(":memory:").unwrap();
        let conn = history.connection();
        insert(conn, 1, "gti status", Some(127), 0, Some(1000));
        insert(conn, 1, "git status", Some(0), 4000, Some(4500));
        insert(conn, 1, "cargo biuld", Some(101), 10_000, Some(10_500));
        insert(conn, 1, "cargo build", Some(0), 12_000, Some(12_500));
        insert(conn, 1, "make", None, 20_000, None);
        history
    }

    #[test]
    fn finished_runs_teach_the_vocabulary() {
        let history = history_with_runs();
        let (vocabulary, _) = scan(history.connection(), 100, &Learned::default()).unwrap();
        assert!(vocabulary.knows_subcommand(b"git", b"status"));
        assert!(vocabulary.knows_subcommand(b"cargo", b"build"));
        assert!(!vocabulary.knows_subcommand(b"cargo", b"biuld"));
        assert_eq!(vocabulary.worked(b"make"), 0);
    }

    #[test]
    fn a_typo_fixed_on_the_next_line_is_mined() {
        let history = history_with_runs();
        let (_, corrections) = scan(history.connection(), 100, &Learned::default()).unwrap();
        let fixes = corrections.fixes(b"gti status");
        assert_eq!(fixes.len(), 1);
        assert_eq!(
            (fixes[0].fixed.as_ref(), fixes[0].count),
            (&b"git status"[..], 1)
        );
        assert_eq!(
            corrections.fixes(b"cargo biuld")[0].fixed.as_ref(),
            b"cargo build"
        );
    }

    #[test]
    fn a_fix_the_user_applied_from_a_hint_is_not_mined() {
        let history = history_with_runs();
        let mut learned = Learned::default();
        learned.shown(b"gti status", 127, b"git status", Source::Pairs, 1);
        learned.applied(b"gti status", 127, b"git status", 7, true, 2);
        let (_, corrections) = scan(history.connection(), 100, &learned).unwrap();
        assert!(corrections.fixes(b"gti status").is_empty());
        assert_eq!(corrections.fixes(b"cargo biuld").len(), 1);
    }

    #[test]
    fn hand_corrections_in_two_sessions_teach_a_word_and_applied_hints_do_not() {
        let history = History::open(":memory:").unwrap();
        let conn = history.connection();
        for (session, at) in [(1, 0), (2, 100_000)] {
            insert(conn, session, "git mrge main", Some(1), at, Some(at + 500));
            insert(
                conn,
                session,
                "git merge main",
                Some(0),
                at + 2000,
                Some(at + 2500),
            );
        }
        let key = crate::outcomes::WordKey {
            program: b"git"[..].into(),
            role: crate::outcomes::Role::Subcommand,
            from: b"mrge"[..].into(),
        };
        let (_, corrections) = scan(conn, 100, &Learned::default()).unwrap();
        let answers = corrections.rewrites.answers(&key);
        assert_eq!(
            (
                answers[0].to.as_ref(),
                answers[0].count,
                answers[0].distinct
            ),
            (&b"merge"[..], 2, 2)
        );
        // Both runs were hints the user applied: nothing is taught.
        let mut learned = Learned::default();
        learned.shown(b"git mrge main", 1, b"git merge main", Source::History, 1);
        learned.applied(b"git mrge main", 1, b"git merge main", 7, true, 2);
        learned.applied(b"git mrge main", 1, b"git merge main", 8, true, 3);
        let (_, corrections) = scan(conn, 100, &learned).unwrap();
        assert!(corrections.rewrites.answers(&key).is_empty());
        // One of the two was applied: one hand correction is left.
        let mut learned = Learned::default();
        learned.shown(b"git mrge main", 1, b"git merge main", Source::History, 1);
        learned.applied(b"git mrge main", 1, b"git merge main", 7, true, 2);
        let (_, corrections) = scan(conn, 100, &learned).unwrap();
        assert_eq!(corrections.rewrites.answers(&key)[0].count, 1);
    }

    #[test]
    fn the_limit_keeps_only_the_newest_rows() {
        let history = history_with_runs();
        // The newest three rows: cargo biuld, cargo build, make (still running).
        let (vocabulary, corrections) = scan(history.connection(), 3, &Learned::default()).unwrap();
        assert!(corrections.fixes(b"gti status").is_empty());
        assert_eq!(corrections.fixes(b"cargo biuld").len(), 1);
        assert!(vocabulary.knows_subcommand(b"cargo", b"build"));
        assert!(!vocabulary.knows_subcommand(b"git", b"status"));
    }

    fn file_history(name: &str) -> (std::path::PathBuf, History) {
        let dir = crate::probe::scratch(name);
        let path = dir.join("history.db");
        (path.clone(), History::open(path.to_str().unwrap()).unwrap())
    }

    fn summary(path: &std::path::Path) -> (crate::vocab::Vocabulary, Vec<String>) {
        let mut conn = crate::store::open(path, true).unwrap();
        crate::store::create(&conn).unwrap();
        let mut notes = Vec::new();
        let (vocabulary, _) =
            crate::lane::summarize(&mut conn, true, &Learned::default(), &mut notes)
                .unwrap()
                .unwrap();
        (vocabulary, notes)
    }

    #[test]
    fn the_summary_is_mined_once_then_kept_current_from_the_highest_row() {
        let (path, history) = file_history("summary-incremental");
        let conn = history.connection();
        for at in 0..3 {
            insert(
                conn,
                1,
                "git status",
                Some(0),
                at * 10_000,
                Some(at * 10_000 + 100),
            );
        }
        insert(conn, 1, "git stauts", Some(1), 40_000, Some(40_100));
        let (first, notes) = summary(&path);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(first.worked(b"git"), 3);
        // Nothing new: nothing is counted twice.
        assert_eq!(summary(&path).0.worked(b"git"), 3);
        for at in 5..7 {
            insert(
                conn,
                1,
                "git status",
                Some(0),
                at * 10_000,
                Some(at * 10_000 + 100),
            );
        }
        let (later, _) = summary(&path);
        assert_eq!(later.worked(b"git"), 5);
        assert!(later.knows_subcommand(b"git", b"status"));
        assert!(!later.knows_subcommand(b"git", b"stauts"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_summary_that_cannot_be_read_or_is_ahead_of_the_history_is_rebuilt() {
        let (path, history) = file_history("summary-rebuilt");
        let conn = history.connection();
        for at in 0..2 {
            insert(
                conn,
                1,
                "cargo build --release",
                Some(0),
                at * 10_000,
                Some(at * 10_000 + 100),
            );
        }
        summary(&path);
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute(
            "UPDATE flazsh_hints_words SET role='nonsense' WHERE word=CAST('build' AS BLOB)",
            [],
        )
        .unwrap();
        let (rebuilt, notes) = summary(&path);
        assert!(
            notes.iter().any(|note| note.contains("rebuilt")),
            "{notes:?}"
        );
        assert_eq!(rebuilt.worked(b"cargo"), 2);
        assert!(rebuilt.knows_subcommand(b"cargo", b"build"));
        // Trusted again once rewritten.
        assert!(summary(&path).1.is_empty());
        raw.execute(
            "UPDATE flazsh_hints_state SET value=999999 WHERE key='words_through'",
            [],
        )
        .unwrap();
        let (ahead, notes) = summary(&path);
        assert!(notes.iter().any(|note| note.contains("ahead")), "{notes:?}");
        assert_eq!(ahead.worked(b"cargo"), 2);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn word_fixes_and_flags_survive_the_summary() {
        let (path, history) = file_history("summary-fixes");
        let conn = history.connection();
        for (session, at) in [(1, 0), (2, 100_000)] {
            insert(conn, session, "git mrge main", Some(1), at, Some(at + 500));
            insert(
                conn,
                session,
                "git merge main",
                Some(0),
                at + 2000,
                Some(at + 2500),
            );
        }
        insert(
            conn,
            3,
            "git merge main --no-ff",
            Some(0),
            300_000,
            Some(300_100),
        );
        let mut raw = crate::store::open(&path, true).unwrap();
        crate::store::create(&raw).unwrap();
        let mut notes = Vec::new();
        crate::lane::summarize(&mut raw, true, &Learned::default(), &mut notes).unwrap();
        let stored = crate::store::load_words(&raw).unwrap().unwrap();
        assert_eq!(stored.fixes.len(), 1);
        assert_eq!(
            (stored.fixes[0].1.count, stored.fixes[0].1.distinct),
            (2, 2)
        );
        let mut vocabulary = crate::vocab::Vocabulary::default();
        vocabulary.restore(&stored.rows);
        assert_eq!(vocabulary.flags(b"git", Some(b"merge")).len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_summary_counts_the_program_behind_sudo_and_a_summary_of_the_old_rule_is_rebuilt() {
        let (path, history) = file_history("summary-rule");
        let conn = history.connection();
        for at in 0..3 {
            insert(
                conn,
                1,
                "sudo -u root git status",
                Some(0),
                at * 10_000,
                Some(at * 10_000 + 100),
            );
        }
        let (first, notes) = summary(&path);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!((first.worked(b"git"), first.worked(b"sudo")), (3, 3));
        assert!(first.knows_subcommand(b"git", b"status"));
        let tamper = || {
            let raw = rusqlite::Connection::open(&path).unwrap();
            raw.execute(
                "UPDATE flazsh_hints_words SET worked=99 WHERE role='program' AND word=CAST('git' AS BLOB)",
                [],
            )
            .unwrap();
            raw
        };
        // A summary of this rule is trusted and read as it is...
        let raw = tamper();
        assert_eq!(summary(&path).0.worked(b"git"), 99);
        // ...one without the rule (made before it) is mined again from the whole history.
        raw.execute("DELETE FROM flazsh_hints_state WHERE key='words_rule'", [])
            .unwrap();
        assert_eq!(summary(&path).0.worked(b"git"), 3);
        // ...and kept current from then on.
        assert_eq!(summary(&path).0.worked(b"git"), 3);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
