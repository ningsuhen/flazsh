//! Correction pairs: a failed command that the same session re-ran, fixed, on its next line.
//! Pure functions over borrowed runs; the daemon feeds them history it already holds.
use std::collections::HashMap;

/// Longest gap between a failure finishing and its fix starting, in epoch milliseconds.
const WINDOW_MS: i64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run<'a> {
    pub session: &'a [u8],
    pub started: i64,
    pub finished: i64,
    pub cwd: &'a [u8],
    pub text: &'a [u8],
    pub exit_status: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    pub failed: Vec<u8>,
    pub fixed: Vec<u8>,
    pub count: u32,
    pub last_seen: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplayReport {
    pub eligible_failures: u64,
    pub with_candidate: u64,
    pub top1_hit: u64,
    pub top3_hit: u64,
}

/// Exit 0 is success; 130 (Ctrl-C) and signal exits (129+) are never a typo to correct.
fn is_failure(exit_status: i32) -> bool {
    exit_status != 0 && exit_status <= 128
}

fn is_fix_within_window(failed: &Run<'_>, fixed: &Run<'_>) -> bool {
    fixed.exit_status == 0 && fixed.started - failed.finished <= WINDOW_MS
}

fn tokens(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split(|byte| byte.is_ascii_whitespace())
        .filter(|token| !token.is_empty())
}

fn similar(failed: &[u8], fixed: &[u8]) -> bool {
    if osa_distance(failed, fixed, (failed.len() / 5).max(2)).is_some() {
        return true;
    }
    let (before, after): (Vec<&[u8]>, Vec<&[u8]>) =
        (tokens(failed).collect(), tokens(fixed).collect());
    if before.len() != after.len() {
        return false;
    }
    let mut changed = before.iter().zip(&after).filter(|(a, b)| a != b);
    match (changed.next(), changed.next()) {
        (Some((a, b)), None) => osa_distance(a, b, 2).is_some(),
        _ => false,
    }
}

/// Index of each run's next run in the same session (`None` when there is none).
fn successors(runs: &[Run<'_>]) -> Vec<Option<usize>> {
    let mut next = vec![None; runs.len()];
    let mut last: HashMap<&[u8], usize> = HashMap::new();
    for (j, run) in runs.iter().enumerate() {
        if let Some(i) = last.insert(run.session, j) {
            next[i] = Some(j);
        }
    }
    next
}

/// Optimal-string-alignment distance (Damerau-Levenshtein with adjacent transposition).
/// Returns `None` as soon as the distance is known to exceed `limit`.
pub fn osa_distance(a: &[u8], b: &[u8], limit: usize) -> Option<usize> {
    let (n, m) = (a.len(), b.len());
    if n.abs_diff(m) > limit {
        return None;
    }
    if n == 0 {
        return Some(m);
    }
    // Rows i-2, i-1 and i; each row's minimum is at least the smaller of the two rows before it.
    let mut two_back = vec![0; m + 1];
    let mut one_back: Vec<usize> = (0..=m).collect();
    let mut row = vec![0; m + 1];
    let mut one_back_min = 0;
    for i in 1..=n {
        row[0] = i;
        let mut row_min = i;
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (one_back[j] + 1)
                .min(row[j - 1] + 1)
                .min(one_back[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(two_back[j - 2] + 1);
            }
            row[j] = best;
            row_min = row_min.min(best);
        }
        if row_min > limit && one_back_min > limit {
            return None;
        }
        one_back_min = row_min;
        std::mem::swap(&mut two_back, &mut one_back);
        std::mem::swap(&mut one_back, &mut row);
    }
    (one_back[m] <= limit).then_some(one_back[m])
}

/// Correction pairs from runs in start order, merged and sorted by count, then recency.
pub fn correction_pairs(runs: &[Run<'_>]) -> Vec<Pair> {
    let next = successors(runs);
    let mut pairs: Vec<Pair> = Vec::new();
    let mut index: HashMap<(&[u8], &[u8]), usize> = HashMap::new();
    for (i, failed) in runs.iter().enumerate() {
        let Some(j) = next[i] else { continue };
        let fixed = &runs[j];
        if !is_failure(failed.exit_status)
            || !is_fix_within_window(failed, fixed)
            || failed.text == fixed.text
            || !similar(failed.text, fixed.text)
        {
            continue;
        }
        match index.get(&(failed.text, fixed.text)) {
            Some(&k) => {
                let pair = &mut pairs[k];
                pair.count += 1;
                pair.last_seen = pair.last_seen.max(fixed.started);
            }
            None => {
                index.insert((failed.text, fixed.text), pairs.len());
                pairs.push(Pair {
                    failed: failed.text.to_vec(),
                    fixed: fixed.text.to_vec(),
                    count: 1,
                    last_seen: fixed.started,
                });
            }
        }
    }
    pairs.sort_by(|a, b| b.count.cmp(&a.count).then(b.last_seen.cmp(&a.last_seen)));
    pairs
}

/// Offline replay: each eligible failure is offered history strictly before it, and scored
/// against the text the same session ran next.
pub fn replay(
    runs: &[Run<'_>],
    mut suggest: impl FnMut(&[Run<'_>], &Run<'_>) -> Vec<Vec<u8>>,
) -> ReplayReport {
    let next = successors(runs);
    let mut report = ReplayReport::default();
    for (i, failed) in runs.iter().enumerate() {
        let Some(j) = next[i] else { continue };
        if !is_failure(failed.exit_status) || !is_fix_within_window(failed, &runs[j]) {
            continue;
        }
        report.eligible_failures += 1;
        let candidates = suggest(&runs[..i], failed);
        if candidates.is_empty() {
            continue;
        }
        report.with_candidate += 1;
        let fixed = runs[j].text;
        if candidates.first().is_some_and(|c| c.as_slice() == fixed) {
            report.top1_hit += 1;
        }
        if candidates.iter().take(3).any(|c| c.as_slice() == fixed) {
            report.top3_hit += 1;
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run<'a>(
        session: &'a [u8],
        started: i64,
        finished: i64,
        text: &'a [u8],
        exit_status: i32,
    ) -> Run<'a> {
        Run {
            session,
            started,
            finished,
            cwd: b"/work",
            text,
            exit_status,
        }
    }

    /// A failure at t=0..1000 and its fix starting `gap` ms after it finished.
    fn failure_then_fix<'a>(
        fixed_session: &'a [u8],
        failed: &'a [u8],
        fixed: &'a [u8],
        fix_exit: i32,
        failure_exit: i32,
        gap: i64,
    ) -> Vec<Run<'a>> {
        vec![
            run(b"s", 0, 1000, failed, failure_exit),
            run(fixed_session, 1000 + gap, 1500 + gap, fixed, fix_exit),
        ]
    }

    fn pairs_of(runs: &[Run<'_>]) -> Vec<(Vec<u8>, Vec<u8>)> {
        correction_pairs(runs)
            .into_iter()
            .map(|p| (p.failed, p.fixed))
            .collect()
    }

    fn pair(failed: &str, fixed: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
        vec![(failed.as_bytes().to_vec(), fixed.as_bytes().to_vec())]
    }

    #[test]
    fn typo_fixed_within_window_is_a_pair() {
        let runs = failure_then_fix(b"s", b"gti status", b"git status", 0, 127, 3000);
        assert_eq!(pairs_of(&runs), pair("gti status", "git status"));
    }

    #[test]
    fn fix_after_the_window_is_not_a_pair() {
        let runs = failure_then_fix(b"s", b"gti status", b"git status", 0, 127, 61_000);
        assert!(pairs_of(&runs).is_empty());
    }

    #[test]
    fn fix_in_another_session_is_not_a_pair() {
        let runs = failure_then_fix(b"other", b"gti status", b"git status", 0, 127, 3000);
        assert!(pairs_of(&runs).is_empty());
    }

    #[test]
    fn failing_fix_is_not_a_pair() {
        let runs = failure_then_fix(b"s", b"gti status", b"git status", 1, 127, 3000);
        assert!(pairs_of(&runs).is_empty());
    }

    #[test]
    fn interrupt_and_signal_exits_are_not_failures() {
        for exit in [130, 141] {
            let runs = failure_then_fix(b"s", b"gti status", b"git status", 0, exit, 3000);
            assert!(pairs_of(&runs).is_empty(), "exit {exit}");
        }
    }

    #[test]
    fn transposition_is_one_edit() {
        let runs = failure_then_fix(b"s", b"cargo biuld", b"cargo build", 0, 101, 3000);
        assert_eq!(pairs_of(&runs), pair("cargo biuld", "cargo build"));
    }

    #[test]
    fn one_changed_token_is_a_pair() {
        let runs = failure_then_fix(b"s", b"git checkout mian", b"git checkout main", 0, 1, 3000);
        assert_eq!(
            pairs_of(&runs),
            pair("git checkout mian", "git checkout main")
        );
    }

    #[test]
    fn unrelated_commands_are_not_a_pair() {
        let runs = failure_then_fix(b"s", b"ls", b"cd src", 0, 2, 3000);
        assert!(pairs_of(&runs).is_empty());
    }

    #[test]
    fn identical_pairs_merge_and_keep_latest_fix() {
        let runs = [
            run(b"s", 0, 1000, b"gti status", 127),
            run(b"s", 4000, 4500, b"git status", 0),
            run(b"s", 10_000, 11_000, b"gti status", 127),
            run(b"s", 14_000, 14_500, b"git status", 0),
        ];
        let pairs = correction_pairs(&runs);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].count, 2);
        assert_eq!(pairs[0].last_seen, 14_000);
    }

    #[test]
    fn osa_distance_counts_transposition_once() {
        assert_eq!(osa_distance(b"ab", b"ba", 3), Some(1));
    }

    #[test]
    fn osa_distance_matches_levenshtein_for_kitten() {
        assert_eq!(osa_distance(b"kitten", b"sitting", 3), Some(3));
    }

    #[test]
    fn osa_distance_stops_past_the_limit() {
        assert_eq!(osa_distance(b"kitten", b"sitting", 2), None);
        assert_eq!(osa_distance(b"abcdef", b"uvwxyz", 2), None);
        assert_eq!(osa_distance(b"a", b"abcd", 2), None);
    }

    #[test]
    fn replay_scores_the_second_fix_as_top1() {
        let runs = [
            run(b"s", 0, 1000, b"gti status", 127),
            run(b"s", 4000, 4500, b"git status", 0),
            run(b"s", 10_000, 11_000, b"gti status", 127),
            run(b"s", 14_000, 14_500, b"git status", 0),
        ];
        let report = replay(&runs, |history, failure| {
            correction_pairs(history)
                .into_iter()
                .filter(|p| p.failed == failure.text)
                .map(|p| p.fixed)
                .collect()
        });
        assert_eq!(
            report,
            ReplayReport {
                eligible_failures: 2,
                with_candidate: 1,
                top1_hit: 1,
                top3_hit: 1,
            }
        );
    }
}
