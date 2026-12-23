//! Explicit context and bounded chronological evidence; never inspect a filesystem.
use crate::Error;
use flazsh_history::suggest::{Catalog, ContextSnapshot, Evidence};
use rusqlite::{Connection, OptionalExtension};
use std::{
    collections::{HashMap, VecDeque},
    hash::{Hash, Hasher},
    sync::Arc,
    time::{Duration, Instant},
};
pub(crate) const MAX_ROWS: usize = 100_000;
const MAX_EVIDENCE: usize = 4096;
pub(crate) const MAX_CONTEXTS: usize = 1024;
pub(crate) const MAX_MODELS: usize = 512;
pub(crate) const MAX_MODEL_BYTES: usize = 16 * 1024 * 1024;
/// A model is ~108 KB and one is built at nearly every prompt's first keystroke, so
/// the count and byte caps alone left 3.7 MB held after every client had left.
pub(crate) const MODEL_IDLE: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Context {
    pub directory: Vec<u8>,
    pub project_root: Option<Vec<u8>>,
    /// Explicit label, never inferred from a directory name or command text.
    pub project_type: Option<String>,
    /// Chronological, oldest first; at most eight completed/known commands.
    pub recent: Vec<RecentCommand>,
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RecentCommand {
    pub command: Vec<u8>,
    pub exit_status: Option<i32>,
}
impl Context {
    pub fn directory(directory: Vec<u8>) -> Self {
        Self {
            directory,
            ..Self::default()
        }
    }
    pub(crate) fn allocated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.directory.capacity()
            + self.project_root.as_ref().map_or(0, Vec::capacity)
            + self.project_type.as_ref().map_or(0, String::capacity)
            + self.recent.capacity() * std::mem::size_of::<RecentCommand>()
            + self
                .recent
                .iter()
                .map(|previous| previous.command.capacity())
                .sum::<usize>()
    }
    pub(crate) fn validate(&self) -> Result<usize, Error> {
        if (self.directory.is_empty() && self.project_type.is_some() && self.project_root.is_none())
            || self.directory.len() > 4096
            || self.recent.len() > 8
            || self.project_root.as_ref().is_some_and(|root| {
                root.len() > 4096 || root.is_empty() || !within(&self.directory, root)
            })
            || self.project_type.as_ref().is_some_and(|label| {
                label.is_empty()
                    || label.len() > 64
                    || label.bytes().any(|byte| byte < 32 || byte == 127)
            })
        {
            return Err(Error::Invalid("context bounds or project root"));
        }
        self.recent
            .iter()
            .try_fold(
                self.directory.len()
                    + self.project_root.as_ref().map_or(0, Vec::len)
                    + self.project_type.as_ref().map_or(0, String::len),
                |total, previous| total.checked_add(previous.command.len() + 8),
            )
            .ok_or(Error::Invalid("context size overflow"))
    }
}
pub(crate) fn normalized_root(mut root: &[u8]) -> &[u8] {
    while root.len() > 1 && root.last() == Some(&b'/') {
        root = &root[..root.len() - 1];
    }
    root
}
pub(crate) fn within(path: &[u8], root: &[u8]) -> bool {
    let root = normalized_root(root);
    path == root
        || (root == b"/" && path.starts_with(b"/"))
        || (path.starts_with(root) && path.get(root.len()) == Some(&b'/'))
}
fn labelled_kind<'a>(labels: &'a HashMap<Vec<u8>, String>, directory: &[u8]) -> Option<&'a str> {
    let mut path = normalized_root(directory);
    loop {
        if let Some(kind) = labels.get(path) {
            return Some(kind);
        }
        let parent = path.iter().rposition(|byte| *byte == b'/')?;
        if path == b"/" {
            return None;
        }
        path = if parent == 0 { b"/" } else { &path[..parent] };
    }
}

pub(crate) fn context_hash(context: &Context) -> u64 {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    context.hash(&mut hash);
    hash.finish()
}
pub(crate) struct SharedContext {
    pub id: u64,
    pub context: Arc<Context>,
    pub snapshot: Arc<ContextSnapshot>,
    pub catalog_generation: u64,
    epoch: u64,
    hash: u64,
    bytes: usize,
}
impl SharedContext {
    pub fn bytes(context: &Context, snapshot: &ContextSnapshot) -> usize {
        context.allocated_bytes() + snapshot.prepared_bytes() + 256
    }
}
struct Model {
    value: Arc<SharedContext>,
    used: u64,
    /// Last bind, find or suggestion read; the caller's clock, never read here.
    seen: Instant,
}
struct Binding {
    model: u64,
    used: u64,
}
/// Token bindings are small IDs. Identical contexts share both context storage
/// and the prepared overlay; current catalog storage is already globally shared.
pub(crate) struct ContextCache {
    models: HashMap<u64, Model>,
    bindings: HashMap<u64, Binding>,
    next: u64,
    clock: u64,
    bytes: usize,
    max_tokens: usize,
    max_models: usize,
    pub max_bytes: usize,
    catalog_generation: u64,
    epoch: u64,
}
impl Default for ContextCache {
    fn default() -> Self {
        Self::new()
    }
}
impl ContextCache {
    pub fn new() -> Self {
        Self::with_limits(MAX_CONTEXTS, MAX_MODELS, MAX_MODEL_BYTES)
    }
    fn with_limits(max_tokens: usize, max_models: usize, max_bytes: usize) -> Self {
        Self {
            models: HashMap::new(),
            bindings: HashMap::new(),
            next: 1,
            clock: 0,
            bytes: 0,
            max_tokens,
            max_models,
            max_bytes,
            catalog_generation: 1,
            epoch: 0,
        }
    }
    fn tick(&mut self) -> u64 {
        self.clock = self.clock.saturating_add(1);
        self.clock
    }
    pub fn len(&self) -> usize {
        self.models.len()
    }
    pub fn find(&mut self, context: &Context, now: Instant) -> Option<Arc<SharedContext>> {
        let hash = context_hash(context);
        let id = self.models.iter().find_map(|(id, model)| {
            (model.value.hash == hash
                && *model.value.context == *context
                && model.value.catalog_generation == self.catalog_generation
                && model.value.epoch == self.epoch)
                .then_some(*id)
        })?;
        let used = self.tick();
        let model = self.models.get_mut(&id)?;
        model.used = used;
        model.seen = now;
        Some(Arc::clone(&model.value))
    }
    /// Drop models idle for `MODEL_IDLE` and the bindings that point at them. Called
    /// from install, bind and the daemon's existing periodic tick, so an idle daemon
    /// is never woken for it.
    pub fn sweep(&mut self, now: Instant) {
        let expired: Vec<u64> = self
            .models
            .iter()
            .filter(|(_, model)| now.saturating_duration_since(model.seen) >= MODEL_IDLE)
            .map(|(id, _)| *id)
            .collect();
        if expired.is_empty() {
            return;
        }
        for id in &expired {
            self.remove_model(*id);
        }
        self.bindings
            .retain(|_, binding| !expired.contains(&binding.model));
        self.models.shrink_to_fit();
        self.bindings.shrink_to_fit();
    }
    fn remove_model(&mut self, id: u64) {
        if let Some(model) = self.models.remove(&id) {
            self.bytes = self.bytes.saturating_sub(model.value.bytes);
        }
    }
    fn evict_model(&mut self) {
        if let Some(id) = self
            .models
            .iter()
            .min_by_key(|(id, model)| (model.used, **id))
            .map(|(id, _)| *id)
        {
            self.remove_model(id);
        }
    }
    pub fn install(
        &mut self,
        context: Arc<Context>,
        snapshot: Arc<ContextSnapshot>,
        catalog_generation: u64,
        now: Instant,
    ) -> Result<Arc<SharedContext>, Error> {
        if let Some(model) = self.find(&context, now) {
            if model.catalog_generation == catalog_generation {
                return Ok(model);
            }
        }
        let bytes = SharedContext::bytes(&context, &snapshot);
        if bytes > self.max_bytes || self.max_models == 0 {
            return Err(Error::Busy);
        }
        while self.models.len() >= self.max_models || self.bytes + bytes > self.max_bytes {
            self.evict_model();
        }
        let id = self.next;
        self.next = self
            .next
            .checked_add(1)
            .ok_or(Error::Invalid("context model IDs exhausted"))?;
        let hash = context_hash(&context);
        let value = Arc::new(SharedContext {
            id,
            context,
            snapshot,
            catalog_generation,
            epoch: self.epoch,
            hash,
            bytes,
        });
        let used = self.tick();
        self.models.insert(
            id,
            Model {
                value: Arc::clone(&value),
                used,
                seen: now,
            },
        );
        self.bytes += bytes;
        self.sweep(now);
        Ok(value)
    }
    pub fn bind(&mut self, token: u64, model: &SharedContext, now: Instant) -> Result<(), Error> {
        if !self.models.contains_key(&model.id) || self.max_tokens == 0 {
            return Err(Error::Busy);
        }
        if !self.bindings.contains_key(&token) && self.bindings.len() >= self.max_tokens {
            if let Some(old) = self
                .bindings
                .iter()
                .min_by_key(|(token, binding)| (binding.used, **token))
                .map(|(token, _)| *token)
            {
                self.bindings.remove(&old);
            }
        }
        let used = self.tick();
        self.bindings.insert(
            token,
            Binding {
                model: model.id,
                used,
            },
        );
        if let Some(model) = self.models.get_mut(&model.id) {
            model.used = used;
            model.seen = now;
        }
        self.sweep(now);
        Ok(())
    }
    pub fn snapshot(&mut self, token: u64, now: Instant) -> Option<Arc<ContextSnapshot>> {
        let used = self.tick();
        let binding = self.bindings.get_mut(&token)?;
        binding.used = used;
        let model = self.models.get_mut(&binding.model)?;
        model.used = used;
        model.seen = now;
        Some(Arc::clone(&model.value.snapshot))
    }
    /// Publish a new catalog generation. Each overlay owns an `Arc<Catalog>`, a
    /// full copy of command history, so overlays left on old generations kept
    /// one catalog alive per refresh: a daemon reached 1.4 GB holding ~170.
    /// Overlays move onto `catalog` instead (by command id, no evidence SQL),
    /// so at most the current catalog stays resident. Evidence keeps its own
    /// generation: `find` still misses and the next CONTEXT re-prepares lazily,
    /// while bound shells keep contextual suggestions in the meantime.
    pub fn advance_generation(&mut self, catalog_generation: u64, catalog: &Arc<Catalog>) {
        self.catalog_generation = catalog_generation;
        let mut bytes = 0;
        for model in self.models.values_mut() {
            if !model.value.snapshot.reads(catalog) {
                let snapshot = Arc::new(model.value.snapshot.rebase(catalog));
                let old = &model.value;
                let value = SharedContext {
                    id: old.id,
                    bytes: SharedContext::bytes(&old.context, &snapshot),
                    context: Arc::clone(&old.context),
                    snapshot,
                    catalog_generation: old.catalog_generation,
                    epoch: old.epoch,
                    hash: old.hash,
                };
                model.value = Arc::new(value);
            }
            bytes += model.value.bytes;
        }
        self.bytes = bytes;
    }
    /// Labels changed (a project root got its type): cached overlays may miss project-type
    /// evidence. Never re-prepare them eagerly; that cost scales with open shells and starves
    /// CONTEXT. Bound shells keep their overlay; `find` misses, so the next CONTEXT re-prepares.
    pub fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }
}
#[derive(Default)]
struct Counts {
    global: u32,
    directory: u32,
    project: u32,
    kind: u32,
    transitions: [u32; 8],
}

/// A fixed historical sample bounds SQL, allocations and context compute. Smoothed
/// affinity shrinks local/project/type/transition frequencies toward the global
/// command prior. Insufficient long transition sequences back off to shorter ones.
pub(crate) fn evidence_cancellable(
    read: &Connection,
    context: &Context,
    cancelled: impl Fn() -> bool,
) -> Result<Vec<Evidence>, Error> {
    evidence_bounded(
        read,
        context,
        cancelled,
        i64::MAX,
        crate::now(),
        None,
        MAX_ROWS,
    )
}

/// The evidence the daemon would have computed for `context` just before history
/// row `before`, at `now`. For offline replay only.
pub(crate) fn evidence_before(
    read: &Connection,
    context: &Context,
    before: i64,
    now: i64,
) -> Result<Vec<Evidence>, Error> {
    evidence_bounded(read, context, || false, before, now, None, MAX_ROWS)
}

/// [`evidence_before`] taking its sample from a window loaded once for many runs. The same
/// evidence, byte for byte; a run the window cannot answer falls back to the query.
pub(crate) fn evidence_before_in(
    read: &Connection,
    window: &Window,
    context: &Context,
    before: i64,
    now: i64,
) -> Result<Vec<Evidence>, Error> {
    evidence_bounded(read, context, || false, before, now, Some(window), MAX_ROWS)
}

fn evidence_bounded(
    read: &Connection,
    context: &Context,
    cancelled: impl Fn() -> bool,
    before: i64,
    now: i64,
    window: Option<&Window>,
    limit: usize,
) -> Result<Vec<Evidence>, Error> {
    let check = || {
        if cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    };
    check()?;
    let mut recent = Vec::new();
    for command in &context.recent {
        check()?;
        let id = read
            .query_row(
                "SELECT id FROM commands WHERE argv=CAST(?1 AS TEXT)",
                [&command.command],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        recent.push((id, command.exit_status));
    }
    check()?;
    let has_labels: bool = read.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='flazsh_context_labels')",
        [],
        |row| row.get(0),
    )?;
    let mut labels: HashMap<Vec<u8>, String> = HashMap::new();
    if context.project_type.is_some() && has_labels {
        let mut statement=read.prepare("SELECT project_root,project_type FROM flazsh_context_labels ORDER BY length(project_root) DESC,project_root LIMIT 1024")?;
        labels = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
    }
    // The supplied label is explicit evidence even in read-only shadow mode.
    if let Some(kind) = &context.project_type {
        let root = context.project_root.as_ref().unwrap_or(&context.directory);
        labels.insert(normalized_root(root).to_vec(), kind.clone());
    }
    check()?;
    let (places, index) = load_places(read, context, &labels)?;
    if let Some(sample) = window.and_then(|window| window.slice(before, now, limit)) {
        return evidence_from_sample(&recent, &places, &sample, cancelled);
    }
    let mut sample = load_sample(read, &index, &check, before, now, limit)?;
    sample.sort_unstable_by_key(|row| sort_key(&places, row));
    evidence_from_sample(&recent, &places, &sample, cancelled)
}

/// The order the transition pass needs: by host, session, time, then id.
fn sort_key(places: &[PlaceFacts], row: &SampleRow) -> (u32, Option<i64>, Option<i64>, i64) {
    (
        places[row.place as usize].host,
        row.session,
        row.started,
        row.id,
    )
}

/// History rows loaded once, already in transition order, for many replayed runs. A run's
/// sample is the newest `limit` rows before it; here it is a filter over the window, with no
/// query and no sort. Nothing in the window depends on a run's context: host ranks and place
/// positions come from the places table alone.
pub(crate) struct Window {
    /// In `sort_key` order.
    sorted: Vec<SampleRow>,
    /// (id, start) of the same rows, by id ascending.
    by_id: Vec<(i64, Option<i64>)>,
    /// True when no history row older than the window exists.
    complete: bool,
}

impl Window {
    /// Rows for runs whose `before` lies in `lowest..=highest`: from `limit` rows older than
    /// `lowest` (and a margin for rows dropped by a run's time filter) up to `highest`.
    pub(crate) fn load(
        read: &Connection,
        lowest: i64,
        highest: i64,
        limit: usize,
    ) -> Result<Self, Error> {
        let (places, index) = load_places(read, &Context::default(), &HashMap::new())?;
        let floor: Option<i64> = read
            .query_row(
                "SELECT id FROM history WHERE place_id IS NOT NULL AND id<?1 \
                 ORDER BY id DESC LIMIT 1 OFFSET ?2",
                [lowest, (limit + limit / 8) as i64],
                |row| row.get(0),
            )
            .optional()?;
        let mut statement = read.prepare(
            "SELECT id,session,command_id,exit_status,start_time,place_id FROM history \
             WHERE place_id IS NOT NULL AND id>=?1 AND id<?2 ORDER BY id",
        )?;
        let mut rows = statement.query([floor.unwrap_or(0), highest])?;
        let mut sorted = Vec::new();
        while let Some(row) = rows.next()? {
            if let Some(&place) = index.get(&row.get::<_, i64>(5)?) {
                sorted.push(SampleRow {
                    id: row.get(0)?,
                    session: row.get(1)?,
                    command: row.get(2)?,
                    status: row.get(3)?,
                    started: row.get(4)?,
                    place,
                });
            }
        }
        let by_id = sorted.iter().map(|row| (row.id, row.started)).collect();
        sorted.sort_unstable_by_key(|row| sort_key(&places, row));
        Ok(Self {
            sorted,
            by_id,
            complete: floor.is_none(),
        })
    }

    /// The sample the query would load for a run just before row `before`, at `now`, in order.
    /// None when the window holds fewer than `limit` such rows and older ones exist.
    fn slice(&self, before: i64, now: i64, limit: usize) -> Option<Vec<SampleRow>> {
        let end = self.by_id.partition_point(|(id, _)| *id < before);
        let mut taken = 0;
        let mut cutoff = None;
        for (id, started) in self.by_id[..end].iter().rev() {
            if started.is_none_or(|started| started <= now) {
                taken += 1;
                cutoff = Some(*id);
                if taken == limit {
                    break;
                }
            }
        }
        if taken < limit && !self.complete {
            return None;
        }
        let cutoff = cutoff?;
        Some(
            self.sorted
                .iter()
                .filter(|row| {
                    row.id >= cutoff
                        && row.id < before
                        && row.started.is_none_or(|started| started <= now)
                })
                .copied()
                .collect(),
        )
    }
}

/// One history row of the sample, reduced to integers; strings live in `PlaceFacts`.
#[derive(Clone, Copy)]
struct SampleRow {
    id: i64,
    session: Option<i64>,
    command: i64,
    status: Option<i32>,
    started: Option<i64>,
    place: u32,
}
const IN_DIRECTORY: u8 = 1;
const IN_PROJECT: u8 = 2;
const IN_KIND: u8 = 4;
/// Everything the row loop needs to know about a place, decided once per place.
struct PlaceFacts {
    /// Rank of the host in SQLite BINARY order (NULL first), so comparing ranks
    /// equals comparing host text; `host_known` is false for NULL/empty hosts.
    host: u32,
    host_known: bool,
    flags: u8,
}

/// `places` is a few thousand rows: loading it once replaces a per-row join, and
/// the per-place facts replace per-row string comparisons.
fn load_places(
    read: &Connection,
    context: &Context,
    labels: &HashMap<Vec<u8>, String>,
) -> Result<(Vec<PlaceFacts>, HashMap<i64, u32>), Error> {
    let mut statement = read.prepare("SELECT id,host,dir FROM places")?;
    let rows: Vec<(i64, Option<Vec<u8>>, Vec<u8>)> = statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get_ref(1)?.as_bytes_or_null()?.map(<[u8]>::to_vec),
                row.get_ref(2)?
                    .as_bytes_or_null()?
                    .unwrap_or_default()
                    .to_vec(),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut hosts: Vec<&Option<Vec<u8>>> = rows.iter().map(|(_, host, _)| host).collect();
    hosts.sort_unstable();
    hosts.dedup();
    let mut facts = Vec::with_capacity(rows.len());
    let mut index = HashMap::with_capacity(rows.len());
    for (id, host, directory) in &rows {
        let mut flags = 0;
        if directory == &context.directory {
            flags |= IN_DIRECTORY;
        }
        if context
            .project_root
            .as_ref()
            .is_some_and(|root| within(directory, root))
        {
            flags |= IN_PROJECT;
        }
        if let Some(wanted) = &context.project_type {
            if labelled_kind(labels, directory) == Some(wanted.as_str()) {
                flags |= IN_KIND;
            }
        }
        index.insert(*id, facts.len() as u32);
        facts.push(PlaceFacts {
            host: hosts.binary_search(&host).unwrap_or_default() as u32,
            host_known: host.as_ref().is_some_and(|host| !host.is_empty()),
            flags,
        });
    }
    Ok((facts, index))
}

/// Newest `MAX_ROWS` rows by a join-free primary-key scan; the ordering the
/// transition pass needs is applied in Rust (a SQL sort of 100k joined rows
/// spilled strings into a temp B-tree). Rows with no place are skipped, as the
/// former inner join did; a dangling place_id cannot occur because places are
/// never deleted.
fn load_sample(
    read: &Connection,
    index: &HashMap<i64, u32>,
    check: &impl Fn() -> Result<(), Error>,
    before: i64,
    now: i64,
    limit: usize,
) -> Result<Vec<SampleRow>, Error> {
    let mut statement = read.prepare_cached(
        "SELECT id,session,command_id,exit_status,start_time,place_id FROM history \
         WHERE (start_time IS NULL OR start_time<=?2) AND place_id IS NOT NULL AND id<?3 \
         ORDER BY id DESC LIMIT ?1",
    )?;
    let mut rows = statement.query([limit as i64, now, before])?;
    let mut sample = Vec::with_capacity(limit);
    while let Some(row) = rows.next()? {
        if sample.len() % 4096 == 0 {
            check()?;
        }
        if let Some(&place) = index.get(&row.get::<_, i64>(5)?) {
            sample.push(SampleRow {
                id: row.get(0)?,
                session: row.get(1)?,
                command: row.get(2)?,
                status: row.get(3)?,
                started: row.get(4)?,
                place,
            });
        }
    }
    Ok(sample)
}

/// `sample` must be ordered by (host, session, start_time, id), NULLs first.
fn evidence_from_sample(
    recent: &[(Option<i64>, Option<i32>)],
    places: &[PlaceFacts],
    sample: &[SampleRow],
    cancelled: impl Fn() -> bool,
) -> Result<Vec<Evidence>, Error> {
    let check = || {
        if cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    };
    let mut counts: HashMap<i64, Counts> = HashMap::new();
    let mut totals = [0u32; 4];
    let mut transition_totals = [0u32; 8];
    let mut partition: Option<(u32, i64)> = None;
    let mut previous: VecDeque<(i64, Option<i32>)> = VecDeque::new();
    for row in sample {
        check()?;
        let (session, id, status, started) = (row.session, row.command, row.status, row.started);
        let place = &places[row.place as usize];
        let entry = counts.entry(id).or_default();
        entry.global += 1;
        totals[0] += 1;
        if place.flags & IN_DIRECTORY != 0 {
            entry.directory += 1;
            totals[1] += 1;
        }
        if place.flags & IN_PROJECT != 0 {
            entry.project += 1;
            totals[2] += 1;
        }
        if place.flags & IN_KIND != 0 {
            entry.kind += 1;
            totals[3] += 1;
        }
        // Unknown host/session/time must never fabricate adjacency. Commands in
        // different sessions or hosts cannot become transition training pairs.
        if let (Some(session), Some(_)) = (session, started) {
            if !place.host_known {
                previous.clear();
                partition = None;
                continue;
            }
            if partition.as_ref().is_none_or(|(old_host, old_session)| {
                *old_host != place.host || *old_session != session
            }) {
                previous.clear();
                partition = Some((place.host, session));
            }
            for order in 1..=recent.len().min(previous.len()) {
                let matches = recent[recent.len() - order..]
                    .iter()
                    .zip(previous.iter().skip(previous.len() - order))
                    .all(|((wanted, status), (seen, seen_status))| {
                        *wanted == Some(*seen) && status == seen_status
                    });
                if matches {
                    entry.transitions[order - 1] += 1;
                    transition_totals[order - 1] += 1;
                }
            }
            previous.push_back((id, status));
            if previous.len() > 8 {
                previous.pop_front();
            }
        } else {
            previous.clear();
            partition = None;
        }
    }
    check()?;
    let order = transition_totals
        .iter()
        .rposition(|count| *count >= 4)
        .or_else(|| transition_totals.iter().position(|count| *count > 0));
    let mut result: Vec<Evidence> = counts
        .into_iter()
        .filter_map(|(command_id, count)| {
            if cancelled() {
                return None;
            }
            let transition = order.map_or(0, |order| count.transitions[order]);
            let samples = count
                .directory
                .max(count.project)
                .max(count.kind)
                .max(transition);
            if samples == 0 {
                return None;
            }
            let prior = count.global as f64 / totals[0].max(1) as f64;
            Some(Evidence {
                command_id,
                directory: count.directory,
                project: affinity(count.project, totals[2], prior),
                project_type: affinity(count.kind, totals[3], prior),
                transition: order.map_or(0, |order| {
                    affinity(count.transitions[order], transition_totals[order], prior)
                }),
                samples,
            })
        })
        .collect();
    check()?;
    result.sort_unstable_by_key(|value| (std::cmp::Reverse(value.samples), value.command_id));
    result.truncate(MAX_EVIDENCE);
    Ok(result)
}
fn affinity(count: u32, total: u32, prior: f64) -> u32 {
    if total == 0 || prior <= 0.0 {
        return 0;
    }
    let posterior = (count as f64 + 32.0 * prior) / (total as f64 + 32.0);
    ((posterior / prior - 1.0).max(0.0) * 32.0).min(4096.0) as u32
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use flazsh_history::suggest::Catalog;
    fn now() -> Instant {
        static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        *BASE.get_or_init(Instant::now)
    }
    fn snapshot(version: u64) -> Arc<ContextSnapshot> {
        Arc::new(Catalog::new(1, 0, vec![]).prepare(version, &[]))
    }
    #[test]
    fn three_hundred_tokens_share_context_and_snapshot_allocations() {
        let context = Arc::new(Context::directory(b"/shared".to_vec()));
        let snapshot = snapshot(17);
        let mut cache = ContextCache::new();
        let model = cache
            .install(Arc::clone(&context), Arc::clone(&snapshot), 1, now())
            .unwrap();
        for token in 0..300 {
            cache.bind(token, &model, now()).unwrap();
        }
        for token in 0..300 {
            let shared = cache.snapshot(token, now()).unwrap();
            assert!(Arc::ptr_eq(&shared, &snapshot));
            assert_eq!(shared.generation(), 17);
        }
        assert_eq!(cache.models.len(), 1);
        assert_eq!(cache.bindings.len(), 300);
        assert_eq!(cache.bytes, SharedContext::bytes(&context, &snapshot));
        assert!(Arc::ptr_eq(
            &cache.find(&context, now()).unwrap().context,
            &context
        ));
    }
    #[test]
    fn model_bytes_bound_eviction_and_reject_oversized_allocations_without_losing_good_state() {
        let a = Arc::new(Context::directory(b"/aaa".to_vec()));
        let b = Arc::new(Context::directory(b"/bbb".to_vec()));
        let snapshot = snapshot(1);
        let bytes = SharedContext::bytes(&a, &snapshot);
        let mut cache = ContextCache::with_limits(1024, 128, bytes * 2 - 1);
        let first = cache.install(a, Arc::clone(&snapshot), 1, now()).unwrap();
        cache.bind(1, &first, now()).unwrap();
        let second = cache.install(b, Arc::clone(&snapshot), 1, now()).unwrap();
        cache.bind(2, &second, now()).unwrap();
        assert!(cache.snapshot(1, now()).is_none());
        assert!(cache.snapshot(2, now()).is_some());
        assert!(cache.bytes <= cache.max_bytes);
        assert_eq!(cache.models.len(), 1);
        let mut huge = Context::directory(b"/huge".to_vec());
        huge.directory.reserve(cache.max_bytes + 1);
        assert!(matches!(
            cache.install(Arc::new(huge), snapshot, 1, now()),
            Err(Error::Busy)
        ));
        assert!(cache.snapshot(2, now()).is_some());
    }
    #[test]
    fn token_and_model_limits_use_lru_instead_of_token_number_or_creation_order() {
        let mut cache = ContextCache::with_limits(2, 2, usize::MAX);
        let a = cache
            .install(
                Arc::new(Context::directory(b"/a".to_vec())),
                snapshot(1),
                1,
                now(),
            )
            .unwrap();
        cache.bind(1, &a, now()).unwrap();
        cache.bind(2, &a, now()).unwrap();
        cache.snapshot(1, now()).unwrap();
        cache.bind(3, &a, now()).unwrap();
        assert!(cache.snapshot(2, now()).is_none());
        assert!(cache.snapshot(1, now()).is_some());
        assert!(cache.snapshot(3, now()).is_some());
        assert_eq!(cache.models.len(), 1);
        let mut cache = ContextCache::with_limits(1024, 2, usize::MAX);
        let a = cache
            .install(
                Arc::new(Context::directory(b"/a".to_vec())),
                snapshot(1),
                1,
                now(),
            )
            .unwrap();
        cache.bind(1, &a, now()).unwrap();
        let b = cache
            .install(
                Arc::new(Context::directory(b"/b".to_vec())),
                snapshot(2),
                1,
                now(),
            )
            .unwrap();
        cache.bind(2, &b, now()).unwrap();
        cache.snapshot(1, now()).unwrap();
        let c = cache
            .install(
                Arc::new(Context::directory(b"/c".to_vec())),
                snapshot(3),
                1,
                now(),
            )
            .unwrap();
        cache.bind(3, &c, now()).unwrap();
        assert!(cache.snapshot(2, now()).is_none());
        assert!(cache.snapshot(1, now()).is_some());
        assert!(cache.snapshot(3, now()).is_some());
    }
    #[test]
    fn binding_survives_model_eviction() {
        let mut cache = ContextCache::with_limits(8, 1, usize::MAX);
        let a = cache
            .install(
                Arc::new(Context::directory(b"/a".to_vec())),
                snapshot(1),
                1,
                now(),
            )
            .unwrap();
        cache.bind(1, &a, now()).unwrap();
        let b = cache
            .install(
                Arc::new(Context::directory(b"/b".to_vec())),
                snapshot(2),
                1,
                now(),
            )
            .unwrap();
        // Model evicted, binding retained: lookup misses without dropping the token.
        assert!(cache.snapshot(1, now()).is_none());
        assert_eq!(cache.bindings.len(), 1);
        cache.bind(2, &b, now()).unwrap();
        assert!(cache.snapshot(2, now()).is_some());
    }
    #[test]
    fn a_label_change_invalidates_lazily_and_keeps_bound_overlays() {
        let mut cache = ContextCache::new();
        let context = Context::directory(b"/project".to_vec());
        let model = cache
            .install(Arc::new(context.clone()), snapshot(1), 1, now())
            .unwrap();
        cache.bind(7, &model, now()).unwrap();
        cache.invalidate();
        // No eager work: the bound shell keeps its overlay; the next CONTEXT misses and re-prepares.
        assert!(cache.snapshot(7, now()).is_some());
        assert!(cache.find(&context, now()).is_none());
        let fresh = cache
            .install(Arc::new(context.clone()), snapshot(2), 1, now())
            .unwrap();
        assert_ne!(fresh.id, model.id);
        assert!(cache.find(&context, now()).is_some());
    }
    #[test]
    fn new_catalog_generations_free_old_catalogs_but_keep_bound_contexts() {
        // Regression: overlays kept their own Arc<Catalog>, so a long-lived
        // daemon held one full catalog per refresh (1.4 GB, ~170 catalogs).
        let mut cache = ContextCache::new();
        let mut catalogs = Vec::new();
        for generation in 1..=50u64 {
            let catalog = Catalog::new(generation, 0, vec![]);
            cache.advance_generation(generation, &catalog);
            let directory = format!("/shell/{generation}").into_bytes();
            let model = cache
                .install(
                    Arc::new(Context::directory(directory)),
                    Arc::new(catalog.prepare(generation, &[])),
                    generation,
                    now(),
                )
                .unwrap();
            cache.bind(generation, &model, now()).unwrap();
            catalogs.push(Arc::downgrade(&catalog));
        }
        let alive = catalogs.iter().filter(|catalog| catalog.strong_count() > 0);
        assert_eq!(alive.count(), 1, "only the current catalog stays resident");
        assert!((1..=50).all(|token| cache.snapshot(token, now()).is_some()));
        let expected: usize = cache.models.values().map(|model| model.value.bytes).sum();
        assert_eq!(cache.bytes, expected);
        // Evidence stays on its generation: old contexts still re-prepare lazily.
        assert!(cache
            .find(&Context::directory(b"/shell/1".to_vec()), now())
            .is_none());
        assert!(cache
            .find(&Context::directory(b"/shell/50".to_vec()), now())
            .is_some());
    }
    #[test]
    fn idle_models_expire_with_their_bindings_and_bytes_but_used_ones_survive() {
        let mut cache = ContextCache::new();
        let t0 = now();
        let idle_context = Arc::new(Context::directory(b"/idle".to_vec()));
        let idle = cache
            .install(Arc::clone(&idle_context), snapshot(1), 1, t0)
            .unwrap();
        cache.bind(1, &idle, t0).unwrap();
        let busy = cache
            .install(
                Arc::new(Context::directory(b"/busy".to_vec())),
                snapshot(2),
                1,
                t0,
            )
            .unwrap();
        cache.bind(2, &busy, t0).unwrap();
        let busy_bytes = busy.bytes;
        // A lookup read inside the window keeps `busy` alive past the idle one's expiry.
        let almost = t0 + MODEL_IDLE - Duration::from_secs(1);
        assert!(cache.snapshot(2, almost).is_some());
        cache.sweep(almost);
        assert_eq!(cache.len(), 2);
        let expired = t0 + MODEL_IDLE;
        // Reading the gauge (what STATS does) never sweeps.
        assert_eq!(cache.len(), 2);
        cache.sweep(expired);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.bytes, busy_bytes);
        assert_eq!(cache.bindings.len(), 1);
        // Same answer as an LRU eviction: no snapshot, so EDIT uses the global
        // catalog with context generation 0 and the client re-requests CONTEXT.
        assert!(cache.snapshot(1, expired).is_none());
        assert!(cache.find(&idle_context, expired).is_none());
        assert!(cache.snapshot(2, expired).is_some());
        // Later the survivor idles out too, and the cache is empty.
        cache.sweep(expired + MODEL_IDLE);
        assert_eq!((cache.len(), cache.bytes, cache.bindings.len()), (0, 0, 0));
    }
    #[test]
    fn install_and_bind_sweep_idle_models() {
        let mut cache = ContextCache::new();
        let t0 = now();
        let old = cache
            .install(
                Arc::new(Context::directory(b"/old".to_vec())),
                snapshot(1),
                1,
                t0,
            )
            .unwrap();
        cache.bind(1, &old, t0).unwrap();
        let later = t0 + MODEL_IDLE + Duration::from_secs(1);
        let fresh = cache
            .install(
                Arc::new(Context::directory(b"/new".to_vec())),
                snapshot(2),
                1,
                later,
            )
            .unwrap();
        assert_eq!(cache.len(), 1);
        cache.bind(2, &fresh, later).unwrap();
        assert!(cache.snapshot(1, later).is_none());
        assert!(cache.snapshot(2, later).is_some());
    }
    #[test]
    fn different_statuses_do_not_share_a_model() {
        let mut a = Context::directory(b"/same".to_vec());
        a.recent.push(RecentCommand {
            command: b"probe".to_vec(),
            exit_status: Some(0),
        });
        let mut b = a.clone();
        b.recent[0].exit_status = Some(1);
        let mut cache = ContextCache::new();
        cache
            .install(Arc::new(a.clone()), snapshot(1), 1, now())
            .unwrap();
        assert!(cache.find(&a, now()).is_some());
        assert!(cache.find(&b, now()).is_none());
    }
    #[test]
    fn obsolete_context_stops_during_sql_rows_before_preparing_overlay() {
        let read = Connection::open_in_memory().unwrap();
        read.execute_batch("CREATE TABLE commands(id INTEGER PRIMARY KEY,argv TEXT); CREATE TABLE places(id INTEGER PRIMARY KEY,host TEXT,dir TEXT); CREATE TABLE history(id INTEGER PRIMARY KEY,session INT,command_id INT,place_id INT,exit_status INT,start_time INT); INSERT INTO commands VALUES(1,'stable command'); INSERT INTO places VALUES(1,'fixture','/fixture'); WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<1000) INSERT INTO history SELECT x,1,1,1,0,1000+x FROM n;").unwrap();
        let context = Context::directory(b"/fixture".to_vec());
        assert!(!evidence_cancellable(&read, &context, || false)
            .unwrap()
            .is_empty());
        let checks = std::cell::Cell::new(0);
        let result = evidence_cancellable(&read, &context, || {
            checks.set(checks.get() + 1);
            checks.get() >= 32
        });
        assert!(matches!(result, Err(Error::Cancelled)));
        assert!(checks.get() < 1000);
    }
    /// The former SQL sample (join + sort in SQLite) must give identical evidence
    /// to the PK scan + Rust sort, including NULL/empty hosts, NULL sessions and
    /// start times, and the row limit.
    #[test]
    fn primary_key_sample_matches_the_former_join_and_sort() {
        let read = Connection::open_in_memory().unwrap();
        read.execute_batch(
            "CREATE TABLE commands(id INTEGER PRIMARY KEY,argv TEXT);
             CREATE TABLE places(id INTEGER PRIMARY KEY,host TEXT,dir TEXT);
             CREATE TABLE history(id INTEGER PRIMARY KEY,session INT,command_id INT,place_id INT,exit_status INT,start_time INT);
             INSERT INTO commands VALUES(1,'a'),(2,'b'),(3,'c'),(4,'d'),(5,'e'),(6,'f');
             INSERT INTO places VALUES(1,'b','/p/x'),(2,'a','/p/x'),(3,NULL,'/p/x'),(4,'','/q'),(5,'a','/p'),(6,'B','/p/y');
             WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<120000)
             INSERT INTO history SELECT x,
               CASE WHEN x%17=0 THEN NULL ELSE x%5 END, 1+(x*7)%6, 1+x%6, x%3=0,
               CASE WHEN x%23=0 THEN NULL ELSE 1000+x END FROM n;",
        )
        .unwrap();
        let mut context = Context::directory(b"/p/x".to_vec());
        context.project_root = Some(b"/p".to_vec());
        context.project_type = Some("rust".into());
        for (command, status) in [(&b"a"[..], 0), (&b"b"[..], 0)] {
            context.recent.push(RecentCommand {
                command: command.to_vec(),
                exit_status: Some(status),
            });
        }
        let actual = evidence_cancellable(&read, &context, || false).unwrap();
        assert!(actual.iter().any(|value| value.transition > 0));
        assert!(actual.iter().any(|value| value.project_type > 0));

        let recent: Vec<_> = context
            .recent
            .iter()
            .map(|command| {
                let id = read
                    .query_row(
                        "SELECT id FROM commands WHERE argv=CAST(?1 AS TEXT)",
                        [&command.command],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()
                    .unwrap();
                (id, command.exit_status)
            })
            .collect();
        let labels = HashMap::from([(b"/p".to_vec(), "rust".to_string())]);
        let (places, index) = load_places(&read, &context, &labels).unwrap();
        let mut statement = read
            .prepare(
                "WITH sample AS (SELECT h.id,h.session,h.command_id,h.exit_status,h.start_time,h.place_id,p.host FROM history h JOIN places p ON p.id=h.place_id WHERE h.start_time IS NULL OR h.start_time<=?2 ORDER BY h.id DESC LIMIT ?1) SELECT id,session,command_id,exit_status,start_time,place_id FROM sample ORDER BY host,session,start_time,id",
            )
            .unwrap();
        let reference: Vec<SampleRow> = statement
            .query_map([MAX_ROWS as i64, crate::now()], |row| {
                Ok(SampleRow {
                    id: row.get(0)?,
                    session: row.get(1)?,
                    command: row.get(2)?,
                    status: row.get(3)?,
                    started: row.get(4)?,
                    place: index[&row.get::<_, i64>(5)?],
                })
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(reference.len(), MAX_ROWS);
        let expected = evidence_from_sample(&recent, &places, &reference, || false).unwrap();
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
    }
    /// `FLAZSH_BENCH_DB=<copy of history.db> cargo test --release -p flazsh-service
    /// context_prep_timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn context_prep_timing() {
        let Some(path) = std::env::var_os("FLAZSH_BENCH_DB") else {
            return;
        };
        let read =
            Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mut context = Context::directory(b"/work/flazsh".to_vec());
        context.project_root = Some(b"/work".to_vec());
        let time = |label: &str, run: &dyn Fn()| {
            run();
            let start = std::time::Instant::now();
            for _ in 0..10 {
                run();
            }
            eprintln!("{label}: {:?} per call", start.elapsed() / 10);
        };
        time(
            "primary-key scan + rust sort (evidence_cancellable)",
            &|| {
                evidence_cancellable(&read, &context, || false).unwrap();
            },
        );
        time("former join + SQL sort (sample only)", &|| {
            let mut statement = read
                .prepare("WITH sample AS (SELECT h.id,h.session,h.command_id,h.exit_status,h.start_time,p.host,p.dir FROM history h JOIN places p ON p.id=h.place_id WHERE h.start_time IS NULL OR h.start_time<=?2 ORDER BY h.id DESC LIMIT ?1) SELECT session,command_id,exit_status,start_time,host,dir FROM sample ORDER BY host,session,start_time,id")
                .unwrap();
            let mut rows = statement.query([MAX_ROWS as i64, crate::now()]).unwrap();
            let mut n = 0;
            while let Some(row) = rows.next().unwrap() {
                n += row.get::<_, i64>(1).unwrap() & 1;
            }
            std::hint::black_box(n);
        });
        time("new sample only (load places + scan + sort)", &|| {
            let (places, index) = load_places(&read, &context, &HashMap::new()).unwrap();
            let mut sample =
                load_sample(&read, &index, &|| Ok(()), i64::MAX, crate::now(), MAX_ROWS).unwrap();
            sample.sort_unstable_by_key(|row| {
                (
                    places[row.place as usize].host,
                    row.session,
                    row.started,
                    row.id,
                )
            });
            std::hint::black_box(sample.len());
        });
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;

    /// A history of 700 rows over four hosts and sessions, with unknown hosts, sessions and
    /// times, a few commands started "in the future", and one unplaced row.
    fn history() -> Connection {
        let read = Connection::open_in_memory().unwrap();
        read.execute_batch(
            "CREATE TABLE commands (id INTEGER PRIMARY KEY, argv TEXT);
             CREATE TABLE places (id INTEGER PRIMARY KEY, host TEXT, dir TEXT);
             CREATE TABLE history (id INTEGER PRIMARY KEY, session INT, command_id INT,
               place_id INT, exit_status INT, start_time INT, duration INT);",
        )
        .unwrap();
        for id in 1..=9 {
            read.execute(
                "INSERT INTO commands VALUES (?1, ?2)",
                (id, format!("cmd{id}")),
            )
            .unwrap();
        }
        for (id, host, dir) in [
            (1, Some("a"), "/p/x"),
            (2, Some("a"), "/p/y"),
            (3, Some("b"), "/p/x"),
            (4, None, "/q"),
            (5, Some(""), "/q"),
        ] {
            read.execute("INSERT INTO places VALUES (?1, ?2, ?3)", (id, host, dir))
                .unwrap();
        }
        let mut state = 12345u64;
        let mut next = move |modulus: u64| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) % modulus
        };
        for id in 1..=700i64 {
            let session = (next(6) != 0).then(|| next(4) as i64);
            let command = 1 + next(9) as i64;
            let place = if id == 333 {
                None
            } else {
                Some(1 + next(5) as i64)
            };
            let status = (next(3) == 0).then(|| next(2) as i64);
            let started = match next(10) {
                0 => None,
                1 => Some(id * 10 + 5000),
                _ => Some(id * 10),
            };
            read.execute(
                "INSERT INTO history VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
                (id, session, command, place, status, started),
            )
            .unwrap();
        }
        read
    }

    #[test]
    fn a_window_gives_the_evidence_the_query_gives() {
        let read = history();
        let contexts = [
            Context::directory(b"/p/x".to_vec()),
            Context {
                directory: b"/p/y".to_vec(),
                project_root: Some(b"/p".to_vec()),
                project_type: Some("rust".into()),
                recent: vec![
                    RecentCommand {
                        command: b"cmd2".to_vec(),
                        exit_status: Some(0),
                    },
                    RecentCommand {
                        command: b"cmd5".to_vec(),
                        exit_status: None,
                    },
                ],
            },
        ];
        let limit = 100;
        let window = Window::load(&read, 400, 700, limit).unwrap();
        let (mut compared, mut informative) = (0, 0);
        // Runs inside the window, with a clock that cuts off some rows, and runs before it,
        // which the window cannot answer and must hand back to the query.
        for before in [700, 699, 650, 512, 401, 400, 333, 334, 300, 120, 50, 1] {
            for now in [i64::MAX, 6000, 3500, 0] {
                for context in &contexts {
                    let query =
                        evidence_bounded(&read, context, || false, before, now, None, limit)
                            .unwrap();
                    let windowed = evidence_bounded(
                        &read,
                        context,
                        || false,
                        before,
                        now,
                        Some(&window),
                        limit,
                    )
                    .unwrap();
                    assert_eq!(
                        format!("{windowed:?}"),
                        format!("{query:?}"),
                        "before {before} now {now}"
                    );
                    compared += 1;
                    informative += usize::from(!query.is_empty());
                }
            }
        }
        assert_eq!(compared, 96);
        assert!(informative > 40, "{informative}");
        // A run in the window is answered from it; one before it is not.
        assert!(window.slice(650, i64::MAX, limit).is_some());
        assert!(window.slice(300, i64::MAX, limit).is_none());
    }
}
