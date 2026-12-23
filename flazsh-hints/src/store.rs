//! Durable tables for what the user's outcomes taught: the learned fixes and the
//! fade counter. The history is read elsewhere; nothing here writes to it.

use crate::learned::{Record, Source, State};
use crate::outcomes::{Key, Role, Tally, WordKey};
use crate::rewrite::{Rewrite, Rewrites};
use crate::vocab::{Vocabulary, WordRow};
use rusqlite::{params, Connection, ErrorCode, OptionalExtension, Row};
use std::time::Duration;

/// The rule the word summary was mined with. A summary of another rule is rebuilt
/// once, then kept current: raise it whenever mining reads commands differently.
/// 2: the program is the one a precommand runs (`sudo git status` is git's).
/// 3: the precommand is counted as a program too, with no words of its own.
const WORDS_RULE: i64 = 3;

const LEARNED_KEY: &str = "program, subcommand, exit_status, signature, model, fix";

/// Program and subcommand are the first two words of the signature, so the key
/// can match a learned row by its command without a join.
fn words(signature: &[u8]) -> (&[u8], &[u8]) {
    let mut words = signature
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|word| !word.is_empty());
    let program = words.next().unwrap_or(b"");
    let subcommand = words.next().unwrap_or(b"");
    (program, subcommand)
}

/// How long a write waits for another connection's lock. Writes run on the
/// persistence thread, never the prompt path, so waiting costs nothing visible.
const WRITE_WAIT: Duration = Duration::from_secs(5);

/// The most rows a busy write carries into the next save. Past this the oldest
/// go: a lock held this long is not coming back soon.
pub const CARRY_LIMIT: usize = 1000;

/// A counted lean connection to the history file, read-write only when the
/// daemon records history. A writer waits up to `WRITE_WAIT` for a lock.
pub fn open(path: &std::path::Path, writable: bool) -> rusqlite::Result<flazsh_history::Lean> {
    let flags = if writable {
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let lean = flazsh_history::Lean::new(Connection::open_with_flags(path, flags)?)?;
    if writable {
        lean.busy_timeout(WRITE_WAIT)?;
    }
    Ok(lean)
}

/// True when the error is another connection holding the database lock.
pub fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(code.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// Save `incoming` after whatever a busy database left in `carried`. A batch
/// the lock stopped is kept there, newest last, and goes out with the next save;
/// a save that keeps losing the lock keeps only the newest `CARRY_LIMIT` rows.
/// Returns how many older rows were dropped. Any other error drops the batch
/// and returns that error.
pub fn save_carried<T>(
    carried: &mut Vec<T>,
    incoming: Vec<T>,
    save: impl FnOnce(&[T]) -> rusqlite::Result<()>,
) -> rusqlite::Result<usize> {
    carried.extend(incoming);
    if carried.is_empty() {
        return Ok(0);
    }
    match save(carried) {
        Ok(()) => {
            carried.clear();
            Ok(0)
        }
        Err(error) if is_busy(&error) => {
            let dropped = carried.len().saturating_sub(CARRY_LIMIT);
            carried.drain(..dropped);
            Ok(dropped)
        }
        Err(error) => {
            carried.clear();
            Err(error)
        }
    }
}

/// Create the hints tables if they do not exist.
pub fn create(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS flazsh_hints_learned(
           program BLOB NOT NULL, subcommand BLOB NOT NULL, exit_status INTEGER NOT NULL,
           signature BLOB NOT NULL, model TEXT NOT NULL, fix BLOB NOT NULL,
           source TEXT NOT NULL, shows INTEGER NOT NULL, ok INTEGER NOT NULL,
           sessions INTEGER NOT NULL, ok_session INTEGER NOT NULL, ignored INTEGER NOT NULL,
           state INTEGER NOT NULL, last_seen INTEGER NOT NULL,
           PRIMARY KEY({LEARNED_KEY}));
         CREATE TABLE IF NOT EXISTS flazsh_hints_outcomes(
           kind TEXT NOT NULL, source TEXT NOT NULL, program BLOB NOT NULL,
           role TEXT NOT NULL, word BLOB NOT NULL, shown INTEGER NOT NULL, ok INTEGER NOT NULL,
           fail INTEGER NOT NULL, ignored INTEGER NOT NULL, muted INTEGER NOT NULL,
           last_seen INTEGER NOT NULL,
           PRIMARY KEY(kind, source, program, role, word));
         CREATE TABLE IF NOT EXISTS flazsh_hints_words(
           program BLOB NOT NULL, role TEXT NOT NULL, context BLOB NOT NULL, word BLOB NOT NULL,
           worked INTEGER NOT NULL, failed INTEGER NOT NULL, lost INTEGER NOT NULL,
           last_seen INTEGER NOT NULL, first_ok INTEGER NOT NULL, last_lost INTEGER NOT NULL,
           PRIMARY KEY(program, role, context, word));
         CREATE TABLE IF NOT EXISTS flazsh_hints_word_fixes(
           program BLOB NOT NULL, role TEXT NOT NULL, word BLOB NOT NULL, fixed BLOB NOT NULL,
           count INTEGER NOT NULL, session_a INTEGER NOT NULL, session_b INTEGER NOT NULL,
           distinct_sessions INTEGER NOT NULL, last_seen INTEGER NOT NULL,
           PRIMARY KEY(program, role, word, fixed));
         CREATE TABLE IF NOT EXISTS flazsh_hints_state(
           key TEXT PRIMARY KEY, value INTEGER NOT NULL);"
    ))
}

/// Read an integer column into a narrower type; a value out of range is a
/// corrupt row, reported as a conversion failure rather than wrapped.
fn int<T: TryFrom<i64>>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    let value: i64 = row.get(index)?;
    T::try_from(value).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            format!("column {index} out of range: {value}").into(),
        )
    })
}

fn record(row: &Row<'_>) -> rusqlite::Result<Record> {
    let source: String = row.get(4)?;
    let source = Source::parse(&source).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            format!("unknown source {source:?}").into(),
        )
    })?;
    Ok(Record {
        exit_status: int(row, 0)?,
        signature: row.get(1)?,
        model: row.get(2)?,
        fix: row.get(3)?,
        source,
        shows: int(row, 5)?,
        ok: int(row, 6)?,
        sessions: int(row, 7)?,
        // Stored as the u64 bit pattern; SQLite integers are signed.
        ok_session: row.get::<_, i64>(8)? as u64,
        ignored: int(row, 9)?,
        state: State::from_code(row.get(10)?),
        last_seen: row.get(11)?,
    })
}

/// What `load` found: the readable rows, and one message per row it had to skip.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Loaded {
    /// The rows that could be read.
    pub records: Vec<Record>,
    /// One message per unreadable row.
    pub skipped: Vec<String>,
}

/// Every readable row. A row this build cannot read (a newer source, an integer
/// out of range) is skipped and reported, never an error: a newer row must not
/// turn hints off. A database error still fails the load.
pub fn load(conn: &Connection) -> rusqlite::Result<Loaded> {
    let mut statement = conn.prepare_cached(
        "SELECT exit_status, signature, model, fix, source, shows, ok, sessions, ok_session,
                ignored, state, last_seen, rowid
         FROM flazsh_hints_learned",
    )?;
    let mut rows = statement.query([])?;
    let mut loaded = Loaded::default();
    while let Some(row) = rows.next()? {
        match record(row) {
            Ok(record) => loaded.records.push(record),
            Err(rusqlite::Error::FromSqlConversionFailure(_, _, reason)) => {
                let rowid: i64 = row.get(12)?;
                loaded.skipped.push(format!("row {rowid}: {reason}"));
            }
            Err(other) => return Err(other),
        }
    }
    Ok(loaded)
}

/// Write the learned records in one transaction, upserting by key.
pub fn save(conn: &mut Connection, records: &[Record]) -> rusqlite::Result<()> {
    let transaction = conn.transaction()?;
    {
        let mut upsert = transaction.prepare_cached(&format!(
            "INSERT INTO flazsh_hints_learned(program, subcommand, exit_status, signature, model,
               fix, source, shows, ok, sessions, ok_session, ignored, state, last_seen)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT({LEARNED_KEY}) DO UPDATE SET
               source=excluded.source, shows=excluded.shows, ok=excluded.ok,
               sessions=excluded.sessions, ok_session=excluded.ok_session,
               ignored=excluded.ignored, state=excluded.state, last_seen=excluded.last_seen"
        ))?;
        for record in records {
            let (program, subcommand) = words(&record.signature);
            upsert.execute(params![
                program,
                subcommand,
                record.exit_status,
                record.signature,
                record.model,
                record.fix,
                record.source.name(),
                record.shows,
                record.ok,
                record.sessions,
                record.ok_session as i64,
                record.ignored,
                record.state.code(),
                record.last_seen,
            ])?;
        }
    }
    transaction.commit()
}

fn corrupt(index: usize, reason: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, reason.into())
}

fn outcome(row: &Row<'_>) -> rusqlite::Result<(Key, Tally)> {
    let (kind, source, role): (String, String, String) = (row.get(0)?, row.get(1)?, row.get(2)?);
    let (program, word): (Vec<u8>, Vec<u8>) = (row.get(3)?, row.get(4)?);
    let key = match kind.as_str() {
        "rung" => Key::Rung {
            source: Source::parse(&source)
                .ok_or_else(|| corrupt(1, format!("unknown source {source:?}")))?,
            program: program.into(),
        },
        "word" => Key::Word(WordKey {
            program: program.into(),
            role: Role::parse(&role).ok_or_else(|| corrupt(2, format!("unknown role {role:?}")))?,
            from: word.into(),
        }),
        other => return Err(corrupt(0, format!("unknown kind {other:?}"))),
    };
    Ok((
        key,
        Tally {
            shown: int(row, 5)?,
            ok: int(row, 6)?,
            fail: int(row, 7)?,
            ignored: int(row, 8)?,
            muted: row.get::<_, i64>(9)? != 0,
            last_seen: row.get(10)?,
        },
    ))
}

/// What `load_outcomes` found, as `Loaded` does for the learned rows.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LoadedOutcomes {
    /// The outcome tallies that could be read.
    pub rows: Vec<(Key, Tally)>,
    /// One message per unreadable row.
    pub skipped: Vec<String>,
}

/// Read the stored outcome tallies, skipping rows that cannot be read.
pub fn load_outcomes(conn: &Connection) -> rusqlite::Result<LoadedOutcomes> {
    let mut statement = conn.prepare_cached(
        "SELECT kind, source, role, program, word, shown, ok, fail, ignored, muted, last_seen, rowid
         FROM flazsh_hints_outcomes",
    )?;
    let mut rows = statement.query([])?;
    let mut loaded = LoadedOutcomes::default();
    while let Some(row) = rows.next()? {
        match outcome(row) {
            Ok(found) => loaded.rows.push(found),
            Err(rusqlite::Error::FromSqlConversionFailure(_, _, reason)) => {
                let rowid: i64 = row.get(11)?;
                loaded.skipped.push(format!("row {rowid}: {reason}"));
            }
            Err(other) => return Err(other),
        }
    }
    Ok(loaded)
}

/// Write the outcome tallies in one transaction, upserting by key.
pub fn save_outcomes(conn: &mut Connection, rows: &[(Key, Tally)]) -> rusqlite::Result<()> {
    let transaction = conn.transaction()?;
    {
        let mut upsert = transaction.prepare_cached(
            "INSERT INTO flazsh_hints_outcomes(kind, source, program, role, word, shown, ok, fail,
               ignored, muted, last_seen)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(kind, source, program, role, word) DO UPDATE SET
               shown=excluded.shown, ok=excluded.ok, fail=excluded.fail,
               ignored=excluded.ignored, muted=excluded.muted, last_seen=excluded.last_seen",
        )?;
        for (key, tally) in rows {
            let (kind, source, program, role, word): (_, _, &[u8], _, &[u8]) = match key {
                Key::Rung { source, program } => ("rung", source.name(), program, "", b""),
                Key::Word(word) => ("word", "", &word.program, word.role.name(), &word.from),
            };
            upsert.execute(params![
                kind,
                source,
                program,
                role,
                word,
                tally.shown,
                tally.ok,
                tally.fail,
                tally.ignored,
                i64::from(tally.muted),
                tally.last_seen,
            ])?;
        }
    }
    transaction.commit()
}

/// The word summary as stored, and the highest history row it covers.
#[derive(Debug, Default)]
pub struct Stored {
    /// Stored per-word counts.
    pub rows: Vec<WordRow>,
    /// Stored word fixes with their keys.
    pub fixes: Vec<(WordKey, Rewrite)>,
    /// Highest history row id the summary covers.
    pub through: i64,
}

/// The stored summary, or `None` when there is none yet. Any row it cannot read
/// is an error: a summary is rebuilt, not half trusted.
pub fn load_words(conn: &Connection) -> rusqlite::Result<Option<Stored>> {
    let tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('flazsh_hints_words', 'flazsh_hints_word_fixes', 'flazsh_hints_state')",
        [],
        |row| row.get(0),
    )?;
    if tables < 3 {
        return Ok(None);
    }
    let through: Option<i64> = conn
        .query_row(
            "SELECT value FROM flazsh_hints_state WHERE key='words_through'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(through) = through else {
        return Ok(None);
    };
    let rule: Option<i64> = conn
        .query_row(
            "SELECT value FROM flazsh_hints_state WHERE key='words_rule'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if rule != Some(WORDS_RULE) {
        return Ok(None);
    }
    let role = |row: &Row<'_>, index: usize| -> rusqlite::Result<Role> {
        let name: String = row.get(index)?;
        Role::parse(&name).ok_or_else(|| corrupt(index, format!("unknown role {name:?}")))
    };
    let mut stored = Stored {
        through,
        ..Stored::default()
    };
    let mut statement = conn.prepare_cached(
        "SELECT program, role, context, word, worked, failed, lost, last_seen, first_ok, last_lost
         FROM flazsh_hints_words",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        stored.rows.push(WordRow {
            program: row.get::<_, Vec<u8>>(0)?.into(),
            role: role(row, 1)?,
            context: row.get::<_, Vec<u8>>(2)?.into(),
            word: row.get::<_, Vec<u8>>(3)?.into(),
            worked: int(row, 4)?,
            failed: int(row, 5)?,
            lost: int(row, 6)?,
            last_seen: row.get(7)?,
            first_ok: row.get(8)?,
            last_lost: row.get(9)?,
        });
    }
    let mut statement = conn.prepare_cached(
        "SELECT program, role, word, fixed, count, session_a, session_b, distinct_sessions, last_seen
         FROM flazsh_hints_word_fixes",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let key = WordKey {
            program: row.get::<_, Vec<u8>>(0)?.into(),
            role: role(row, 1)?,
            from: row.get::<_, Vec<u8>>(2)?.into(),
        };
        stored.fixes.push((
            key,
            Rewrite {
                to: row.get::<_, Vec<u8>>(3)?.into(),
                count: int(row, 4)?,
                sessions: [row.get::<_, i64>(5)? as u64, row.get::<_, i64>(6)? as u64],
                distinct: int(row, 7)?,
                last_seen: row.get(8)?,
            },
        ));
    }
    Ok(Some(stored))
}

/// Replace the summary with the vocabulary and word fixes held, covering history
/// rows up to `through`, in one transaction.
pub fn save_words(
    conn: &mut Connection,
    vocabulary: &Vocabulary,
    rewrites: &Rewrites,
    through: i64,
) -> rusqlite::Result<()> {
    let transaction = conn.transaction()?;
    transaction
        .execute_batch("DELETE FROM flazsh_hints_words; DELETE FROM flazsh_hints_word_fixes;")?;
    {
        let mut insert = transaction.prepare_cached(
            "INSERT OR REPLACE INTO flazsh_hints_words(program, role, context, word, worked, failed, lost, last_seen,
               first_ok, last_lost)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        for row in vocabulary.rows() {
            insert.execute(params![
                row.program.as_ref(),
                row.role.name(),
                row.context.as_ref(),
                row.word.as_ref(),
                row.worked,
                row.failed,
                row.lost,
                row.last_seen,
                row.first_ok,
                row.last_lost,
            ])?;
        }
        let mut insert = transaction.prepare_cached(
            "INSERT OR REPLACE INTO flazsh_hints_word_fixes(program, role, word, fixed, count, session_a,
               session_b, distinct_sessions, last_seen)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for (key, answers) in rewrites.iter() {
            for answer in answers {
                insert.execute(params![
                    key.program.as_ref(),
                    key.role.name(),
                    key.from.as_ref(),
                    answer.to.as_ref(),
                    answer.count,
                    answer.sessions[0] as i64,
                    answer.sessions[1] as i64,
                    answer.distinct,
                    answer.last_seen,
                ])?;
            }
        }
    }
    transaction.execute(
        "INSERT INTO flazsh_hints_state(key, value) VALUES('words_through', ?1)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [through],
    )?;
    transaction.execute(
        "INSERT INTO flazsh_hints_state(key, value) VALUES('words_rule', ?1)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [WORDS_RULE],
    )?;
    transaction.commit()
}

/// Read the named counter from the state table; 0 when absent.
pub fn counter(conn: &Connection, key: &str) -> rusqlite::Result<u64> {
    let value: Option<i64> = conn
        .query_row(
            "SELECT value FROM flazsh_hints_state WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.map_or(0, |value| u64::try_from(value).unwrap_or(0)))
}

/// Store a named counter in the state table.
pub fn set_counter(conn: &Connection, key: &str, value: u64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO flazsh_hints_state(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value as i64],
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        create(&connection).unwrap();
        connection
    }

    fn record(signature: &[u8], fix: &[u8], ok: u32, state: State) -> Record {
        Record {
            exit_status: 1,
            signature: signature.to_vec(),
            model: String::new(),
            fix: fix.to_vec(),
            source: Source::History,
            shows: 3,
            ok,
            sessions: 2,
            ok_session: u64::MAX - 7,
            ignored: 1,
            state,
            last_seen: 42,
        }
    }

    #[test]
    fn create_twice_is_fine() {
        let connection = connection();
        create(&connection).unwrap();
    }

    #[test]
    fn save_then_load_round_trips() {
        let mut connection = connection();
        let saved = vec![
            record(b"git stauts", b"git status", 2, State::Promoted),
            record(b"cargo biuld", b"cargo build", 0, State::Demoted),
        ];
        save(&mut connection, &saved).unwrap();
        let loaded = load(&connection).unwrap();
        assert!(loaded.skipped.is_empty());
        let mut loaded = loaded.records;
        loaded.sort_by(|a, b| a.signature.cmp(&b.signature));
        let mut expected = saved;
        expected.sort_by(|a, b| a.signature.cmp(&b.signature));
        assert_eq!(loaded, expected);
    }

    #[test]
    fn saving_a_changed_record_overwrites_it() {
        let mut connection = connection();
        save(
            &mut connection,
            &[record(b"git stauts", b"git status", 1, State::Unverified)],
        )
        .unwrap();
        save(
            &mut connection,
            &[record(b"git stauts", b"git status", 5, State::Promoted)],
        )
        .unwrap();
        let loaded = load(&connection).unwrap().records;
        assert_eq!(loaded.len(), 1);
        assert_eq!((loaded[0].ok, loaded[0].state), (5, State::Promoted));
    }

    #[test]
    fn an_unreadable_row_is_skipped_and_reported() {
        let mut connection = connection();
        save(
            &mut connection,
            &[record(b"git stauts", b"git status", 2, State::Promoted)],
        )
        .unwrap();
        let bad = "INSERT INTO flazsh_hints_learned VALUES(x'67', x'', 1, x'677a', '', x'7a', ?1, 1, 1, 1, 0, 0, 0, 1)";
        connection.execute(bad, ["from-the-future"]).unwrap();
        connection
            .execute(
                "INSERT INTO flazsh_hints_learned VALUES(x'68', x'', 1, x'687a', '', x'7a', 'history', 99999999999, 1, 1, 0, 0, 0, 1)",
                [],
            )
            .unwrap();
        let loaded = load(&connection).unwrap();
        assert_eq!(loaded.records.len(), 1);
        assert_eq!(loaded.skipped.len(), 2, "{:?}", loaded.skipped);
        assert!(loaded.skipped[0].contains("unknown source"));
        assert!(loaded.skipped[1].contains("out of range"));
    }

    #[test]
    fn outcomes_round_trip_and_an_unreadable_row_is_skipped() {
        let mut connection = connection();
        let rung = Key::Rung {
            source: Source::History,
            program: b"git"[..].into(),
        };
        let word = Key::Word(WordKey {
            program: b"git"[..].into(),
            role: Role::Subcommand,
            from: b"mrge"[..].into(),
        });
        let tally = Tally {
            shown: 4,
            ok: 1,
            fail: 1,
            ignored: 2,
            muted: true,
            last_seen: 77,
        };
        save_outcomes(
            &mut connection,
            &[(rung.clone(), tally), (word, Tally::default())],
        )
        .unwrap();
        save_outcomes(&mut connection, &[(rung, Tally { shown: 5, ..tally })]).unwrap();
        connection
            .execute(
                "INSERT INTO flazsh_hints_outcomes VALUES('rung', 'from-the-future', x'67', '', x'', 1, 0, 0, 0, 0, 1)",
                [],
            )
            .unwrap();
        let loaded = load_outcomes(&connection).unwrap();
        assert_eq!(loaded.rows.len(), 2);
        assert_eq!(loaded.skipped.len(), 1, "{:?}", loaded.skipped);
        assert!(loaded
            .rows
            .iter()
            .any(|(key, tally)| matches!(key, Key::Rung { .. })
                && tally.shown == 5
                && tally.muted));
    }

    #[test]
    fn counters_round_trip_and_missing_is_zero() {
        let connection = connection();
        assert_eq!(counter(&connection, "applied").unwrap(), 0);
        set_counter(&connection, "applied", 4).unwrap();
        set_counter(&connection, "applied", 5).unwrap();
        assert_eq!(counter(&connection, "applied").unwrap(), 5);
        assert_eq!(counter(&connection, "other").unwrap(), 0);
    }

    fn busy() -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("database is locked".into()),
        )
    }

    #[test]
    fn a_busy_batch_is_saved_with_the_next_one_in_order() {
        let mut carried: Vec<u32> = Vec::new();
        let mut saved: Vec<Vec<u32>> = Vec::new();
        let first = save_carried(&mut carried, vec![1, 2], |_| Err(busy())).unwrap();
        assert_eq!(first, 0);
        assert_eq!(carried, vec![1, 2]);
        let second = save_carried(&mut carried, vec![3], |rows| {
            saved.push(rows.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(second, 0);
        assert_eq!(saved, vec![vec![1, 2, 3]]);
        assert!(carried.is_empty());
    }

    #[test]
    fn a_carry_past_the_limit_drops_the_oldest_rows() {
        let mut carried: Vec<usize> = Vec::new();
        let batch: Vec<usize> = (0..CARRY_LIMIT).collect();
        save_carried(&mut carried, batch, |_| Err(busy())).unwrap();
        let dropped = save_carried(&mut carried, vec![CARRY_LIMIT, CARRY_LIMIT + 1], |_| {
            Err(busy())
        })
        .unwrap();
        assert_eq!(dropped, 2);
        assert_eq!(carried.len(), CARRY_LIMIT);
        assert_eq!(carried.first(), Some(&2));
        assert_eq!(carried.last(), Some(&(CARRY_LIMIT + 1)));
    }

    #[test]
    fn another_error_drops_the_batch_and_reports_it() {
        let mut carried: Vec<u32> = vec![9];
        let failure = rusqlite::Error::QueryReturnedNoRows;
        let result = save_carried(&mut carried, vec![1], |_| Err(failure));
        assert!(result.is_err());
        assert!(carried.is_empty());
    }

    #[test]
    fn a_writer_waits_for_a_short_lock_and_saves() {
        let path =
            std::env::temp_dir().join(format!("flazsh-hints-busy-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        create(&Connection::open(&path).unwrap()).unwrap();
        let (locked, ready) = std::sync::mpsc::channel();
        let holder_path = path.clone();
        let holder = std::thread::spawn(move || {
            let holder = Connection::open(&holder_path).unwrap();
            holder.execute_batch("BEGIN IMMEDIATE").unwrap();
            locked.send(()).unwrap();
            std::thread::sleep(Duration::from_secs(1));
            holder.execute_batch("COMMIT").unwrap();
        });
        ready.recv().unwrap();
        let mut writer = open(&path, true).unwrap();
        let started = std::time::Instant::now();
        save(
            &mut writer,
            &[record(b"git stauts", b"git status", 2, State::Promoted)],
        )
        .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(500));
        holder.join().unwrap();
        assert_eq!(load(&writer).unwrap().records.len(), 1);
        let _ = std::fs::remove_file(&path);
    }
}
