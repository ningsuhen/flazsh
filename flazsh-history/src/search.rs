//! Immutable, daemon-shared snapshots. No I/O and no per-shell command copies.
use crate::prefix::MaxTree;
use crate::Command;
use std::sync::Arc;

const SCAN_BUDGET: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Directory {
    pub path: Vec<u8>,
    pub visits: u64,
    pub last_seen: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cursor {
    pub phase: u8,
    pub offset: usize,
}

#[derive(Debug)]
pub struct Page {
    pub generation: u64,
    pub commands: Vec<Arc<[u8]>>,
    /// None means exhausted. Empty pages with a cursor mean continue scanning.
    pub next: Option<Cursor>,
}

#[derive(Debug, Clone)]
struct Entry {
    id: i64,
    text: Arc<[u8]>,
    last_seen: i64,
    mask: [u64; 4],
}

/// Lexically ordered dictionary, recency order, and range-maximum tree. Store one
/// Arc<Index> per generation; search sessions retain their original Arc for paging.
pub struct Index {
    generation: u64,
    commands: Vec<Entry>,
    recent: Vec<usize>,
    ranked: MaxTree<(i64, i64)>,
}

impl Index {
    pub fn new(generation: u64, commands: Vec<Command>) -> Self {
        let commands: Vec<_> = commands
            .into_iter()
            .map(|command| Entry {
                id: command.id,
                mask: mask(&command.text),
                text: Arc::from(command.text),
                last_seen: command.last_seen,
            })
            .collect();
        Self::from_entries(generation, commands)
    }

    /// The same dictionary over corpus usage, sharing each command's text with
    /// the suggestion catalog instead of holding a second copy.
    pub fn from_usage(generation: u64, usage: &[crate::suggest::Usage]) -> Self {
        let commands = usage
            .iter()
            .map(|usage| Entry {
                id: usage.command_id,
                mask: mask(&usage.text),
                text: Arc::clone(&usage.text),
                last_seen: usage.last_seen,
            })
            .collect();
        Self::from_entries(generation, commands)
    }

    fn from_entries(generation: u64, mut commands: Vec<Entry>) -> Self {
        commands.sort_unstable_by(|a, b| {
            a.text
                .cmp(&b.text)
                .then_with(|| b.last_seen.cmp(&a.last_seen))
                .then_with(|| b.id.cmp(&a.id))
        });
        commands.dedup_by(|a, b| a.text == b.text);
        let mut recent: Vec<_> = (0..commands.len()).collect();
        recent.sort_unstable_by_key(|&i| {
            (
                std::cmp::Reverse(commands[i].last_seen),
                std::cmp::Reverse(commands[i].id),
            )
        });
        let ranked = MaxTree::new(
            commands
                .iter()
                .map(|entry| (entry.last_seen, entry.id))
                .collect(),
        );
        Self {
            generation,
            commands,
            recent,
            ranked,
        }
    }

    /// Build off the interactive path. Text allocations remain shared with old
    /// frozen generations; only metadata/ranking arrays are rebuilt.
    pub fn updated(&self, generation: u64, changes: &[Command]) -> Self {
        let mut entries = self.commands.clone();
        for command in changes {
            let index = self
                .commands
                .partition_point(|entry| entry.text.as_ref() < command.text.as_slice());
            if index < self.commands.len()
                && self.commands[index].text.as_ref() == command.text.as_slice()
            {
                entries[index].last_seen = entries[index].last_seen.max(command.last_seen);
            } else {
                entries.push(Entry {
                    id: command.id,
                    text: Arc::from(command.text.clone()),
                    last_seen: command.last_seen,
                    mask: mask(&command.text),
                });
            }
        }
        Self::from_entries(generation, entries)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// O(log N) lookup of the most recently used matching prefix, even when many
    /// commands share a prefix. The reply borrows shared command storage via Arc.
    pub fn suggest(&self, prefix: &[u8]) -> Option<Arc<[u8]>> {
        if prefix.is_empty() {
            return None;
        }
        let left = self
            .commands
            .partition_point(|entry| entry.text.as_ref() < prefix);
        let right =
            left + self.commands[left..].partition_point(|entry| entry.text.starts_with(prefix));
        self.ranked
            .best(left, right)
            .map(|i| Arc::clone(&self.commands[i].text))
    }

    /// Prefix matches precede subsequences; each phase is ordered by recency.
    /// Every call scans at most 8192 entries and returns at most 20 rows. Continue
    /// using the cursor even when a budget-limited page happens to be empty.
    pub fn search(&self, query: &[u8], mut cursor: Cursor, limit: usize) -> Page {
        let mut commands = Vec::new();
        if cursor.phase > 1 || limit == 0 {
            return Page {
                generation: self.generation,
                commands,
                next: None,
            };
        }
        let limit = limit.min(20);
        let wanted = mask(query);
        let mut scanned = 0;
        while cursor.phase <= 1 && scanned < SCAN_BUDGET && commands.len() < limit {
            if cursor.offset >= self.recent.len() {
                cursor.phase += 1;
                cursor.offset = 0;
                continue;
            }
            let entry = &self.commands[self.recent[cursor.offset]];
            cursor.offset += 1;
            scanned += 1;
            let prefix = entry.text.starts_with(query);
            let matches = if cursor.phase == 0 {
                prefix
            } else {
                !prefix
                    && wanted
                        .iter()
                        .zip(entry.mask)
                        .all(|(wanted, available)| wanted & available == *wanted)
                    && subsequence(query, &entry.text)
            };
            if matches {
                commands.push(Arc::clone(&entry.text));
            }
        }
        // Normalize exhausted phases, avoiding an extra empty terminal request.
        while cursor.phase <= 1 && cursor.offset >= self.recent.len() {
            cursor.phase += 1;
            cursor.offset = 0;
        }
        Page {
            generation: self.generation,
            commands,
            next: (cursor.phase <= 1).then_some(cursor),
        }
    }
}

/// The best-ranked directory matching `query` that `exists` accepts: a removed worktree or
/// a path imported from another host is skipped for the next match, not returned to fail `cd`.
pub fn jump<'a>(
    directories: &'a [Directory],
    query: &[u8],
    now: i64,
    exists: impl Fn(&[u8]) -> bool,
) -> Option<&'a [u8]> {
    let mut candidates: Vec<_> = directories
        .iter()
        .filter(|directory| subsequence(query, &directory.path))
        .map(|directory| {
            let age = now.saturating_sub(directory.last_seen).max(0);
            // Frecency with broad age buckets; stable tie-break by last visit and path.
            let multiplier = if age < 3600 {
                4
            } else if age < 86400 {
                2
            } else {
                1
            };
            (
                directory.visits.saturating_mul(multiplier),
                directory.last_seen,
                directory.path.as_slice(),
            )
        })
        .collect();
    candidates.sort_unstable_by(|left, right| right.cmp(left));
    candidates
        .into_iter()
        .map(|(_, _, path)| path)
        .find(|path| exists(path))
}

fn mask(bytes: &[u8]) -> [u64; 4] {
    let mut mask = [0; 4];
    for &byte in bytes {
        mask[byte as usize / 64] |= 1 << (byte % 64);
    }
    mask
}

fn subsequence(query: &[u8], text: &[u8]) -> bool {
    let mut position = 0;
    for &byte in text {
        if position < query.len() && query[position] == byte {
            position += 1;
        }
    }
    position == query.len()
}

#[cfg(test)]
mod tests {
    use super::{jump, Directory};

    #[test]
    fn jump_skips_missing_directories_for_the_next_match() {
        let directory = |path: &[u8], visits| Directory {
            path: path.to_vec(),
            visits,
            last_seen: 0,
        };
        let directories = [
            directory(b"/w/gonedir-xyz", 2),
            directory(b"/w/keepdir-xyz", 1),
        ];
        let all = |_: &[u8]| true;
        assert_eq!(
            jump(&directories, b"xyz", 0, all),
            Some(&b"/w/gonedir-xyz"[..])
        );
        let kept = |path: &[u8]| path != b"/w/gonedir-xyz";
        assert_eq!(
            jump(&directories, b"xyz", 0, kept),
            Some(&b"/w/keepdir-xyz"[..])
        );
        assert_eq!(jump(&directories, b"xyz", 0, |_| false), None);
    }
}
