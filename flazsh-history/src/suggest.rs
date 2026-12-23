//! Background-prepared contextual ranking. Querying performs bounded prefix work
//! only: no discovery, I/O, clocks, learning or model inference on the key path.
use crate::prefix::MaxTree;
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

const CANDIDATE_BUDGET: usize = 64;
const CONTEXT_BUDGET: usize = 4096;
pub const POLICY_VERSION: u64 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Human,
    Automation,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct Usage {
    pub command_id: i64,
    pub text: Arc<[u8]>,
    pub occurrences: u64,
    /// Exponentially decayed counts, prepared off the interactive path.
    pub short_count: f64,
    pub long_count: f64,
    pub last_seen: i64,
    pub origin: Origin,
    /// Runs that exited 127: the shell found no such command.
    pub not_found: u32,
}

/// Knowledge from outside this crate about commands never to suggest: the failure
/// hints know which words are typos, and this crate cannot depend on them. The
/// daemon installs one judge; a command it holds a typo in stays in history and
/// searchable, and is never offered as ghost text.
pub trait TypoJudge: Send + Sync {
    fn holds_typo(&self, command: &[u8]) -> bool;
}

static TYPOS: RwLock<Option<Arc<dyn TypoJudge>>> = RwLock::new(None);

/// Replace the judge (`None` removes it). The old one is dropped here, outside any query.
pub fn install_typo_judge(judge: Option<Arc<dyn TypoJudge>>) {
    let old = match TYPOS.write() {
        Ok(mut slot) => std::mem::replace(&mut *slot, judge),
        Err(poisoned) => std::mem::replace(&mut *poisoned.into_inner(), judge),
    };
    drop(old);
}

/// One reference per query: the lock is held for the clone only, never across the query.
fn typo_judge() -> Option<Arc<dyn TypoJudge>> {
    match TYPOS.read() {
        Ok(slot) => slot.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

const RECENCY_WEIGHT: f64 = 14.0;
const SHORT_HORIZON: f64 = 7.0 * 86400.0;
const LONG_HORIZON: f64 = 90.0 * 86400.0;

/// Short and long decay factors after `age` seconds (half-lives of 7 and 90 days).
pub fn decay(age: f64) -> (f64, f64) {
    let age = age.max(0.0);
    ((-age / SHORT_HORIZON).exp2(), (-age / LONG_HORIZON).exp2())
}

impl Usage {
    /// Adds `count` uses last seen `age` seconds ago to the decayed counts.
    pub fn add_decayed(&mut self, count: f64, age: i64) {
        let (short, long) = decay(age as f64);
        self.short_count += count * short;
        self.long_count += count * long;
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Evidence {
    pub command_id: i64,
    pub directory: u32,
    pub project: u32,
    pub project_type: u32,
    pub transition: u32,
    pub samples: u32,
}

/// Only what ranking and filtering read after the build; the decayed counts
/// and provenance are folded into `score` and dropped (80 -> 40 bytes each).
struct Candidate {
    command_id: i64,
    text: Arc<[u8]>,
    score: i64,
    /// Epoch seconds, saturated to u32 (fills the padding; the struct stays 40 bytes).
    last_seen: u32,
    complexity: u8,
    once: bool,
    ephemeral: bool,
    displayable: bool,
}

/// Shared by every context: original text is retained exactly, never synthesized
/// by splitting a chain or replacing a historical path.
pub struct Catalog {
    commands: Vec<Candidate>,
    ids: HashMap<i64, usize>,
    ranked: MaxTree<(i64, i64)>,
    generation: u64,
}

pub struct ContextSnapshot {
    catalog: Arc<Catalog>,
    context_generation: u64,
    /// Positive contextual boosts over the global prior; sorted by catalog index.
    overlay: Vec<(usize, i64)>,
    ranked: MaxTree<(i64, i64)>,
}

#[derive(Debug, Clone)]
pub struct Suggestion {
    pub command_id: i64,
    pub text: Arc<[u8]>,
    pub catalog_generation: u64,
    pub context_generation: u64,
    pub policy_version: u64,
    /// An interpretable ranking score, NOT a calibrated acceptance probability.
    pub score: f64,
    /// Lead over the runner-up in score units; `f64::INFINITY` when it had none.
    pub gap: f64,
    /// Eligible candidates under the prefix (after display and typo filters), at most 64.
    pub candidates: u16,
    /// The winner's score came from the context overlay (directory, project, previous command).
    pub contextual: bool,
}

/// Signals the show gate reads, in order: bias, ln(prefix chars), score/10, min(gap, 5),
/// ln(1+candidates), contextual, ln(1+remaining bytes)/5. Changing them is a new policy.
pub const GATE_SIGNALS: usize = 7;

/// The calibration map's grid: the calibrated estimate at raw scores 0.0, 0.1, ..., 1.0.
pub const CALIBRATION_POINTS: usize = 11;
/// No map in the gate file: the estimate is the raw logistic probability.
pub const IDENTITY_CALIBRATION: [f64; CALIBRATION_POINTS] =
    [0.0, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0];

/// Show gate (policy 3): a logistic estimate that the ghost is exactly the command that
/// runs, from signals the ranker already has, passed through a monotone calibration map
/// fit on held-out rows so the estimate means what it says. Opt-in: without
/// `<history db>.gate` every ghost shows (a hidden ghost reads as "suggestions stopped
/// working" at short, crowded prefixes). `flazsh refit` fits weights nightly; until a
/// gate is opted in it only writes a candidate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gate {
    pub weights: [f64; GATE_SIGNALS],
    pub threshold: f64,
    /// Monotone map from raw score to calibrated estimate, at the grid points.
    pub calibration: [f64; CALIBRATION_POINTS],
}

impl Gate {
    /// Fitted on replayed history with a time split; on the held-out part it hid 86% of
    /// wrong ghosts and kept 81% of right ones. Used until a refit beats it.
    pub const DEFAULT: Gate = Gate {
        weights: [-0.50, 0.30, 0.86, 0.49, -1.12, 0.98, -0.72],
        threshold: 0.30,
        calibration: IDENTITY_CALIBRATION,
    };
    const HEADER: &'static str = "flazsh-gate 1";

    /// The calibrated estimate: the raw logistic probability through the map.
    pub fn probability(&self, signals: &[f64; GATE_SIGNALS]) -> f64 {
        let z: f64 = self.weights.iter().zip(signals).map(|(w, x)| w * x).sum();
        self.calibrate(1.0 / (1.0 + (-z).exp()))
    }

    /// Piecewise-linear through the map's grid points; monotone, so it never reorders rows.
    fn calibrate(&self, raw: f64) -> f64 {
        let t = raw.clamp(0.0, 1.0) * (CALIBRATION_POINTS - 1) as f64;
        let i = (t.floor() as usize).min(CALIBRATION_POINTS - 2);
        let frac = t - i as f64;
        self.calibration[i] * (1.0 - frac) + self.calibration[i + 1] * frac
    }

    /// Finite, bounded weights, a threshold that neither shows nor hides everything, and a
    /// bounded monotone calibration map.
    pub fn valid(&self) -> bool {
        self.weights
            .iter()
            .all(|w| w.is_finite() && w.abs() <= 50.0)
            && (0.02..=0.98).contains(&self.threshold)
            && self
                .calibration
                .iter()
                .all(|v| v.is_finite() && (0.0..=1.0).contains(v))
            && self.calibration.windows(2).all(|pair| pair[0] <= pair[1])
    }

    /// The file format: a header, the policy the signals belong to, the threshold, the
    /// weights and the calibration map; further lines are notes. A file for another policy
    /// is ignored. A file without the map (written before calibration) loads as identity.
    pub fn parse(text: &str) -> Option<Gate> {
        let mut lines = text.lines();
        (lines.next()? == Self::HEADER).then_some(())?;
        let mut policy = None;
        let mut threshold = None;
        let mut weights = None;
        let mut calibration = None;
        for line in lines {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "policy" => policy = value.trim().parse::<u64>().ok(),
                "threshold" => threshold = value.trim().parse::<f64>().ok(),
                "weights" => {
                    let parsed: Vec<f64> = value
                        .split_whitespace()
                        .map(str::parse)
                        .collect::<Result<_, _>>()
                        .ok()?;
                    weights = <[f64; GATE_SIGNALS]>::try_from(parsed).ok();
                }
                "calibration" => {
                    let parsed: Vec<f64> = value
                        .split_whitespace()
                        .map(str::parse)
                        .collect::<Result<_, _>>()
                        .ok()?;
                    calibration = <[f64; CALIBRATION_POINTS]>::try_from(parsed).ok();
                }
                _ => {}
            }
        }
        (policy? == POLICY_VERSION).then_some(())?;
        let gate = Gate {
            weights: weights?,
            threshold: threshold?,
            calibration: calibration.unwrap_or(IDENTITY_CALIBRATION),
        };
        gate.valid().then_some(gate)
    }

    pub fn render(&self, notes: &str) -> String {
        let weights: Vec<String> = self.weights.iter().map(|w| format!("{w:.6}")).collect();
        let calibration: Vec<String> = self.calibration.iter().map(|v| format!("{v:.6}")).collect();
        format!(
            "{}\npolicy {POLICY_VERSION}\nthreshold {:.4}\nweights {}\ncalibration {}\n{notes}",
            Self::HEADER,
            self.threshold,
            weights.join(" "),
            calibration.join(" ")
        )
    }
}

static LIVE_GATE: std::sync::RwLock<Option<Gate>> = std::sync::RwLock::new(None);

/// The gate suggestions are filtered by in this process; `None` (the default) shows every one.
pub fn live_gate() -> Option<Gate> {
    *LIVE_GATE.read().unwrap_or_else(|e| e.into_inner())
}

pub fn set_live_gate(gate: Option<Gate>) {
    *LIVE_GATE.write().unwrap_or_else(|e| e.into_inner()) = gate;
}

/// The gate the estimates are computed from: the live gate when one is opted in, else the
/// live gate's fitted map (`<history>.gate.live`), else the built-in weights. The show/hide
/// decision always uses `live_gate()`, so this only changes what the estimates mean, never
/// whether a ghost shows.
static ESTIMATE_GATE: std::sync::RwLock<Gate> = std::sync::RwLock::new(Gate::DEFAULT);

pub fn set_estimate_gate(gate: Gate) {
    *ESTIMATE_GATE.write().unwrap_or_else(|e| e.into_inner()) = gate;
}

fn estimate_gate() -> Gate {
    if let Some(gate) = live_gate() {
        gate
    } else {
        *ESTIMATE_GATE.read().unwrap_or_else(|e| e.into_inner())
    }
}

/// What identifies a shown ghost in the module's impression report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShownKey {
    pub command_id: i64,
    pub catalog_generation: u64,
    pub context_generation: u64,
    pub prefix_chars: u32,
}

/// The gate's estimate for recently shown ghosts, so an impression report can be stored
/// with it and the gate checked against what was accepted. Bounded; oldest dropped first.
#[derive(Default)]
struct Shown {
    estimates: HashMap<ShownKey, u16>,
    order: std::collections::VecDeque<ShownKey>,
}
const SHOWN_CAPACITY: usize = 4096;
static SHOWN: std::sync::OnceLock<std::sync::Mutex<Shown>> = std::sync::OnceLock::new();

fn shown() -> std::sync::MutexGuard<'static, Shown> {
    SHOWN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn remember_shown(key: ShownKey, probability: f64) {
    let permille = (probability * 1000.0).round().clamp(0.0, 1000.0) as u16;
    let mut shown = shown();
    if shown.estimates.insert(key, permille).is_none() {
        shown.order.push_back(key);
        while shown.order.len() > SHOWN_CAPACITY {
            if let Some(old) = shown.order.pop_front() {
                shown.estimates.remove(&old);
            }
        }
    }
}

/// The gate's estimate (per mille) when this ghost was shown, if it is still remembered.
pub fn shown_estimate(key: &ShownKey) -> Option<u16> {
    shown().estimates.get(key).copied()
}

impl Suggestion {
    pub fn gate_signals(&self, prefix: &[u8]) -> [f64; GATE_SIGNALS] {
        let prefix_chars = std::str::from_utf8(prefix)
            .map_or(prefix.len(), |text| text.chars().count())
            .max(1);
        let remaining = self.text.len().saturating_sub(prefix.len());
        [
            1.0,
            (prefix_chars as f64).ln(),
            self.score / 10.0,
            self.gap.min(5.0),
            f64::from(self.candidates).ln_1p(),
            f64::from(u8::from(self.contextual)),
            (remaining as f64).ln_1p() / 5.0,
        ]
    }

    /// The estimate that this suggestion, after `prefix`, is the command that runs: the live
    /// gate's when one is opted in, else the live gate's fitted map, else the built-in weights.
    pub fn show_probability(&self, prefix: &[u8]) -> f64 {
        estimate_gate().probability(&self.gate_signals(prefix))
    }

    /// Whether the ghost shows: always, unless a gate is opted in and rates it below its
    /// threshold. A shown ghost's estimate is remembered for its impression report.
    pub fn confident(&self, prefix: &[u8]) -> bool {
        let gate = live_gate();
        let probability = estimate_gate().probability(&self.gate_signals(prefix));
        if gate.is_some_and(|gate| probability < gate.threshold) {
            return false;
        }
        let prefix_chars =
            std::str::from_utf8(prefix).map_or(prefix.len(), |text| text.chars().count());
        remember_shown(
            ShownKey {
                command_id: self.command_id,
                catalog_generation: self.catalog_generation,
                context_generation: self.context_generation,
                prefix_chars: u32::try_from(prefix_chars).unwrap_or(u32::MAX),
            },
            probability,
        );
        true
    }
}

impl Catalog {
    /// Build/rebuild on a background compute worker and atomically publish an Arc.
    /// `now` uses Unix seconds, matching the imported legacy histdb timestamps.
    pub fn new(generation: u64, now: i64, usage: Vec<Usage>) -> Arc<Self> {
        let mut commands: Vec<_> = usage
            .into_iter()
            .map(|usage| {
                let complexity = complexity(&usage.text);
                let ephemeral = ephemeral(&usage.text);
                // A command no run ever found is a typo: keep it searchable, never suggest it.
                let displayable =
                    displayable(&usage.text) && u64::from(usage.not_found) < usage.occurrences;
                let age = now.saturating_sub(usage.last_seen).max(0) as f64;
                // Recency leads: an offline replay (ranking study) scored the newest matching command best, and
                // every step up to 14x lifted exact accepts while corrections fell.
                let recency = RECENCY_WEIGHT * (-age / 86400.0).exp2();
                let provenance = match usage.origin {
                    Origin::Human => 0.0,
                    Origin::Unknown => 0.25,
                    Origin::Automation => 3.0,
                };
                let score = 1.5 * positive(usage.long_count).ln_1p()
                    + positive(usage.short_count).ln_1p()
                    + recency
                    - if usage.occurrences <= 1 { 2.0 } else { 0.0 }
                    - if ephemeral { 3.0 } else { 0.0 }
                    - 1.5 * complexity.min(4) as f64
                    - provenance;
                Candidate {
                    command_id: usage.command_id,
                    text: usage.text,
                    score: fixed(score),
                    last_seen: u32::try_from(usage.last_seen.max(0)).unwrap_or(u32::MAX),
                    complexity: complexity.min(4) as u8,
                    once: usage.occurrences <= 1,
                    ephemeral,
                    displayable,
                }
            })
            .collect();
        commands.sort_unstable_by(|a, b| a.text.cmp(&b.text));
        // Collecting 64-byte `Usage` into 40-byte `Candidate` reuses the old
        // allocation; without this the vector keeps the difference.
        commands.shrink_to_fit();
        let ids = commands
            .iter()
            .enumerate()
            .map(|(index, command)| (command.command_id, index))
            .collect();
        let ranked = MaxTree::new(
            commands
                .iter()
                .map(|command| (command.score, command.command_id))
                .collect(),
        );
        Arc::new(Self {
            commands,
            ids,
            ranked,
            generation,
        })
    }

    #[cfg(test)]
    fn len_for_test(&self) -> usize {
        self.commands.len()
    }

    /// Recompute only after context events, never inside a per-keystroke request.
    /// Bounded overlays share the full global dictionary instead of copying it.
    pub fn prepare(
        self: &Arc<Self>,
        context_generation: u64,
        evidence: &[Evidence],
    ) -> ContextSnapshot {
        let mut overlay: Vec<_> = evidence
            .iter()
            .filter_map(|evidence| {
                let index = *self.ids.get(&evidence.command_id)?;
                let reliability = evidence.samples as f64 / (evidence.samples as f64 + 32.0);
                let boost = reliability
                    * (2.0 * (evidence.directory as f64).ln_1p()
                        + 1.2 * (evidence.project as f64).ln_1p()
                        + 0.5 * (evidence.project_type as f64).ln_1p()
                        + 3.0 * (evidence.transition as f64).ln_1p());
                (boost > 0.0).then_some((
                    index,
                    self.commands[index].score.saturating_add(fixed(boost)),
                ))
            })
            .collect();
        overlay.sort_unstable_by_key(|&(index, score)| (std::cmp::Reverse(score), index));
        overlay.truncate(CONTEXT_BUDGET);
        overlay.sort_unstable_by_key(|&(index, score)| (index, std::cmp::Reverse(score)));
        overlay.dedup_by_key(|entry| entry.0);
        // So `prepared_bytes` (capacity) matches what the heap holds.
        overlay.shrink_to_fit();
        let ranked = MaxTree::new(
            overlay
                .iter()
                .map(|&(index, score)| (score, self.commands[index].command_id))
                .collect(),
        );
        ContextSnapshot {
            catalog: Arc::clone(self),
            context_generation,
            overlay,
            ranked,
        }
    }
}

impl ContextSnapshot {
    /// Incremental prepared-context allocation, excluding the shared catalog.
    /// Background registries charge this once per shared snapshot, not per token.
    pub fn prepared_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.overlay.capacity() * std::mem::size_of::<(usize, i64)>()
            + self.ranked.allocated_bytes()
    }

    pub fn generation(&self) -> u64 {
        self.context_generation
    }

    /// Whether this snapshot reads `catalog` (and so pins no other one).
    pub fn reads(&self, catalog: &Arc<Catalog>) -> bool {
        Arc::ptr_eq(&self.catalog, catalog)
    }

    /// The same contextual boosts over a newer catalog. A snapshot owns an
    /// `Arc<Catalog>`, so one left on an old generation keeps that whole catalog
    /// alive; rebasing moves each boost to the command's index in `catalog` by
    /// command id, with no evidence SQL, and lets the old catalog go. Commands
    /// gone from `catalog` lose their boost.
    pub fn rebase(&self, catalog: &Arc<Catalog>) -> ContextSnapshot {
        let mut overlay: Vec<_> = self
            .overlay
            .iter()
            .filter_map(|&(index, score)| {
                let old = &self.catalog.commands[index];
                let boost = score.saturating_sub(old.score);
                let moved = *catalog.ids.get(&old.command_id)?;
                Some((moved, catalog.commands[moved].score.saturating_add(boost)))
            })
            .collect();
        overlay.sort_unstable_by_key(|&(index, score)| (index, std::cmp::Reverse(score)));
        overlay.dedup_by_key(|entry| entry.0);
        // So `prepared_bytes` (capacity) matches what the heap holds.
        overlay.shrink_to_fit();
        let ranked = MaxTree::new(
            overlay
                .iter()
                .map(|&(index, score)| (score, catalog.commands[index].command_id))
                .collect(),
        );
        ContextSnapshot {
            catalog: Arc::clone(catalog),
            context_generation: self.context_generation,
            overlay,
            ranked,
        }
    }

    /// Bounded candidate retrieval from global and contextual summaries. The
    /// caller must separately validate editor generation and prefix before paint.
    pub fn suggest(&self, prefix: &[u8]) -> Option<Suggestion> {
        self.suggest_cancellable(prefix, || false)
    }
    pub fn suggest_cancellable(
        &self,
        prefix: &[u8],
        cancelled: impl Fn() -> bool,
    ) -> Option<Suggestion> {
        if cancelled() {
            return None;
        }
        if prefix.is_empty() || prefix.len() > 512 {
            return None;
        }
        // Byte bounds protect payload/work; policy thresholds count Unicode
        // scalar characters. Invalid or partial UTF-8 must never form a suffix.
        let prefix_chars = std::str::from_utf8(prefix).ok()?.chars().count();
        let catalog = &self.catalog;
        let left = catalog
            .commands
            .partition_point(|command| command.text.as_ref() < prefix);
        let right = left
            + catalog.commands[left..].partition_point(|command| command.text.starts_with(prefix));
        let overlay_left = self.overlay.partition_point(|entry| entry.0 < left);
        let overlay_right = self.overlay.partition_point(|entry| entry.0 < right);
        let mut candidates = catalog.ranked.top(left, right, CANDIDATE_BUDGET / 2);
        candidates.reserve(CANDIDATE_BUDGET / 2);
        candidates.extend(
            self.ranked
                .top(overlay_left, overlay_right, CANDIDATE_BUDGET / 2)
                .into_iter()
                .map(|index| self.overlay[index].0),
        );
        candidates.sort_unstable();
        candidates.dedup();
        let judge = typo_judge();
        let mut best: Option<(i64, usize)> = None;
        let mut second = None;
        let mut eligible: u16 = 0;
        for index in candidates {
            if cancelled() {
                return None;
            }
            let command = &catalog.commands[index];
            if !command.displayable || command.text.len() <= prefix.len() {
                continue;
            }
            if command.once && (command.ephemeral || command.complexity > 0) && prefix_chars < 12 {
                continue;
            }
            if command.once && prefix_chars < 3 {
                continue;
            }
            let overlay = self
                .overlay
                .binary_search_by_key(&index, |entry| entry.0)
                .ok()
                .map(|i| self.overlay[i].1);
            let score = overlay.unwrap_or(command.score);
            eligible = eligible.saturating_add(1);
            let matters =
                best.is_none_or(|(old, _)| score > old) || second.is_none_or(|old| score > old);
            // A command with a known typo is hidden like a non-displayable one. Judged
            // only when it would rank: a candidate below the runner-up changes nothing.
            if matters
                && judge
                    .as_ref()
                    .is_some_and(|judge| judge.holds_typo(&command.text))
            {
                continue;
            }
            if best.is_none_or(|(old, _)| score > old) {
                second = best.map(|(score, _)| score);
                best = Some((score, index));
            } else if second.is_none_or(|old| score > old) {
                second = Some(score);
            }
        }
        if cancelled() {
            return None;
        }
        let (score, index) = best?;
        if score <= 0
            || (prefix_chars <= 2 && second.is_some_and(|second| score - second < fixed(0.05)))
        {
            return None;
        }
        let command = &catalog.commands[index];
        let contextual = self
            .overlay
            .binary_search_by_key(&index, |entry| entry.0)
            .is_ok();
        Some(Suggestion {
            command_id: command.command_id,
            text: Arc::clone(&command.text),
            catalog_generation: catalog.generation,
            context_generation: self.context_generation,
            policy_version: POLICY_VERSION,
            score: score as f64 / 1_000_000.0,
            gap: second.map_or(f64::INFINITY, |second| {
                (score - second) as f64 / 1_000_000.0
            }),
            candidates: eligible,
            contextual,
        })
    }

    /// Up to `limit` (at most 16) history commands that extend `prefix`, best first.
    /// Up/Down history: displayable or multi-line (`for` loops, pastes; see `recallable`)
    /// commands that start with `prefix` (empty allowed) and
    /// differ from it, most recently run in any session first. No score, typo or one-off
    /// filter: arrow keys show everything that was typed. At most `limit` (32).
    pub fn recent(&self, prefix: &[u8], limit: usize) -> Vec<Arc<[u8]>> {
        if prefix.len() > 512 || limit == 0 {
            return Vec::new();
        }
        let commands = &self.catalog.commands;
        let left = commands.partition_point(|command| command.text.as_ref() < prefix);
        let right =
            left + commands[left..].partition_point(|command| command.text.starts_with(prefix));
        let mut found: Vec<&Candidate> = commands[left..right]
            .iter()
            .filter(|command| {
                (command.displayable || recallable(&command.text))
                    && command.text.len() > prefix.len()
            })
            .collect();
        let limit = limit.min(32);
        // Newest first; equal times keep byte order so replies are stable.
        let order = |a: &&Candidate, b: &&Candidate| {
            b.last_seen
                .cmp(&a.last_seen)
                .then_with(|| a.text.cmp(&b.text))
        };
        if found.len() > limit {
            found.select_nth_unstable_by(limit, order);
            found.truncate(limit);
        }
        found.sort_by(order);
        found
            .into_iter()
            .map(|command| Arc::clone(&command.text))
            .collect()
    }

    /// The same eligibility as ghost text (displayable, longer than the prefix, one-off
    /// commands need a longer prefix, known typos hidden), but no confidence gate: the
    /// user asked for a list, so a close race still returns both.
    pub fn complete(&self, prefix: &[u8], limit: usize) -> Vec<Arc<[u8]>> {
        if prefix.is_empty() || prefix.len() > 512 || limit == 0 {
            return Vec::new();
        }
        let Some(prefix_chars) = std::str::from_utf8(prefix)
            .ok()
            .map(|text| text.chars().count())
        else {
            return Vec::new();
        };
        let catalog = &self.catalog;
        let left = catalog
            .commands
            .partition_point(|command| command.text.as_ref() < prefix);
        let right = left
            + catalog.commands[left..].partition_point(|command| command.text.starts_with(prefix));
        let overlay_left = self.overlay.partition_point(|entry| entry.0 < left);
        let overlay_right = self.overlay.partition_point(|entry| entry.0 < right);
        // Over-fetch: ineligible commands drop out below.
        let mut candidates = catalog.ranked.top(left, right, CANDIDATE_BUDGET / 2);
        candidates.extend(
            self.ranked
                .top(overlay_left, overlay_right, CANDIDATE_BUDGET / 2)
                .into_iter()
                .map(|index| self.overlay[index].0),
        );
        candidates.sort_unstable();
        candidates.dedup();
        let judge = typo_judge();
        let mut scored: Vec<(i64, usize)> = Vec::new();
        for index in candidates {
            let command = &catalog.commands[index];
            if !command.displayable || command.text.len() <= prefix.len() {
                continue;
            }
            if command.once && (command.ephemeral || command.complexity > 0) && prefix_chars < 12 {
                continue;
            }
            if command.once && prefix_chars < 3 {
                continue;
            }
            let score = self
                .overlay
                .binary_search_by_key(&index, |entry| entry.0)
                .ok()
                .map_or(command.score, |i| self.overlay[i].1);
            if score <= 0
                || judge
                    .as_ref()
                    .is_some_and(|judge| judge.holds_typo(&command.text))
            {
                continue;
            }
            scored.push((score, index));
        }
        // Higher score first; equal scores keep catalog (byte) order, so replies are stable.
        scored.sort_by_key(|&(score, index)| (std::cmp::Reverse(score), index));
        scored
            .into_iter()
            .take(limit.min(16))
            .map(|(_, index)| Arc::clone(&catalog.commands[index].text))
            .collect()
    }
}

/// Ghost text must not reorder, hide or add terminal lines. Reject Cc, Cf and
/// Unicode line/paragraph separators, without rewriting stored history bytes.
/// Cf ranges: Unicode 17.0.0 DerivedGeneralCategory.txt (fixed policy version).
/// https://www.unicode.org/Public/17.0.0/ucd/extracted/DerivedGeneralCategory.txt
fn unsafe_display_character(character: char) -> bool {
    character.is_control()
        || matches!(character,
            '\u{00ad}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061c}'
            | '\u{06dd}'
            | '\u{070f}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}')
}

fn positive(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1e12)
    } else {
        0.0
    }
}
fn fixed(value: f64) -> i64 {
    (value.clamp(-1e6, 1e6) * 1_000_000.0) as i64
}
fn displayable(text: &[u8]) -> bool {
    if text.len() > 512 || text.is_empty() || text[0] == b' ' {
        return false;
    }
    // Most history is ASCII, where the only unsafe characters are C0 and DEL.
    if text.is_ascii() {
        return !text.iter().any(u8::is_ascii_control);
    }
    std::str::from_utf8(text).is_ok_and(|text| !text.chars().any(unsafe_display_character))
}
/// A multi-line command is never ghost text, but Up recalls it, as stock zsh does: safe
/// to put in the buffer when only its line breaks and tabs keep it from `displayable`.
fn recallable(text: &[u8]) -> bool {
    if text.is_empty()
        || text.len() > 512
        || text[0] == b' '
        || memchr::memchr(b'\n', text).is_none()
    {
        return false;
    }
    std::str::from_utf8(text).is_ok_and(|text| {
        !text
            .chars()
            .any(|c| c != '\n' && c != '\t' && unsafe_display_character(c))
    })
}
fn ephemeral(text: &[u8]) -> bool {
    // Every needle starts with '/': test only at slashes.
    const NEEDLES: [&[u8]; 4] = [b"/tmp/", b"/var/folders/", b"/.tmp/", b"/generated/"];
    memchr::memchr_iter(b'/', text)
        .any(|at| NEEDLES.iter().any(|needle| text[at..].starts_with(needle)))
}
fn complexity(text: &[u8]) -> u32 {
    if memchr::memchr3(b';', b'|', b'&', text).is_none()
        && memchr::memchr2(b'`', b'\n', text).is_none()
    {
        return 0;
    }
    let mut quote = 0;
    let mut escaped = false;
    let mut count = 0;
    for &byte in text {
        if escaped {
            escaped = false;
            continue;
        }
        if byte == b'\\' && quote != b'\'' {
            escaped = true;
            continue;
        }
        if quote != 0 {
            if byte == quote {
                quote = 0;
            }
            continue;
        }
        if byte == b'\'' || byte == b'"' {
            quote = byte;
            continue;
        }
        if matches!(byte, b';' | b'|' | b'&' | b'`' | b'\n') {
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod display_policy_tests {
    use super::*;

    /// Held by every test that reads an estimate or sets `ESTIMATE_GATE` (a process global the
    /// tests share). Restores the built-in gate when dropped, even after a failed assert.
    static ESTIMATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    struct EstimateGate(
        #[allow(dead_code, reason = "held for its Drop, never read")]
        std::sync::MutexGuard<'static, ()>,
    );
    impl EstimateGate {
        fn hold() -> Self {
            let guard = ESTIMATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            set_estimate_gate(Gate::DEFAULT);
            Self(guard)
        }
    }
    impl Drop for EstimateGate {
        fn drop(&mut self) {
            set_estimate_gate(Gate::DEFAULT);
        }
    }
    use crate::{
        search::{Cursor, Index},
        Command,
    };

    fn usage(id: i64, text: &[u8], occurrences: u64) -> Usage {
        Usage {
            command_id: id,
            text: Arc::from(text),
            occurrences,
            short_count: occurrences as f64,
            long_count: occurrences as f64,
            last_seen: 100,
            origin: Origin::Unknown,
            not_found: 0,
        }
    }

    #[test]
    fn recent_lists_newest_first_by_prefix_without_score_filters() {
        let mut older = usage(1, b"git status", 50);
        older.last_seen = 10;
        let mut newer = usage(2, b"git switch main", 1);
        newer.last_seen = 30;
        let mut middle = usage(3, b"git log", 1);
        middle.last_seen = 20;
        let other = usage(4, b"ls", 1);
        // Up recalls a multi-line command (a loop, a paste) as stock zsh does; one carrying a
        // terminal escape stays hidden.
        let mut multiline = usage(5, b"git a\nb", 1);
        multiline.last_seen = 99;
        let mut escaped = usage(6, b"git x\n\x1b[2J", 1);
        escaped.last_seen = 98;
        let snapshot = Catalog::new(
            1,
            100,
            vec![older, newer, middle, other, multiline, escaped],
        )
        .prepare(1, &[]);
        let texts = |prefix: &[u8], limit| -> Vec<Vec<u8>> {
            snapshot
                .recent(prefix, limit)
                .iter()
                .map(|t| t.to_vec())
                .collect()
        };
        assert_eq!(
            texts(b"git", 32),
            [
                b"git a\nb".to_vec(),
                b"git switch main".to_vec(),
                b"git log".to_vec(),
                b"git status".to_vec()
            ]
        );
        assert_eq!(texts(b"git", 2).len(), 2);
        assert_eq!(
            texts(b"git status", 32),
            Vec::<Vec<u8>>::new(),
            "equal is not longer"
        );
        assert_eq!(
            texts(b"", 32)[0],
            b"ls",
            "empty prefix: every command, newest first"
        );
        assert!(texts(b"zzz", 32).is_empty());
    }

    #[test]
    fn invalid_utf8_candidates_and_partial_prefixes_abstain_without_losing_history() {
        let original = b"echo \xfforiginal";
        let catalog = Catalog::new(
            1,
            100,
            vec![usage(1, original, 100), usage(2, b"echo safe", 10)],
        );
        assert_eq!(
            catalog
                .prepare(1, &[])
                .suggest(b"echo")
                .unwrap()
                .text
                .as_ref(),
            b"echo safe"
        );
        let unicode =
            Catalog::new(1, 100, vec![usage(3, "界面命令".as_bytes(), 10)]).prepare(1, &[]);
        assert!(unicode.suggest(&"界".as_bytes()[..1]).is_none());
        assert!(unicode.suggest(b"\xff").is_none());
        let history = Index::new(
            1,
            vec![Command {
                id: 1,
                text: original.to_vec(),
                last_seen: 100,
            }],
        );
        assert_eq!(
            history.search(b"echo", Cursor::default(), 20).commands[0].as_ref(),
            original
        );
    }

    #[test]
    fn bidi_controls_formatting_and_unicode_line_controls_never_become_ghost_text() {
        let dangerous = [
            '\u{061c}',
            '\u{200e}',
            '\u{200f}',
            '\u{202a}',
            '\u{202b}',
            '\u{202c}',
            '\u{202d}',
            '\u{202e}',
            '\u{2066}',
            '\u{2067}',
            '\u{2068}',
            '\u{2069}',
            '\u{0085}',
            '\u{009b}',
            '\u{2028}',
            '\u{2029}',
            '\u{00ad}',
            '\u{200b}',
            '\u{200c}',
            '\u{200d}',
            '\u{2060}',
            '\u{feff}',
            '\u{fff9}',
            '\u{e0061}',
            '\u{0600}',
            '\u{13430}',
            '\u{1bca0}',
            '\u{1d173}',
        ];
        for character in dangerous {
            let original = format!("echo {character}hidden").into_bytes();
            let catalog = Catalog::new(1, 100, vec![usage(1, &original, 100)]);
            assert!(
                catalog.prepare(1, &[]).suggest(b"echo").is_none(),
                "U+{:04X}",
                character as u32
            );
            // Display safety is an abstention policy, never a history mutation.
            let history = Index::new(
                1,
                vec![Command {
                    id: 1,
                    text: original.clone(),
                    last_seen: 100,
                }],
            );
            assert_eq!(
                history.search(b"echo", Cursor::default(), 20).commands[0].as_ref(),
                original
            );
        }
    }

    #[test]
    fn singleton_non_ascii_prefixes_need_three_characters_not_three_bytes() {
        let original = "界面命令".as_bytes();
        let snapshot = Catalog::new(1, 100, vec![usage(1, original, 1)]).prepare(1, &[]);
        assert!(snapshot.suggest("界".as_bytes()).is_none());
        assert!(snapshot.suggest("界面".as_bytes()).is_none());
        assert_eq!(
            snapshot.suggest("界面命".as_bytes()).unwrap().text.as_ref(),
            original
        );
    }

    #[test]
    fn ambiguous_non_ascii_prefixes_keep_the_short_character_margin_gate() {
        let snapshot = Catalog::new(
            1,
            100,
            vec![
                usage(1, "界面命令一".as_bytes(), 20),
                usage(2, "界面命令二".as_bytes(), 20),
            ],
        )
        .prepare(1, &[]);
        assert!(snapshot.suggest("界".as_bytes()).is_none());
        assert!(snapshot.suggest("界面".as_bytes()).is_none());
        assert!(snapshot.suggest("界面命".as_bytes()).is_some());
    }

    #[test]
    fn catalog_and_overlay_hold_no_spare_capacity() {
        let usages: Vec<_> = (0..1000)
            .map(|n| usage(n, format!("cmd {n}").as_bytes(), 5))
            .collect();
        let catalog = Catalog::new(1, 100, usages);
        assert_eq!(catalog.commands.capacity(), catalog.commands.len());
        let evidence: Vec<_> = (0..300)
            .map(|n| Evidence {
                command_id: n,
                directory: 3,
                project: 0,
                project_type: 0,
                transition: 0,
                samples: 4,
            })
            .collect();
        let snapshot = catalog.prepare(1, &evidence);
        assert!(!snapshot.overlay.is_empty());
        assert_eq!(snapshot.overlay.capacity(), snapshot.overlay.len());
        let rebased = snapshot.rebase(&catalog);
        assert_eq!(rebased.overlay.capacity(), rebased.overlay.len());
    }
    #[test]
    fn rebased_context_matches_a_fresh_prepare_and_releases_the_old_catalog() {
        let evidence = [Evidence {
            command_id: 2,
            directory: 1000,
            samples: 1000,
            ..Evidence::default()
        }];
        let old = Catalog::new(
            1,
            100,
            vec![usage(1, b"git status", 50), usage(2, b"git stash", 10)],
        );
        let stale = old.prepare(1, &evidence);
        // A new command sorts first, so every catalog index moves.
        let new = Catalog::new(
            2,
            100,
            vec![
                usage(1, b"git status", 51),
                usage(2, b"git stash", 10),
                usage(3, b"git add", 5),
            ],
        );
        let text = |snapshot: &ContextSnapshot| snapshot.suggest(b"git st").unwrap().text;
        assert_eq!(
            text(&new.prepare(1, &[])).as_ref(),
            b"git status",
            "global prior"
        );
        let rebased = stale.rebase(&new);
        assert_eq!(text(&rebased), text(&new.prepare(1, &evidence)));
        assert_eq!(
            text(&rebased).as_ref(),
            b"git stash",
            "context boost survives"
        );
        assert!(rebased.reads(&new) && !rebased.reads(&old));
        assert_eq!(rebased.generation(), stale.generation());
        drop(stale);
        assert_eq!(
            Arc::strong_count(&old),
            1,
            "old catalog is no longer pinned"
        );
        // A boosted command that left the catalog simply loses its boost.
        let gone = Catalog::new(3, 100, vec![usage(1, b"git status", 51)]);
        assert_eq!(text(&rebased.rebase(&gone)).as_ref(), b"git status");
    }

    #[test]
    fn complex_singletons_need_twelve_characters_even_with_strong_context() {
        let text = format!("{}; pwd", "界".repeat(12));
        let snapshot = Catalog::new(1, 100, vec![usage(1, text.as_bytes(), 1)]).prepare(
            1,
            &[Evidence {
                command_id: 1,
                directory: 1000,
                samples: 1000,
                ..Evidence::default()
            }],
        );
        // Strong evidence deliberately isolates the conservative prefix gate.
        assert!(snapshot.suggest("界".repeat(4).as_bytes()).is_none());
        assert!(snapshot.suggest("界".repeat(11).as_bytes()).is_none());
        assert_eq!(
            snapshot
                .suggest("界".repeat(12).as_bytes())
                .unwrap()
                .text
                .as_ref(),
            text.as_bytes()
        );
    }

    #[test]
    fn payload_limit_stays_in_bytes_and_ordinary_unicode_remains_exact() {
        let text = format!("{}ab", "界".repeat(170));
        assert_eq!(text.len(), 512);
        let prefix = format!("{}a", "界".repeat(170));
        let snapshot = Catalog::new(1, 100, vec![usage(1, text.as_bytes(), 20)]).prepare(1, &[]);
        assert_eq!(
            snapshot.suggest(prefix.as_bytes()).unwrap().text.as_ref(),
            text.as_bytes()
        );
        assert!(snapshot.suggest("界".repeat(171).as_bytes()).is_none());
        let oversized = format!("{text}c");
        assert!(
            Catalog::new(1, 100, vec![usage(2, oversized.as_bytes(), 20)])
                .prepare(1, &[])
                .suggest(prefix.as_bytes())
                .is_none()
        );
    }
    #[test]
    fn cancellation_stops_candidate_scoring_without_changing_default_results() {
        let entries = (1..=100)
            .map(|id| usage(id, format!("stable-{id:04}").as_bytes(), 2))
            .collect();
        let snapshot = Catalog::new(1, 1000, entries).prepare(1, &[]);
        assert!(snapshot.suggest(b"stable").is_some());
        let checks = std::cell::Cell::new(0);
        assert!(snapshot
            .suggest_cancellable(b"stable", || {
                checks.set(checks.get() + 1);
                checks.get() >= 4
            })
            .is_none());
        assert!(checks.get() <= 8);
    }

    #[test]
    fn commands_no_run_ever_found_are_never_suggested_but_stay_searchable() {
        let typo = Usage {
            not_found: 3,
            ..usage(1, b"cladue --model sonnet", 3)
        };
        let once_found = Usage {
            not_found: 2,
            ..usage(2, b"clang --version", 3)
        };
        let snapshot = Catalog::new(
            1,
            100,
            vec![
                typo.clone(),
                once_found,
                usage(3, b"claude --model sonnet", 1),
            ],
        )
        .prepare(1, &[]);
        assert!(snapshot.suggest(b"clad").is_none());
        assert_eq!(
            &*snapshot.suggest(b"clan").unwrap().text,
            b"clang --version"
        );
        assert_eq!(
            &*snapshot.suggest(b"clau").unwrap().text,
            b"claude --model sonnet"
        );
        let index = Index::from_usage(1, &[typo]);
        let page = index.search(b"clad", Cursor::default(), 20);
        assert_eq!(page.commands.len(), 1, "search still finds it, for forget");
    }

    #[test]
    fn usage_stays_one_cache_line() {
        // The daemon keeps one per command resident; the count rides in padding.
        assert_eq!(std::mem::size_of::<Usage>(), 64);
    }

    struct Stub(&'static [u8]);
    impl TypoJudge for Stub {
        fn holds_typo(&self, command: &[u8]) -> bool {
            command.starts_with(self.0)
        }
    }

    /// The judge is process-wide: tests that install one take turns.
    static JUDGE_TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_command_the_judge_holds_a_typo_in_is_never_suggested_but_stays_in_the_catalog() {
        let _turn = JUDGE_TURN.lock().unwrap_or_else(|e| e.into_inner());
        let catalog = Catalog::new(
            1,
            100,
            vec![
                usage(1, b"git mrge main", 40),
                usage(2, b"git merge main", 3),
            ],
        );
        let snapshot = catalog.prepare(1, &[]);
        assert_eq!(
            snapshot.suggest(b"git m").unwrap().text.as_ref(),
            b"git mrge main",
            "without a judge the more used command wins"
        );
        install_typo_judge(Some(Arc::new(Stub(b"git mrge"))));
        let hidden = snapshot.suggest(b"git m");
        // The next best is offered instead; the hidden one is still in the catalog.
        let hidden_text = hidden.map(|s| s.text);
        assert_eq!(hidden_text.as_deref(), Some(&b"git merge main"[..]));
        assert!(snapshot.suggest(b"git mrge").is_none());
        install_typo_judge(None);
        assert!(snapshot.suggest(b"git mrge").is_some());
        assert_eq!(catalog.len_for_test(), 2);
    }

    #[test]
    fn the_show_gate_keeps_a_clear_winner_and_hides_a_guess() {
        let _gate = EstimateGate::hold();
        let suggestion =
            |score: f64, gap: f64, candidates: u16, contextual: bool, text: &[u8]| Suggestion {
                command_id: 1,
                text: Arc::from(text),
                catalog_generation: 1,
                context_generation: 1,
                policy_version: POLICY_VERSION,
                score,
                gap,
                candidates,
                contextual,
            };
        let passes = |s: &Suggestion, prefix: &[u8]| {
            Gate::DEFAULT.probability(&s.gate_signals(prefix)) >= Gate::DEFAULT.threshold
        };
        // A strong, contextual winner far ahead of a lone rival.
        let clear = suggestion(9.0, 4.0, 2, true, b"git status");
        assert!(
            passes(&clear, b"git s"),
            "{}",
            clear.show_probability(b"git s")
        );
        // One of many near-equal candidates, with a long remainder after one character.
        let guess = suggestion(
            1.0,
            0.01,
            40,
            false,
            b"git log --oneline --graph --decorate --all",
        );
        assert!(!passes(&guess, b"g"), "{}", guess.show_probability(b"g"));
        // No gate is opted in: the daemon shows even the guess.
        assert!(live_gate().is_none() && guess.confident(b"g"));
        // More typed text never lowers the estimate for the same remainder signals.
        assert!(guess.show_probability(b"git log") > guess.show_probability(b"g"));
    }

    #[test]
    fn the_estimate_gate_drives_estimates_while_the_show_gate_stays_off() {
        let _gate = EstimateGate::hold();
        // A fitted map that pulls the top down: what `<history>.gate.live` carries.
        let fitted = Gate {
            threshold: 0.30,
            calibration: [0.0, 0.05, 0.1, 0.15, 0.2, 0.3, 0.4, 0.45, 0.5, 0.55, 0.6],
            ..Gate::DEFAULT
        };
        set_estimate_gate(fitted);
        let text: &[u8] = b"git status";
        let s = Suggestion {
            command_id: 1,
            text: Arc::from(text),
            catalog_generation: 1,
            context_generation: 1,
            policy_version: POLICY_VERSION,
            score: 9.0,
            gap: 4.0,
            candidates: 2,
            contextual: true,
        };
        let prefix = b"git s";
        let signals = s.gate_signals(prefix);
        let raw = Gate::DEFAULT.probability(&signals);
        let estimate = s.show_probability(prefix);
        // The estimate follows the fitted map, not the identity built-in.
        assert!((estimate - fitted.probability(&signals)).abs() < 1e-9);
        assert!(estimate < raw, "the fitted map pulls the estimate down");
        // No show gate is opted in: the ghost still shows, on the fitted estimate.
        assert!(live_gate().is_none() && s.confident(prefix));
    }

    #[test]
    fn a_gate_file_round_trips_and_a_bad_one_is_ignored() {
        let text = Gate::DEFAULT.render("fitted 0\n");
        assert_eq!(Gate::parse(&text), Some(Gate::DEFAULT));
        let other_policy = text.replace(
            &format!("policy {POLICY_VERSION}"),
            &format!("policy {}", POLICY_VERSION + 1),
        );
        assert_eq!(Gate::parse(&other_policy), None);
        assert_eq!(
            Gate::parse(&text.replace("flazsh-gate 1", "flazsh-gate 2")),
            None
        );
        assert_eq!(Gate::parse(&text.replace("-0.500000", "NaN")), None);
        assert_eq!(
            Gate::parse(&text.replace(" -0.720000", "")),
            None,
            "six weights"
        );
        assert_eq!(
            Gate::parse(&text.replace("threshold 0.3000", "threshold 0.99")),
            None
        );
        assert_eq!(Gate::parse(""), None);
    }

    #[test]
    fn a_gate_file_without_a_calibration_map_loads_as_the_identity() {
        let gate = Gate {
            threshold: 0.35,
            ..Gate::DEFAULT
        };
        let rendered = gate.render("fitted 0\n");
        let old: Vec<&str> = rendered
            .lines()
            .filter(|line| !line.starts_with("calibration"))
            .collect();
        let parsed = Gate::parse(&old.join("\n")).expect("an old gate file");
        assert_eq!(parsed, gate);
        // It scores exactly as the raw logistic did before the map existed.
        let signals = [1.0, 2.3, 0.8, 1.5, 1.2, 1.0, 0.4];
        let z: f64 = gate.weights.iter().zip(&signals).map(|(w, x)| w * x).sum();
        assert_eq!(parsed.probability(&signals), 1.0 / (1.0 + (-z).exp()));
    }

    #[test]
    fn the_calibration_map_is_monotone_so_it_never_reorders_rows() {
        let gate = Gate {
            calibration: [0.0, 0.05, 0.2, 0.2, 0.5, 0.5, 0.8, 0.9, 0.9, 0.99, 1.0],
            ..Gate::DEFAULT
        };
        assert!(gate.valid());
        let mut last = 0.0f64;
        for step in 0..=1000 {
            let raw = step as f64 / 1000.0;
            let calibrated = gate.calibrate(raw);
            assert!((0.0..=1.0).contains(&calibrated));
            assert!(
                calibrated >= last - 1e-12,
                "raw {raw} -> {calibrated} after {last}"
            );
            last = calibrated;
        }
        assert!(!Gate {
            calibration: [0.5, 0.4, 0.4, 0.4, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5],
            ..Gate::DEFAULT
        }
        .valid());
    }

    #[test]
    fn gate_estimates_are_probabilities_and_follow_the_weight_signs() {
        // A deterministic sweep over the signal space (no extra test dependency).
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let gate = Gate::DEFAULT;
        for _ in 0..5000 {
            let signals = [
                1.0,
                next() * 6.0,
                next() * 3.0,
                next() * 5.0,
                next() * 4.2,
                (next() > 0.5) as u8 as f64,
                next() * 2.0,
            ];
            let p = gate.probability(&signals);
            assert!((0.0..=1.0).contains(&p) && p.is_finite());
            let mut stronger = signals;
            stronger[2] += 0.5;
            assert!(
                gate.probability(&stronger) >= p,
                "a higher score never lowers it"
            );
            let mut crowded = signals;
            crowded[4] += 0.5;
            assert!(
                gate.probability(&crowded) <= p,
                "more rivals never raise it"
            );
        }
    }

    #[test]
    fn a_shown_ghost_remembers_its_estimate_for_the_impression_report() {
        let _gate = EstimateGate::hold();
        let clear = Suggestion {
            command_id: 987_654_321,
            text: Arc::from(&b"git status"[..]),
            catalog_generation: 77,
            context_generation: 5,
            policy_version: POLICY_VERSION,
            score: 9.0,
            gap: 4.0,
            candidates: 2,
            contextual: true,
        };
        assert!(clear.confident(b"git s"));
        let key = ShownKey {
            command_id: 987_654_321,
            catalog_generation: 77,
            context_generation: 5,
            prefix_chars: 5,
        };
        let expected = (clear.show_probability(b"git s") * 1000.0).round() as u16;
        assert_eq!(shown_estimate(&key), Some(expected));
        assert_eq!(
            shown_estimate(&ShownKey {
                prefix_chars: 4,
                ..key
            }),
            None
        );
    }
}
