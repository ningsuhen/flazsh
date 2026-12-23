//! One-time history import into flazsh's histdb-schema database, from a zsh
//! history file and from a zsh-histdb SQLite database.
use anyhow::Result;
use flazsh_history::History;
use rusqlite::{params, Connection, OpenFlags};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub command: Vec<u8>,
    pub host: Vec<u8>,
    pub directory: Vec<u8>,
    pub started: i64,
    pub duration: i64,
    pub status: i64,
}

/// zsh writes its history file metafied: a byte it reserves (NUL, 0x83 to 0xa2) is stored as
/// `Meta` (0x83) and the byte XOR 32. UTF-8 continuation bytes fall in that range, so an arrow,
/// most CJK and every emoji arrive escaped. Undo it as zsh does when it reads a line; a lone
/// `Meta` at the end of a line is kept.
fn unmetafy(line: &[u8]) -> Vec<u8> {
    const META: u8 = 0x83;
    let mut plain = Vec::with_capacity(line.len());
    let mut bytes = line.iter().copied();
    while let Some(byte) = bytes.next() {
        plain.push(match byte {
            META => bytes.next().map_or(META, |escaped| escaped ^ 32),
            _ => byte,
        });
    }
    plain
}

/// Parse a zsh history file: plain lines or `: <start>:<duration>;<command>`
/// (EXTENDED_HISTORY), where a trailing backslash continues the command.
pub fn parse_histfile(bytes: &[u8]) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut open = false;
    for raw in bytes.split(|&b| b == b'\n') {
        let raw = &unmetafy(raw)[..];
        if open {
            let last = entries.last_mut().expect("open entry exists");
            last.command.pop(); // the continuation backslash
            last.command.push(b'\n');
            last.command.extend_from_slice(raw);
            open = raw.ends_with(b"\\");
            continue;
        }
        if raw.is_empty() {
            continue;
        }
        let (started, duration, command) = extended(raw).unwrap_or((0, 0, raw));
        entries.push(Entry {
            command: command.to_vec(),
            host: Vec::new(),
            directory: Vec::new(),
            started,
            duration,
            status: 0,
        });
        open = command.ends_with(b"\\");
    }
    entries
}

fn extended(line: &[u8]) -> Option<(i64, i64, &[u8])> {
    let rest = line.strip_prefix(b": ")?;
    let colon = rest.iter().position(|&b| b == b':')?;
    let semi = rest.iter().position(|&b| b == b';')?;
    let number = |bytes: &[u8]| std::str::from_utf8(bytes).ok()?.trim().parse().ok();
    Some((
        number(&rest[..colon])?,
        number(&rest[colon + 1..semi])?,
        &rest[semi + 1..],
    ))
}

/// Read every entry of a zsh-histdb database (commands/places/history).
pub fn read_histdb(path: &Path) -> Result<Vec<Entry>> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = db.prepare(
        "SELECT CAST(c.argv AS BLOB), CAST(COALESCE(p.host,'') AS BLOB), CAST(COALESCE(p.dir,'') AS BLOB),
                COALESCE(h.start_time,0), COALESCE(h.duration,0), COALESCE(h.exit_status,0)
         FROM history h JOIN commands c ON c.id=h.command_id LEFT JOIN places p ON p.id=h.place_id
         ORDER BY h.id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(Entry {
            command: row.get(0)?,
            host: row.get(1)?,
            directory: row.get(2)?,
            started: row.get(3)?,
            duration: row.get(4)?,
            status: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// What an import added, enough to undo it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Added {
    pub first_history: i64,
    pub last_history: i64,
    pub command_floor: i64,
    pub place_floor: i64,
    pub count: usize,
}

fn max_id(db: &Connection, table: &str) -> Result<i64> {
    Ok(db.query_row(
        &format!("SELECT COALESCE(MAX(id),0) FROM {table}"),
        [],
        |row| row.get(0),
    )?)
}

/// Append `entries` to the flazsh database in one transaction.
pub fn add(database: &Path, entries: &[Entry]) -> Result<Added> {
    if let Some(parent) = database.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let history = History::open(database)?;
    let db = history.connection();
    db.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<Added> {
        let command_floor = max_id(db, "commands")?;
        let place_floor = max_id(db, "places")?;
        let history_floor = max_id(db, "history")?;
        for entry in entries {
            let command = String::from_utf8_lossy(&entry.command);
            let host = String::from_utf8_lossy(&entry.host);
            let directory = String::from_utf8_lossy(&entry.directory);
            db.execute("INSERT INTO commands(argv) VALUES (?1)", [&*command])?;
            db.execute(
                "INSERT INTO places(host,dir) VALUES (?1,?2)",
                [&*host, &*directory],
            )?;
            db.execute(
                "INSERT INTO history(session,command_id,place_id,exit_status,start_time,duration)
                 VALUES (0,(SELECT id FROM commands WHERE argv=?1),
                         (SELECT id FROM places WHERE host=?2 AND dir=?3),?4,?5,?6)",
                params![
                    &*command,
                    &*host,
                    &*directory,
                    entry.status,
                    entry.started,
                    entry.duration
                ],
            )?;
        }
        Ok(Added {
            first_history: history_floor + 1,
            last_history: max_id(db, "history")?,
            command_floor,
            place_floor,
            count: entries.len(),
        })
    })();
    match result {
        Ok(added) => {
            db.execute_batch("COMMIT")?;
            Ok(added)
        }
        Err(error) => {
            let _ = db.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// Undo `add`: drop the imported history rows and the commands/places it created
/// that nothing else references.
pub fn remove(database: &Path, added: &Added) -> Result<()> {
    let history = History::open(database)?;
    let db = history.connection();
    db.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<()> {
        db.execute(
            "DELETE FROM history WHERE id BETWEEN ?1 AND ?2",
            [added.first_history, added.last_history],
        )?;
        db.execute(
            "DELETE FROM commands WHERE id>?1 AND id NOT IN (SELECT command_id FROM history)",
            [added.command_floor],
        )?;
        db.execute(
            "DELETE FROM places WHERE id>?1 AND id NOT IN (SELECT place_id FROM history)",
            [added.place_floor],
        )?;
        Ok(())
    })();
    match result {
        Ok(()) => Ok(db.execute_batch("COMMIT")?),
        Err(error) => {
            let _ = db.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}
