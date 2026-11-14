//! Background-prepared contextual ranking. Querying performs bounded prefix work
//! only: no discovery, I/O, clocks, learning or model inference on the key path.
use crate::prefix::MaxTree;
use std::{collections::HashMap, sync::Arc};

const CANDIDATE_BUDGET: usize = 64;
const CONTEXT_BUDGET: usize = 4096;
pub const POLICY_VERSION: u64 = 2;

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
}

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
    complexity: u32,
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
                let displayable = displayable(&usage.text);
                let age = now.saturating_sub(usage.last_seen).max(0) as f64;
                let recency = (-age / 86400.0).exp2();
                let provenance = match usage.origin {
                    Origin::Human => 0.0,
                    Origin::Unknown => 0.25,
                    Origin::Automation => 3.0,
                };
                let score = 2.0 * positive(usage.long_count).ln_1p()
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
                    complexity,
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
                        + 2.0 * (evidence.transition as f64).ln_1p());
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
        let mut best: Option<(i64, usize)> = None;
        let mut second = None;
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
        Some(Suggestion {
            command_id: command.command_id,
            text: Arc::clone(&command.text),
            catalog_generation: catalog.generation,
            context_generation: self.context_generation,
            policy_version: POLICY_VERSION,
            score: score as f64 / 1_000_000.0,
        })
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
        }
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
}
