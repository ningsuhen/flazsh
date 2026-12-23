//! Background-prepared scoped dictionaries; interactive queries remain I/O-free.
use crate::Error;
use flazsh_history::{search::Index, Command};
use rusqlite::{types::Value, Connection};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
/// A cached scope is patched with new history rows instead of rebuilt (a cold
/// build of a busy directory is ~150 ms), but is rebuilt from scratch this often
/// so deleted rows cannot linger.
const FULL_REBUILD: Duration = Duration::from_secs(3600);
const MAX_SCOPES: usize = 8;
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchScope {
    Global,
    Directory(Vec<u8>),
    Session(String),
}
impl SearchScope {
    pub(crate) fn validate(&self) -> Result<usize, Error> {
        match self {
            Self::Global => Ok(0),
            Self::Directory(directory) => {
                if directory.len() <= 4096 {
                    Ok(directory.len())
                } else {
                    Err(Error::Invalid("scope directory size"))
                }
            }
            Self::Session(session) => {
                if !session.is_empty() && session.len() <= 128 {
                    Ok(session.len())
                } else {
                    Err(Error::Invalid("scope session identity"))
                }
            }
        }
    }
}
pub(crate) struct ScopeEntry {
    pub scope: SearchScope,
    pub version: i64,
    /// None for the global scope: a scoped open resolves the current global
    /// index, so a picker that has closed never pins an old generation.
    pub index: Option<Arc<Index>>,
    pub covered: Coverage,
    pub built: Instant,
}
/// History rows already folded into an index: the highest `history.id` and how
/// many rows had ids up to it. Ids only grow, so fewer such rows now means rows
/// vanished (forget/vacuum) and the index can no longer be patched.
#[derive(Clone, Copy, Default)]
pub(crate) struct Coverage {
    pub last_id: i64,
    pub rows: i64,
}
pub(crate) struct ScopeCache {
    pub entries: HashMap<u64, ScopeEntry>,
    order: VecDeque<u64>,
}
impl ScopeCache {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }
    pub fn insert(&mut self, token: u64, entry: ScopeEntry) {
        if !self.entries.contains_key(&token) && self.entries.len() >= MAX_SCOPES {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            }
        }
        self.order.retain(|old| *old != token);
        self.order.push_back(token);
        self.entries.insert(token, entry);
    }
    /// The index a scoped open searches; the global scope resolves `global`.
    pub fn index(&self, token: u64, global: &Arc<Index>) -> Option<Arc<Index>> {
        let entry = self.entries.get(&token)?;
        Some(entry.index.clone().unwrap_or_else(|| Arc::clone(global)))
    }
    /// Newest entry for the same scope, from any connection.
    fn latest(&self, scope: &SearchScope) -> Option<&ScopeEntry> {
        self.entries
            .values()
            .filter(|entry| entry.scope == *scope)
            .max_by_key(|entry| (entry.covered.last_id, entry.built))
    }
}
pub(crate) struct ScopeJob {
    pub token: u64,
    pub scope: SearchScope,
    pub reply: crate::Sender,
}
/// Scope preparation runs on its own thread and read connection so a corpus
/// refresh (full re-read after every external write) never delays Ctrl+R open.
pub(crate) fn spawn_worker(
    path: PathBuf,
    cache: Arc<Mutex<ScopeCache>>,
    global: impl Fn() -> Arc<Index> + Send + 'static,
    pending: Arc<AtomicUsize>,
) -> Result<SyncSender<ScopeJob>, Error> {
    let (sender, receiver) = mpsc::sync_channel::<ScopeJob>(33);
    std::thread::Builder::new()
        .name("flazsh-history-scopes".into())
        .spawn(move || {
            let mut read: Option<flazsh_history::Lean> = None;
            let mut generation = 1u64;
            for job in receiver {
                let result = (|| {
                    if read.is_none() {
                        read = Some(flazsh_history::Lean::open_readonly(&path)?);
                    }
                    let read = read.as_ref().unwrap();
                    let version =
                        read.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))?;
                    generation = generation.saturating_add(1);
                    let previous = {
                        let cache = cache.lock().unwrap();
                        cache.latest(&job.scope).and_then(|entry| {
                            let index = entry.index.as_ref()?;
                            Some((entry.version, Arc::clone(index), entry.covered, entry.built))
                        })
                    };
                    let (index, covered, built) = match previous {
                        _ if job.scope == SearchScope::Global => {
                            (global(), Coverage::default(), Instant::now())
                        }
                        Some((cached, index, covered, built)) if cached == version => {
                            (index, covered, built)
                        }
                        Some((_, index, covered, built)) if built.elapsed() < FULL_REBUILD => {
                            let (index, covered) =
                                patch(read, &job.scope, generation, &index, covered)?;
                            (index, covered, built)
                        }
                        _ => {
                            let (index, covered) = prepare(read, &job.scope, generation)?;
                            (index, covered, Instant::now())
                        }
                    };
                    let generation = index.generation();
                    let index = (job.scope != SearchScope::Global).then_some(index);
                    cache.lock().unwrap().insert(
                        job.token,
                        ScopeEntry {
                            scope: job.scope,
                            version,
                            index,
                            covered,
                            built,
                        },
                    );
                    Ok::<_, Error>(crate::Response::ScopeReady {
                        token: job.token,
                        generation,
                    })
                })();
                pending.fetch_sub(1, Ordering::AcqRel);
                let _ = job.reply.send(result);
            }
        })
        .map_err(|error| Error::Storage(error.to_string()))?;
    Ok(sender)
}
fn coverage(read: &Connection) -> Result<Coverage, Error> {
    Ok(read.query_row(
        "SELECT COALESCE(MAX(id),0),COUNT(*) FROM history",
        [],
        |row| {
            Ok(Coverage {
                last_id: row.get(0)?,
                rows: row.get(1)?,
            })
        },
    )?)
}
/// Rows of `scope`, optionally limited to `history.id` in `(after, upto]`.
fn scoped_commands(
    read: &Connection,
    scope: &SearchScope,
    range: Option<(i64, i64)>,
) -> Result<Vec<Command>, Error> {
    let base="SELECT c.id,c.argv,MAX(h.start_time) FROM history h JOIN commands c ON c.id=h.command_id JOIN places p ON p.id=h.place_id ";
    let ending = " GROUP BY c.id ORDER BY c.argv COLLATE BINARY";
    let (filter, mut values) = match scope {
        SearchScope::Directory(directory) => (
            "WHERE p.dir=CAST(?1 AS TEXT)".to_string(),
            vec![Value::Blob(directory.clone())],
        ),
        SearchScope::Session(session) => {
            let exists: bool = read.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='flazsh_sessions')",
                [],
                |row| row.get(0),
            )?;
            if !exists {
                return Err(Error::Invalid(
                    "native session scope unavailable for legacy corpus",
                ));
            }
            (
                "JOIN flazsh_sessions s ON s.legacy_session=h.session WHERE s.token=?1".to_string(),
                vec![Value::Text(session.clone())],
            )
        }
        SearchScope::Global => unreachable!(),
    };
    let mut filter = filter;
    if let Some((after, upto)) = range {
        let n = values.len();
        filter.push_str(&format!(" AND h.id>?{} AND h.id<=?{}", n + 1, n + 2));
        values.extend([Value::Integer(after), Value::Integer(upto)]);
    }
    let map = |row: &rusqlite::Row<'_>| {
        Ok(Command {
            id: row.get(0)?,
            text: row.get_ref(1)?.as_bytes()?.to_vec(),
            last_seen: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
        })
    };
    Ok(read
        .prepare(&format!("{base} {filter}{ending}"))?
        .query_map(rusqlite::params_from_iter(values), map)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}
/// Full build; returns the index and the history rows it covers.
pub(crate) fn prepare(
    read: &Connection,
    scope: &SearchScope,
    generation: u64,
) -> Result<(Arc<Index>, Coverage), Error> {
    let covered = coverage(read)?;
    let commands = scoped_commands(read, scope, None)?;
    Ok((Arc::new(Index::new(generation, commands)), covered))
}
/// Fold history rows added since `covered` into a previously built index.
/// An unchanged scope reuses the old index untouched.
pub(crate) fn patch(
    read: &Connection,
    scope: &SearchScope,
    generation: u64,
    index: &Arc<Index>,
    covered: Coverage,
) -> Result<(Arc<Index>, Coverage), Error> {
    // One statement, one snapshot: an append between two reads would look like a delete.
    let (now, appended): (Coverage, i64) = read.query_row(
        "SELECT COALESCE(MAX(id),0),COUNT(*),(SELECT COUNT(*) FROM history WHERE id>?1) FROM history",
        [covered.last_id],
        |row| {
            Ok((
                Coverage {
                    last_id: row.get(0)?,
                    rows: row.get(1)?,
                },
                row.get(2)?,
            ))
        },
    )?;
    if now.rows - appended != covered.rows {
        // Rows vanished (forget/vacuum): the cached index can no longer be trusted.
        return prepare(read, scope, generation);
    }
    let added = scoped_commands(read, scope, Some((covered.last_id, now.last_id)))?;
    if added.is_empty() {
        return Ok((Arc::clone(index), now));
    }
    Ok((Arc::new(index.updated(generation, &added)), now))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_rebuilds_when_an_older_row_is_forgotten() {
        let read = Connection::open_in_memory().unwrap();
        read.execute_batch(
            "CREATE TABLE commands(id INTEGER PRIMARY KEY,argv TEXT);
             CREATE TABLE places(id INTEGER PRIMARY KEY,host TEXT,dir TEXT);
             CREATE TABLE history(id INTEGER PRIMARY KEY,session INT,command_id INT,place_id INT,exit_status INT,start_time INT);
             INSERT INTO commands VALUES(1,'exitr'),(2,'exit');
             INSERT INTO places VALUES(1,'host','/p');
             INSERT INTO history VALUES(1,1,1,1,127,10),(2,1,2,1,0,20);",
        )
        .unwrap();
        let scope = SearchScope::Directory(b"/p".to_vec());
        let (index, covered) = prepare(&read, &scope, 1).unwrap();
        assert_eq!(index.suggest(b"exitr").as_deref(), Some(&b"exitr"[..]));
        // The newest id survives, so only the row count reveals the delete.
        read.execute_batch(
            "DELETE FROM history WHERE id=1; INSERT INTO history VALUES(3,1,2,1,0,30);",
        )
        .unwrap();
        let (index, covered) = patch(&read, &scope, 2, &index, covered).unwrap();
        assert_eq!(index.suggest(b"exitr"), None);
        assert_eq!((covered.last_id, covered.rows), (3, 2));
        let (same, _) = patch(&read, &scope, 3, &index, covered).unwrap();
        assert!(
            Arc::ptr_eq(&same, &index),
            "unchanged scope reuses its index"
        );
    }
}
