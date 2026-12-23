//! One connection per owning thread. No disk work belongs on the reactor.
//! DURABLE may be sent only after `commit` returns successfully.
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub mod feedback;
pub mod pairs;
mod prefix;
pub mod search;
pub mod suggest;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("invalid history event: {0}")]
    Invalid(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// Client-generated identity, unchanged across daemon reconnects/restarts.
    pub session: String,
    /// Every retained event consumes one sequence number, beginning at one.
    pub sequence: u64,
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    Begin {
        command: Vec<u8>,
        host: Vec<u8>,
        directory: Vec<u8>,
        /// Unix epoch milliseconds; legacy histdb is normalized to seconds.
        started: i64,
    },
    End {
        begin_sequence: u64,
        exit_status: i32,
        /// Unix epoch milliseconds.
        finished: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watermark {
    pub session: String,
    /// Contiguous accounted sequence: recorded events or audited lost ranges.
    pub sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapReason {
    RetryBufferOverflow,
    OversizedEvent,
}
impl GapReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RetryBufferOverflow => "retry-buffer-overflow",
            Self::OversizedEvent => "oversized-event",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "retry-buffer-overflow" => Some(Self::RetryBufferOverflow),
            "oversized-event" => Some(Self::OversizedEvent),
            _ => None,
        }
    }
}
/// An audited range of lost events, never a substitute history command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingGap {
    pub session: String,
    pub first: u64,
    pub last: u64,
    pub reason: GapReason,
}
impl RecordingGap {
    pub fn validate(&self) -> Result<()> {
        if self.session.is_empty()
            || self.session.len() > 128
            || self.first == 0
            || self.last < self.first
            || self.last > i64::MAX as u64
        {
            return Err(Error::Invalid("recording gap identity or range"));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GapReceipt {
    pub gap: RecordingGap,
    /// Contiguous accounted cursor: recorded events OR explicitly audited loss.
    /// This is not a claim that lost commands were persisted.
    pub watermark: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub id: i64,
    pub text: Vec<u8>,
    pub last_seen: i64,
}

/// A recorded command and how its runs went, for choosing what to forget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRuns {
    pub id: i64,
    pub text: Vec<u8>,
    pub runs: u64,
    /// Runs that exited 127: the shell found no such command (typically a typo).
    pub not_found: u64,
    pub last_seen: i64,
}

/// What `forget` erased. `kept` runs are still above their session's
/// watermark and may be replayed, so they stay until the shell acknowledges them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Forgotten {
    pub commands: u64,
    pub runs: u64,
    pub kept: u64,
}

/// Per-command usage kept between refreshes, in text order: the search index and
/// the suggestion catalog both sort by text, so their builds see presorted input.
/// Both share its texts.
pub struct Corpus {
    usage: Vec<suggest::Usage>,
    last_id: i64,
    rows: i64,
    scored_at: i64,
    /// Folded runs still awaiting their exit status (history id, text): an END
    /// updates its row in place, so only these re-reads can see a late 127.
    pending: Vec<(i64, Arc<[u8]>)>,
}

/// Runs awaiting an exit status are tracked for a day, at most this many; any
/// beyond are taken as found, which only ever keeps a suggestion visible.
const MAX_PENDING: usize = 4096;
const PENDING_HORIZON: i64 = 86400;

impl Corpus {
    pub fn usage(&self) -> &[suggest::Usage] {
        &self.usage
    }

    /// The instant the decayed counts are scored at.
    pub fn scored_at(&self) -> i64 {
        self.scored_at
    }

    /// Ages every decayed count from `scored_at` to `now`. Exact for the
    /// exponential decay: each row's age grows by the same interval.
    fn decay_to(&mut self, now: i64) {
        let elapsed = now.saturating_sub(self.scored_at);
        if elapsed > 0 {
            let (short, long) = suggest::decay(elapsed as f64);
            for entry in &mut self.usage {
                entry.short_count *= short;
                entry.long_count *= long;
            }
            self.scored_at = now;
        }
    }

    /// One appended row, scored at its own start time.
    fn record(&mut self, run: Run<'_>, now: i64) {
        let Run {
            id,
            command_id,
            started,
            text,
            exit_status,
        } = run;
        let at = match self
            .usage
            .binary_search_by(|entry| entry.text.as_ref().cmp(text))
        {
            Ok(at) => at,
            Err(at) => {
                // Not `shrink_to_fit` per command (a multi-MB copy each time), and not
                // the default doubling either: grow in small fixed steps.
                if self.usage.len() == self.usage.capacity() {
                    self.usage.reserve_exact(1024);
                }
                self.usage.insert(
                    at,
                    suggest::Usage {
                        command_id,
                        text: Arc::from(text),
                        occurrences: 0,
                        short_count: 0.0,
                        long_count: 0.0,
                        last_seen: started,
                        origin: suggest::Origin::Unknown,
                        not_found: 0,
                    },
                );
                at
            }
        };
        let entry = &mut self.usage[at];
        entry.occurrences += 1;
        entry.last_seen = entry.last_seen.max(started);
        // A run stamped ahead of `now` (client clock ahead, NTP step back) counts as now.
        entry.add_decayed(1.0, now.saturating_sub(started).max(0));
        match exit_status {
            Some(127) => entry.not_found = entry.not_found.saturating_add(1),
            None if self.pending.len() < MAX_PENDING => {
                self.pending.push((id, Arc::clone(&entry.text)));
            }
            _ => {}
        }
    }

    /// Re-read pending runs; count those that finished with 127. Returns whether
    /// any count changed.
    fn settle(&mut self, transaction: &Transaction<'_>) -> Result<bool> {
        if self.pending.is_empty() {
            return Ok(false);
        }
        let mut statement =
            transaction.prepare_cached("SELECT exit_status FROM history WHERE id=?1")?;
        let statuses = self
            .pending
            .iter()
            .map(|(id, _)| {
                statement
                    .query_row([id], |row| row.get::<_, Option<i32>>(0))
                    .optional()
            })
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut changed = false;
        let mut statuses = statuses.into_iter();
        let pending = std::mem::take(&mut self.pending);
        for (id, text) in pending {
            match statuses.next().flatten() {
                Some(None) => self.pending.push((id, text)),
                Some(Some(127)) => {
                    if let Ok(at) = self
                        .usage
                        .binary_search_by(|entry| entry.text.as_ref().cmp(&text))
                    {
                        let entry = &mut self.usage[at];
                        entry.not_found = entry.not_found.saturating_add(1);
                        changed = true;
                    }
                }
                // Finished otherwise, or erased.
                _ => {}
            }
        }
        Ok(changed)
    }
}

/// One history row as `advance` folds it.
struct Run<'a> {
    id: i64,
    command_id: i64,
    started: i64,
    text: &'a [u8],
    exit_status: Option<i32>,
}

static OPEN_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

/// History database connections currently open in this process (a gauge).
pub fn open_connections() -> usize {
    OPEN_CONNECTIONS.load(Ordering::Relaxed)
}

/// The most a writer keeps of the WAL file after a checkpoint resets it.
pub const WAL_LIMIT_BYTES: i64 = 4 * 1024 * 1024;

/// A counted connection with an explicit small page cache. SQLite's default is
/// 2 MiB per connection and the daemon holds several; every query here is a
/// bounded index/range read and the OS page cache already backs the file, so
/// each connection keeps 512 KiB. Every connection to the history file goes
/// through here so none gets the default and the count stays honest.
pub struct Lean(Connection);

impl Lean {
    pub fn new(connection: Connection) -> rusqlite::Result<Self> {
        connection.busy_timeout(Duration::from_millis(250))?;
        connection.pragma_update(None, "cache_size", -512)?;
        // A reader that pins the WAL lets it grow past the autocheckpoint size,
        // and SQLite keeps the file at its high-water mark. Whichever writer
        // restarts the log truncates it to its own limit, so every connection to
        // the file carries one (harmless on a read-only connection).
        connection.pragma_update(None, "journal_size_limit", WAL_LIMIT_BYTES)?;
        OPEN_CONNECTIONS.fetch_add(1, Ordering::Relaxed);
        Ok(Self(connection))
    }

    pub fn open_readonly(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        Self::new(Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?)
    }
}

impl Drop for Lean {
    fn drop(&mut self) {
        OPEN_CONNECTIONS.fetch_sub(1, Ordering::Relaxed);
    }
}

impl std::ops::Deref for Lean {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.0
    }
}

impl std::ops::DerefMut for Lean {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.0
    }
}

/// Keep the history file to its owner: it holds every command typed, secrets on a command line
/// included, and zsh writes its own history 0600. A new file is created 0600 (SQLite gives the
/// WAL and shared-memory files the database's mode); an existing one, with its `-wal` and
/// `-shm`, loses its group and other bits. Owner bits never change, so a read-only file stays
/// read-only. Best effort: what this user cannot create or chmod is left to SQLite's own error.
fn keep_private(path: &Path) {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let name = path.as_os_str().as_encoded_bytes();
    if name.is_empty() || name.starts_with(b":") || name.starts_with(b"file:") {
        return; // in-memory, temporary or URI database: no file of that name
    }
    let _ = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path);
    for suffix in ["", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        let Ok(metadata) = std::fs::metadata(&file) else {
            continue;
        };
        let mode = metadata.permissions().mode();
        // Regular files only: a path that names a directory by mistake keeps its mode.
        if metadata.is_file() && mode & 0o077 != 0 {
            let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode & 0o700));
        }
    }
}

/// The connection is `Send`, not `Sync`: move it to one dedicated history thread.
pub struct History {
    connection: Lean,
}

impl History {
    /// Inspect an existing corpus without migrations or changes to live history.
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            connection: Lean::open_readonly(path)?,
        })
    }

    /// The read connection, for the owning thread's ad-hoc queries.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        keep_private(path.as_ref());
        let connection = Lean::new(Connection::open(path)?)?;
        if rusqlite::version_number() < 3_051_003 {
            return Err(Error::Invalid("SQLite 3.51.3 or newer is required"));
        }
        connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA fullfsync=ON;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS commands (
               id INTEGER PRIMARY KEY AUTOINCREMENT, argv TEXT,
               UNIQUE(argv) ON CONFLICT IGNORE);
             CREATE TABLE IF NOT EXISTS places (
               id INTEGER PRIMARY KEY AUTOINCREMENT, host TEXT, dir TEXT,
               UNIQUE(host,dir) ON CONFLICT IGNORE);
             CREATE TABLE IF NOT EXISTS history (
               id INTEGER PRIMARY KEY AUTOINCREMENT, session INT,
               command_id INT REFERENCES commands(id), place_id INT REFERENCES places(id),
               exit_status INT, start_time INT, duration INT);
             CREATE INDEX IF NOT EXISTS hist_time ON history(start_time);
             CREATE INDEX IF NOT EXISTS hist_cmd ON history(command_id);
             CREATE TABLE IF NOT EXISTS flazsh_sessions (
               token TEXT PRIMARY KEY, legacy_session INTEGER NOT NULL UNIQUE,
               watermark INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS flazsh_events (
               session TEXT NOT NULL REFERENCES flazsh_sessions(token),
               sequence INTEGER NOT NULL CHECK(sequence>0),
               payload BLOB NOT NULL, history_id INTEGER NOT NULL REFERENCES history(id),
               PRIMARY KEY(session,sequence));
             CREATE TABLE IF NOT EXISTS flazsh_gaps (
               session TEXT NOT NULL REFERENCES flazsh_sessions(token),
               first_sequence INTEGER NOT NULL CHECK(first_sequence>0),
               last_sequence INTEGER NOT NULL CHECK(last_sequence>=first_sequence),
               reason TEXT NOT NULL CHECK(reason IN ('retry-buffer-overflow','oversized-event')),
               PRIMARY KEY(session,first_sequence));
             CREATE TABLE IF NOT EXISTS flazsh_visits (
               directory BLOB PRIMARY KEY, visits INTEGER NOT NULL, last_seen INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS flazsh_timing (
               history_id INTEGER PRIMARY KEY REFERENCES history(id),
               started_ms INTEGER NOT NULL, finished_ms INTEGER);",
        )?;
        Ok(Self { connection })
    }

    /// Atomically persist at most 128 events / 64 KiB. Duplicate replay is a no-op;
    /// conflicting replay is an error. Watermarks include committed loss audits;
    /// they never imply that commands inside those lost ranges were recorded.
    pub fn commit(&mut self, events: &[Event]) -> Result<Vec<Watermark>> {
        if events.len() > 128 {
            return Err(Error::Invalid("batch exceeds 128 events"));
        }
        if events.iter().any(|event| match event.kind {
            EventKind::Begin { started, .. } => started < 0,
            EventKind::End { finished, .. } => finished < 0,
        }) {
            return Err(Error::Invalid("negative timestamp"));
        }
        let bytes = events
            .iter()
            .try_fold(0usize, |total, event| {
                let data_len = match &event.kind {
                    EventKind::Begin {
                        command,
                        host,
                        directory,
                        ..
                    } => 33usize
                        .checked_add(command.len())?
                        .checked_add(host.len())?
                        .checked_add(directory.len())?,
                    EventKind::End { .. } => 21,
                };
                total
                    .checked_add(data_len)?
                    .checked_add(event.session.len())
            })
            .ok_or(Error::Invalid("batch exceeds 64 KiB"))?;
        if bytes > 65536 {
            return Err(Error::Invalid("batch exceeds 64 KiB"));
        }
        let payloads: Vec<_> = events.iter().map(payload).collect();
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut sessions = BTreeSet::new();
        for (event, data) in events.iter().zip(&payloads) {
            if event.session.is_empty()
                || event.session.len() > 128
                || event.sequence == 0
                || event.sequence > i64::MAX as u64
            {
                return Err(Error::Invalid("session or sequence out of range"));
            }
            let previous: Option<Vec<u8>> = transaction
                .query_row(
                    "SELECT payload FROM flazsh_events WHERE session=?1 AND sequence=?2",
                    params![event.session, event.sequence as i64],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(previous) = previous {
                if previous != *data {
                    return Err(Error::Invalid("conflicting replay"));
                }
                sessions.insert(event.session.as_str());
                continue;
            }
            if overlaps_gap(&transaction, &event.session, event.sequence, event.sequence)? {
                return Err(Error::Invalid("event overlaps recorded loss"));
            }
            ensure_session(&transaction, &event.session)?;
            let history_id = insert_event(&transaction, event)?;
            transaction.execute(
                "INSERT INTO flazsh_events(session,sequence,payload,history_id) VALUES(?1,?2,?3,?4)",
                params![event.session, event.sequence as i64, data, history_id]
            )?;
            sessions.insert(event.session.as_str());
        }
        let mut watermarks = Vec::new();
        for session in sessions {
            let watermark = advance_watermark(&transaction, session)?;
            watermarks.push(Watermark {
                session: session.to_owned(),
                sequence: watermark as u64,
            });
        }
        transaction.commit()?;
        Ok(watermarks)
    }

    /// Durably audit loss at exactly the next unaccounted sequence. Exact replay
    /// is idempotent; actual events and conflicting/overlapping gaps are rejected.
    /// FULL/fullfsync commits before a receipt is returned. Range width is O(1).
    pub fn record_gap(&mut self, gap: &RecordingGap) -> Result<GapReceipt> {
        gap.validate()?;
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous = transaction.query_row(
            "SELECT last_sequence,reason FROM flazsh_gaps WHERE session=?1 AND first_sequence=?2",
            params![gap.session,gap.first as i64],
            |row| Ok((row.get::<_,i64>(0)?,row.get::<_,String>(1)?))).optional()?;
        if let Some((last, reason)) = previous {
            if last as u64 != gap.last || reason != gap.reason.as_str() {
                return Err(Error::Invalid("conflicting gap replay"));
            }
        } else {
            ensure_session(&transaction, &gap.session)?;
            let watermark: i64 = transaction.query_row(
                "SELECT watermark FROM flazsh_sessions WHERE token=?1",
                [&gap.session],
                |row| row.get(0),
            )?;
            if watermark == i64::MAX || gap.first != watermark as u64 + 1 {
                return Err(Error::Invalid("gap must start after contiguous watermark"));
            }
            if transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM flazsh_events WHERE session=?1 AND sequence BETWEEN ?2 AND ?3)",
                params![gap.session,gap.first as i64,gap.last as i64],|row|row.get::<_,bool>(0))?
                || overlaps_gap(&transaction, &gap.session, gap.first, gap.last)? {
                return Err(Error::Invalid("gap overlaps recorded data"));
            }
            transaction.execute("INSERT INTO flazsh_gaps(session,first_sequence,last_sequence,reason) VALUES(?1,?2,?3,?4)",params![gap.session,gap.first as i64,gap.last as i64,gap.reason.as_str()])?;
        }
        let watermark = advance_watermark(&transaction, &gap.session)? as u64;
        transaction.commit()?;
        Ok(GapReceipt {
            gap: gap.clone(),
            watermark,
        })
    }

    pub fn watermark(&self, session: &str) -> Result<u64> {
        Ok(self
            .connection
            .query_row(
                "SELECT watermark FROM flazsh_sessions WHERE token=?1",
                [session],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0) as u64)
    }

    /// Every command with its last use, in text order (inspection and benchmarks).
    pub fn commands(&self) -> Result<Vec<Command>> {
        let mut statement = self.connection.prepare(
            "SELECT c.id,c.argv,MAX(h.start_time) FROM commands c JOIN history h ON h.command_id=c.id
             GROUP BY c.id ORDER BY c.argv COLLATE BINARY"
        )?;
        let commands = statement
            .query_map([], |row| {
                Ok(Command {
                    id: row.get(0)?,
                    text: row.get_ref(1)?.as_bytes()?.to_vec(),
                    last_seen: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(commands)
    }

    /// Every command with its run counts, most recently used first. One
    /// sequential scan folded here: SQL GROUP BY over every run either sorts
    /// them in a temp b-tree or visits them in index order, both 5-8x slower.
    pub fn command_runs(&self) -> Result<Vec<CommandRuns>> {
        let mut runs = std::collections::HashMap::<i64, (u64, u64, i64)>::new();
        let mut statement = self
            .connection
            .prepare("SELECT command_id,exit_status IS 127,start_time FROM history NOT INDEXED")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let Some(id) = row.get::<_, Option<i64>>(0)? else {
                continue;
            };
            let entry = runs.entry(id).or_insert((0, 0, i64::MIN));
            entry.0 += 1;
            entry.1 += u64::from(row.get::<_, bool>(1)?);
            entry.2 = entry.2.max(row.get::<_, Option<i64>>(2)?.unwrap_or(0));
        }
        drop(rows);
        let mut statement = self.connection.prepare("SELECT id,argv FROM commands")?;
        let mut rows = statement.query([])?;
        let mut commands = Vec::with_capacity(runs.len());
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            if let Some(&(runs, not_found, last_seen)) = runs.get(&id) {
                commands.push(CommandRuns {
                    id,
                    text: row
                        .get_ref(1)?
                        .as_bytes()
                        .map_err(rusqlite::Error::from)?
                        .to_vec(),
                    runs,
                    not_found,
                    last_seen,
                });
            }
        }
        commands.sort_unstable_by_key(|command| std::cmp::Reverse((command.last_seen, command.id)));
        Ok(commands)
    }

    /// Erase every run of each command: history rows, their timing and replay
    /// payloads, then the text once no run remains. Two kinds of run stay
    /// (counted in `kept`) because erasing them would break recording: one with
    /// an event above its session's watermark could be replayed and come back,
    /// and one still awaiting its END needs its BEGIN event to match. Readers
    /// notice on their next `advance`, which reloads in full when rows disappear.
    pub fn forget(&mut self, command_ids: &[i64]) -> Result<Forgotten> {
        const RUNS: &str = "SELECT id FROM history WHERE command_id=?1 AND id NOT IN (
               SELECT e.history_id FROM flazsh_events e
               JOIN flazsh_sessions s ON s.token=e.session JOIN history h ON h.id=e.history_id
               WHERE e.sequence>s.watermark OR h.exit_status IS NULL)";
        // Zero deleted cells instead of leaving the text in free pages.
        self.connection.execute_batch("PRAGMA secure_delete=ON")?;
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut forgotten = Forgotten::default();
        for id in command_ids {
            for table in ["flazsh_timing", "flazsh_events"] {
                transaction.execute(
                    &format!("DELETE FROM {table} WHERE history_id IN ({RUNS})"),
                    [id],
                )?;
            }
            forgotten.runs += transaction
                .execute(&format!("DELETE FROM history WHERE id IN ({RUNS})"), [id])?
                as u64;
            let kept: i64 = transaction.query_row(
                "SELECT COUNT(*) FROM history WHERE command_id=?1",
                [id],
                |row| row.get(0),
            )?;
            forgotten.kept += kept as u64;
            if kept == 0 {
                forgotten.commands +=
                    transaction.execute("DELETE FROM commands WHERE id=?1", [id])? as u64;
            }
        }
        transaction.commit()?;
        // Fold the WAL into the database and empty it: its frames still hold the
        // text as first written. A reader that outlasts the busy timeout fails this.
        let busy: i64 =
            self.connection
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        if busy != 0 {
            return Err(Error::Invalid(
                "forgotten text may remain in the WAL: a reader held it",
            ));
        }
        Ok(forgotten)
    }

    /// Read a consistent historical training snapshot off the interactive path.
    /// Cutoff row + time fence support chronological replay without future rows.
    /// Counts decay with 7/90-day horizons using day buckets (an approximation).
    pub fn suggestion_usage(&self, now: i64, cutoff: Option<i64>) -> Result<Vec<suggest::Usage>> {
        let transaction = self.connection.unchecked_transaction()?;
        let cutoff = match cutoff {
            Some(value) => value,
            None => newest(&transaction)?,
        };
        let usage = usage_through(&transaction, cutoff, now, now)?;
        transaction.commit()?;
        Ok(usage)
    }

    /// This connection's change counter: it moves when another connection commits.
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .connection
            .query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }

    /// Usage as the daemon would have seen it at `now`, through history row `cutoff`,
    /// sorted by text. For offline replay of the ranker; the daemon uses `corpus`.
    pub fn usage_as_of(&self, cutoff: i64, now: i64) -> Result<Vec<suggest::Usage>> {
        let transaction = self.connection.unchecked_transaction()?;
        let mut usage = usage_through(&transaction, cutoff, now, now)?;
        transaction.commit()?;
        usage.sort_unstable_by(|left, right| left.text.cmp(&right.text));
        Ok(usage)
    }

    /// Full usage load, plus the row fingerprint `advance` uses to stay incremental.
    pub fn corpus(&self, now: i64) -> Result<Corpus> {
        let transaction = self.connection.unchecked_transaction()?;
        let last_id = newest(&transaction)?;
        let rows = transaction.query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))?;
        // Every row through last_id, as `advance` folds them: none waits on the clock.
        let mut usage = usage_through(&transaction, last_id, i64::MAX, now)?;
        let mut statement = transaction.prepare(
            "SELECT h.id,c.argv FROM history h JOIN commands c ON c.id=h.command_id
             WHERE h.start_time>=?1 AND h.exit_status IS NULL AND h.id<=?2
             ORDER BY h.id DESC LIMIT ?3",
        )?;
        let pending = statement
            .query_map(
                params![now - PENDING_HORIZON, last_id, MAX_PENDING as i64],
                |row| Ok((row.get(0)?, Arc::from(row.get_ref(1)?.as_bytes()?))),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        transaction.commit()?;
        usage.sort_unstable_by(|left, right| left.text.cmp(&right.text));
        // Doubling growth left 65,536 slots for 47,458 entries (a 64-byte value each).
        usage.shrink_to_fit();
        Ok(Corpus {
            usage,
            last_id,
            rows,
            scored_at: now,
            pending,
        })
    }

    /// Fold rows appended since the last load into `corpus`: a commit then costs
    /// a primary-key range read, not three scans of the whole table (~1-3 s at
    /// 800k rows). Ids are AUTOINCREMENT, so a row count that disagrees with
    /// the appended range means rows were deleted: reload in full. Returns
    /// whether anything changed.
    pub fn advance(&self, corpus: &mut Corpus, now: i64) -> Result<bool> {
        let transaction = self.connection.unchecked_transaction()?;
        let (rows, last_id): (i64, i64) = transaction.query_row(
            "SELECT COUNT(*),COALESCE(MAX(id),0) FROM history",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let appended: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM history WHERE id>?1",
            [corpus.last_id],
            |row| row.get(0),
        )?;
        if rows - appended != corpus.rows {
            drop(transaction);
            *corpus = self.corpus(now)?;
            return Ok(true);
        }
        // An END only updates its row: settle earlier runs before the append check.
        let settled = corpus.settle(&transaction)?;
        if appended == 0 {
            return Ok(settled);
        }
        corpus.decay_to(now);
        let mut statement = transaction.prepare(
            "SELECT h.id,h.command_id,h.start_time,c.argv,h.exit_status FROM history h
             JOIN commands c ON c.id=h.command_id WHERE h.id>?1 AND h.id<=?2",
        )?;
        // No start_time filter: `last_id` moves past every row read here, so a row
        // stamped ahead of `now` that was skipped would never be folded in.
        let mut found = statement.query(params![corpus.last_id, last_id])?;
        while let Some(row) = found.next()? {
            corpus.record(
                Run {
                    id: row.get(0)?,
                    command_id: row.get(1)?,
                    started: row.get(2)?,
                    text: row.get_ref(3)?.as_bytes().map_err(rusqlite::Error::from)?,
                    exit_status: row.get(4)?,
                },
                now,
            );
        }
        drop(found);
        drop(statement);
        transaction.commit()?;
        corpus.last_id = last_id;
        corpus.rows = rows;
        Ok(true)
    }

    pub fn visit(&self, directory: &[u8], timestamp: i64) -> Result<()> {
        if timestamp < 0 {
            return Err(Error::Invalid("negative visit timestamp"));
        }
        self.connection.execute(
            "INSERT INTO flazsh_visits(directory,visits,last_seen) VALUES(?1,1,?2)
             ON CONFLICT(directory) DO UPDATE SET visits=visits+1,last_seen=MAX(last_seen,excluded.last_seen)",
            params![directory, timestamp / 1000]
        )?;
        Ok(())
    }

    pub fn directories(&self) -> Result<Vec<search::Directory>> {
        let mut statement = self
            .connection
            .prepare("SELECT directory,visits,last_seen FROM flazsh_visits")?;
        let directories = statement
            .query_map([], |row| {
                Ok(search::Directory {
                    path: row.get(0)?,
                    visits: row.get::<_, i64>(1)?.max(0) as u64,
                    last_seen: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(directories)
    }
}

/// Usage through history row `cutoff`, of runs started by `until`, scored at `now`:
/// occurrences, last use, and counts decayed with 7/90-day horizons using day buckets
/// (an approximation). A run stamped after `now` is scored as if run at `now`.
fn usage_through(
    transaction: &Transaction<'_>,
    cutoff: i64,
    until: i64,
    now: i64,
) -> Result<Vec<suggest::Usage>> {
    let mut statement = transaction.prepare(
        "SELECT c.id,c.argv,COUNT(*),MAX(h.start_time),SUM(h.exit_status IS 127) FROM commands c
         JOIN history h ON h.command_id=c.id WHERE h.id<=?1 AND h.start_time<=?2 GROUP BY c.id",
    )?;
    let mut usage = statement
        .query_map(params![cutoff, until], |row| {
            Ok(suggest::Usage {
                command_id: row.get(0)?,
                text: std::sync::Arc::from(row.get_ref(1)?.as_bytes()?),
                occurrences: row.get::<_, i64>(2)?.max(0) as u64,
                short_count: 0.0,
                long_count: 0.0,
                last_seen: row.get(3)?,
                origin: suggest::Origin::Unknown,
                not_found: row.get::<_, i64>(4)?.clamp(0, u32::MAX.into()) as u32,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let ids: std::collections::HashMap<_, _> = usage
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.command_id, index))
        .collect();
    let mut statement = transaction.prepare(
        "SELECT command_id,MAX(start_time),COUNT(*) FROM history
         WHERE id<=?1 AND start_time<=?2 GROUP BY command_id,start_time/86400",
    )?;
    let mut rows = statement.query(params![cutoff, until])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let seen: i64 = row.get(1)?;
        let count: i64 = row.get(2)?;
        if let Some(&index) = ids.get(&id) {
            usage[index].add_decayed(count.max(0) as f64, now.saturating_sub(seen).max(0));
        }
    }
    drop(rows);
    drop(statement);
    Ok(usage)
}

fn newest(transaction: &Transaction<'_>) -> Result<i64> {
    Ok(
        transaction.query_row("SELECT COALESCE(MAX(id),0) FROM history", [], |row| {
            row.get(0)
        })?,
    )
}

fn ensure_session(transaction: &Transaction<'_>, session: &str) -> Result<()> {
    transaction.execute(
        "INSERT OR IGNORE INTO flazsh_sessions(token,legacy_session)
         SELECT ?1,MAX(COALESCE((SELECT MAX(session) FROM history),-1),
           COALESCE((SELECT MAX(legacy_session) FROM flazsh_sessions),-1))+1",
        [session],
    )?;
    Ok(())
}
fn overlaps_gap(
    transaction: &Transaction<'_>,
    session: &str,
    first: u64,
    last: u64,
) -> Result<bool> {
    // Audits never overlap. Only the rightmost range starting before `last`
    // can intersect; use the primary key instead of scanning all old gaps.
    let previous = transaction.query_row(
        "SELECT last_sequence FROM flazsh_gaps WHERE session=?1 AND first_sequence<=?2 ORDER BY first_sequence DESC LIMIT 1",
        params![session,last as i64],|row|row.get::<_,i64>(0)).optional()?;
    Ok(previous.is_some_and(|end| end as u64 >= first))
}
fn advance_watermark(transaction: &Transaction<'_>, session: &str) -> Result<i64> {
    let mut watermark: i64 = transaction.query_row(
        "SELECT watermark FROM flazsh_sessions WHERE token=?1",
        [session],
        |row| row.get(0),
    )?;
    while watermark < i64::MAX {
        let next = watermark + 1;
        if let Some(last) = transaction
            .query_row(
                "SELECT last_sequence FROM flazsh_gaps WHERE session=?1 AND first_sequence=?2",
                params![session, next],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        {
            watermark = last;
        } else if transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM flazsh_events WHERE session=?1 AND sequence=?2)",
            params![session, next],
            |row| row.get::<_, bool>(0),
        )? {
            watermark = next;
        } else {
            break;
        }
    }
    transaction.execute(
        "UPDATE flazsh_sessions SET watermark=?2 WHERE token=?1",
        params![session, watermark],
    )?;
    Ok(watermark)
}

fn insert_event(transaction: &Transaction<'_>, event: &Event) -> Result<i64> {
    match &event.kind {
        EventKind::Begin {
            command,
            host,
            directory,
            started,
        } => {
            if command.is_empty() {
                return Err(Error::Invalid("empty command"));
            }
            transaction.execute(
                "INSERT OR IGNORE INTO commands(argv) VALUES(CAST(?1 AS TEXT))",
                [command],
            )?;
            transaction.execute(
                "INSERT OR IGNORE INTO places(host,dir) VALUES(CAST(?1 AS TEXT),CAST(?2 AS TEXT))",
                params![host, directory],
            )?;
            transaction.execute(
                "INSERT INTO history(session,command_id,place_id,start_time)
                 SELECT s.legacy_session,c.id,p.id,?4 FROM flazsh_sessions s,commands c,places p
                 WHERE s.token=?1 AND c.argv=CAST(?2 AS TEXT) AND p.host=CAST(?3 AS TEXT) AND p.dir=CAST(?5 AS TEXT)",
                params![event.session, command, host, started / 1000, directory]
            )?;
            let history_id = transaction.last_insert_rowid();
            transaction.execute(
                "INSERT INTO flazsh_timing(history_id,started_ms) VALUES(?1,?2)",
                params![history_id, started],
            )?;
            Ok(history_id)
        }
        EventKind::End {
            begin_sequence,
            exit_status,
            finished,
        } => {
            if *begin_sequence == 0 || *begin_sequence >= event.sequence {
                return Err(Error::Invalid("END must reference an earlier BEGIN"));
            }
            let id: Option<i64> = transaction.query_row(
                "SELECT history_id FROM flazsh_events WHERE session=?1 AND sequence=?2 AND substr(payload,1,1)=X'01'",
                params![event.session, *begin_sequence as i64], |row| row.get(0)
            ).optional()?;
            let id = id.ok_or(Error::Invalid("END has no matching BEGIN"))?;
            let started: i64 = transaction.query_row(
                "SELECT started_ms FROM flazsh_timing WHERE history_id=?1",
                [id],
                |row| row.get(0),
            )?;
            let changed = transaction.execute(
                "UPDATE history SET exit_status=?2,duration=?3 WHERE id=?1 AND exit_status IS NULL",
                params![
                    id,
                    exit_status,
                    finished.saturating_sub(started).max(0) / 1000
                ],
            )?;
            if changed != 1 {
                return Err(Error::Invalid("BEGIN already has an outcome"));
            }
            transaction.execute(
                "UPDATE flazsh_timing SET finished_ms=?2 WHERE history_id=?1",
                params![id, finished],
            )?;
            Ok(id)
        }
    }
}

fn payload(event: &Event) -> Vec<u8> {
    let mut bytes = Vec::new();
    match &event.kind {
        EventKind::Begin {
            command,
            host,
            directory,
            started,
        } => {
            bytes.push(1);
            for value in [command, host, directory] {
                bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
                bytes.extend_from_slice(value);
            }
            bytes.extend_from_slice(&started.to_le_bytes());
        }
        EventKind::End {
            begin_sequence,
            exit_status,
            finished,
        } => {
            bytes.push(2);
            bytes.extend_from_slice(&begin_sequence.to_le_bytes());
            bytes.extend_from_slice(&exit_status.to_le_bytes());
            bytes.extend_from_slice(&finished.to_le_bytes());
        }
    }
    bytes
}

#[cfg(test)]
mod capacity {
    use super::*;

    #[test]
    fn corpus_usage_holds_no_spare_capacity_after_a_full_load() {
        let mut history = History::open(":memory:").unwrap();
        let events: Vec<_> = (1..=37u64)
            .map(|n| Event {
                session: "capacity".into(),
                sequence: n,
                kind: EventKind::Begin {
                    command: format!("cmd {n}").into_bytes(),
                    host: b"h".to_vec(),
                    directory: b"/d".to_vec(),
                    started: n as i64 * 1000,
                },
            })
            .collect();
        history.commit(&events).unwrap();
        let corpus = history.corpus(100).unwrap();
        assert_eq!(corpus.usage.len(), 37);
        assert_eq!(corpus.usage.capacity(), corpus.usage.len());
    }
}

#[cfg(test)]
mod storage_faults {
    use super::*;

    #[test]
    fn full_database_gap_insert_never_advances_or_partially_audits_loss() {
        let mut history = History::open(":memory:").unwrap();
        history
            .connection
            .execute_batch("PRAGMA max_page_count=1")
            .unwrap();
        let mut previous = 0;
        let mut failed = false;
        for sequence in 1..=1000 {
            let gap = RecordingGap {
                session: "full-gap".into(),
                first: sequence,
                last: sequence,
                reason: GapReason::RetryBufferOverflow,
            };
            if history.record_gap(&gap).is_err() {
                failed = true;
                assert_eq!(history.watermark("full-gap").unwrap(), previous);
                let count: i64 = history
                    .connection
                    .query_row("SELECT COUNT(*) FROM flazsh_gaps", [], |row| row.get(0))
                    .unwrap();
                assert_eq!(count as u64, previous);
                assert!(history.commands().unwrap().is_empty());
                break;
            }
            previous = sequence;
        }
        assert!(failed, "fixture must exhaust its SQLite page budget");
    }

    #[test]
    fn full_disk_never_advances_durable_watermark() {
        let mut history = History::open(":memory:").unwrap();
        history
            .connection
            .execute_batch("PRAGMA max_page_count=1")
            .unwrap();
        let event = Event {
            session: "full-disk".into(),
            sequence: 1,
            kind: EventKind::Begin {
                command: vec![b'x'; 60000],
                host: b"test".to_vec(),
                directory: b"/project".to_vec(),
                started: 1,
            },
        };
        assert!(history.commit(&[event]).is_err());
        assert_eq!(history.watermark("full-disk").unwrap(), 0);
        assert!(history.commands().unwrap().is_empty());
    }
}
