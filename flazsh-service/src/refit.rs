//! Refit of the show gate from replayed history: the self-improving part of the
//! ranker. Replayed suggestions are split by time into three windows: the oldest
//! 60% fit the weights, the next 20% pick the threshold, and the newest 20% decide.
//! The new gate replaces the live one only if it does better on that last window,
//! which neither of the others saw. It must also keep at least as many right ghosts (within
//! one point) as the live gate: utility alone let a fit hide right ghosts for little gain.
//! Reports counts only, never command text.
//!
//! The gate is opt-in. Until `<history>.gate` exists the daemon shows every ghost, and a
//! better fit is written to `<history>.gate.candidate` only (compared with the built-in
//! weights); renaming the candidate to `<history>.gate` turns the gate on. Once on, a
//! better fit replaces it and the previous one is kept as `<history>.gate.prev`.
//! Deleting `<history>.gate` turns it off again at the daemon's next check.
use crate::replay::{evaluate, GateRow, Options};
use flazsh_history::suggest::{Gate, CALIBRATION_POINTS, GATE_SIGNALS, IDENTITY_CALIBRATION};
use std::path::{Path, PathBuf};

/// A wrong ghost costs 3/7 of a right one: the trade-off behind the hand-fitted gate's
/// 0.30 threshold (a calibrated estimate is worth showing from c/(1+c) = 0.30).
const WRONG_COST: f64 = 3.0 / 7.0;
/// The new gate must beat the live one on the newer half of the test window by 1% of the live utility.
const MARGIN: f64 = 0.01;
/// ...and must not keep more than this many points fewer right ghosts than the live one.
const KEPT_RIGHT_BAND: f64 = 1.0;
const MIN_TEST_ROWS: usize = 300;
const MIN_TEST_RIGHT: usize = 30;
/// L2 penalty on every weight but the bias, so rare signals cannot run away.
const RIDGE: f64 = 1.0;

pub fn gate_path(history: &Path) -> PathBuf {
    suffixed(history, ".gate")
}

/// Written at every refit attempt (its time schedules the next) with the summary line.
/// Where a better fit goes while no gate is opted in.
pub fn candidate_path(history: &Path) -> PathBuf {
    suffixed(history, ".gate.candidate")
}

/// Where the live gate's fitted estimates live while no gate is opted in: the built-in
/// weights and threshold with a calibration map fit on the held-out rows. The daemon reads
/// it for its estimates; the show gate stays off (every ghost still shows).
pub fn live_gate_path(history: &Path) -> PathBuf {
    suffixed(history, ".gate.live")
}

pub fn marker_path(history: &Path) -> PathBuf {
    suffixed(history, ".refit")
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

pub fn load_gate(path: &Path) -> Option<Gate> {
    Gate::parse(&std::fs::read_to_string(path).ok()?)
}

/// How a gate does on a window: shown right ghosts minus the cost of shown wrong ones.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Score {
    pub utility: f64,
    pub right: usize,
    pub right_shown: usize,
    pub wrong: usize,
    pub wrong_shown: usize,
}

impl Score {
    pub fn of(gate: &Gate, rows: &[GateRow]) -> Score {
        let mut score = Score::default();
        for row in rows {
            let shown = gate.probability(&row.signals) >= gate.threshold;
            if row.right {
                score.right += 1;
                score.right_shown += usize::from(shown);
            } else {
                score.wrong += 1;
                score.wrong_shown += usize::from(shown);
            }
        }
        score.utility = score.right_shown as f64 - WRONG_COST * score.wrong_shown as f64;
        score
    }

    fn percent(part: usize, whole: usize) -> f64 {
        if whole == 0 {
            0.0
        } else {
            100.0 * part as f64 / whole as f64
        }
    }

    pub fn kept_right(&self) -> f64 {
        Self::percent(self.right_shown, self.right)
    }

    pub fn hidden_wrong(&self) -> f64 {
        Self::percent(self.wrong - self.wrong_shown, self.wrong)
    }
}

#[derive(Debug, Clone)]
pub struct Decision {
    /// Rows in the fit, validate and test windows.
    pub windows: [usize; 3],
    pub live: Score,
    pub fitted: Option<(Gate, Score)>,
    /// The fitted gate's worst |mean estimate − kept-right share| on the test window, over
    /// estimate buckets with 30+ rows, in points; None when nothing was fitted.
    pub worst_bucket_gap: Option<f64>,
    /// The live gate with a calibration map fit on the held-out rows: its weights and
    /// threshold are the live ones, only the map is new. None when nothing was fitted.
    pub live_fitted: Option<Gate>,
    /// That live gate's worst |mean estimate − kept-right share| on the test window, over
    /// estimate buckets with 30+ rows, in points.
    pub live_worst_bucket_gap: Option<f64>,
    pub adopted: bool,
    pub reason: &'static str,
    /// Whether an adopted fit went live (`.gate`) or only became the candidate.
    pub opted_in: bool,
}

impl Decision {
    pub fn summary(&self) -> String {
        let [fit, validate, test] = self.windows;
        let mut line = format!(
            "refit rows={fit}/{validate}/{test} live_utility={:.1} live_kept_right={:.1}% live_hidden_wrong={:.1}%",
            self.live.utility,
            self.live.kept_right(),
            self.live.hidden_wrong()
        );
        if let Some(gap) = self.live_worst_bucket_gap {
            line.push_str(&format!(" live_worst_bucket_gap={gap:.1}%"));
        }
        if let Some((gate, score)) = &self.fitted {
            line.push_str(&format!(
                " new_utility={:.1} new_kept_right={:.1}% new_hidden_wrong={:.1}% new_threshold={:.2}",
                score.utility,
                score.kept_right(),
                score.hidden_wrong(),
                gate.threshold
            ));
            if let Some(gap) = self.worst_bucket_gap {
                line.push_str(&format!(" new_worst_bucket_gap={gap:.1}%"));
            }
        }
        line.push_str(&format!(
            " adopted={} reason={} gate={}",
            if self.adopted { "yes" } else { "no" },
            self.reason,
            if self.opted_in {
                "live"
            } else {
                "off (candidate only)"
            }
        ));
        line
    }
}

/// Fit, choose and decide on rows already in time order. Pure: no I/O.
pub fn decide(rows: &[GateRow], live: &Gate) -> Decision {
    let fit_end = rows.len() * 6 / 10;
    let validate_end = rows.len() * 8 / 10;
    let (fit, rest) = rows.split_at(fit_end);
    let (validate, test) = rest.split_at(validate_end - fit_end);
    // The test window is split in time: the older half fits the calibration maps, the newer
    // half scores them (utility and bucket gaps), so no number reported or compared here was
    // measured on the rows its map was fit on.
    let (calibration_rows, scored) = test.split_at(test.len() / 2);
    let live_score = Score::of(live, scored);
    let mut decision = Decision {
        windows: [fit.len(), validate.len(), test.len()],
        live: live_score,
        fitted: None,
        worst_bucket_gap: None,
        live_fitted: None,
        live_worst_bucket_gap: None,
        adopted: false,
        reason: "too-little-history",
        opted_in: true,
    };
    if test.len() < MIN_TEST_ROWS || live_score.right < MIN_TEST_RIGHT {
        return decision;
    }
    // The maps are fit on the older half of the held-out window: the fit window's top scores
    // overstate the kept-right share, and the share drifts week to week, so recent rows are
    // a better guide than the fit window. The live gate's own map is fit on its own weights,
    // so the live estimates are calibrated even when no candidate is adopted.
    let live_fitted = Gate {
        calibration: fit_calibration(&live.weights, calibration_rows),
        ..*live
    };
    decision.live_fitted = Some(live_fitted);
    decision.live_worst_bucket_gap = worst_bucket_gap(&live_fitted, scored);
    let weights = fit_logistic(fit);
    let calibration = fit_calibration(&weights, calibration_rows);
    let probe = Gate {
        weights,
        calibration,
        threshold: 0.5,
    };
    let candidate = Gate {
        threshold: best_threshold(&probe, validate),
        ..probe
    };
    if !candidate.valid() {
        decision.reason = "fit-out-of-bounds";
        return decision;
    }
    let score = Score::of(&candidate, scored);
    decision.fitted = Some((candidate, score));
    decision.worst_bucket_gap = worst_bucket_gap(&candidate, scored);
    (decision.adopted, decision.reason) = choose(live_score, score);
    decision
}

/// Whether a fit on the test window replaces the live gate, and why. Utility must beat the
/// live one by the margin; a utility gain that shows fewer right ghosts is not enough.
pub fn choose(live: Score, fitted: Score) -> (bool, &'static str) {
    if fitted.utility <= live.utility + MARGIN * live.utility.abs().max(1.0) {
        (false, "not-better-on-test")
    } else if fitted.kept_right() < live.kept_right() - KEPT_RIGHT_BAND {
        (false, "fewer-kept-right")
    } else {
        (true, "better-on-test")
    }
}

/// Replay the newest four weeks and decide. A better fit replaces the live gate when one is
/// opted in, else it becomes the candidate. Records the summary line in the marker either way.
pub fn run(history: &Path, now_unix: i64) -> Result<Decision, Box<dyn std::error::Error>> {
    let identity = crate::replay::build_identity();
    let mut report = evaluate(
        history,
        &Options {
            days: 28,
            samples: 4000,
            prefixes: vec![1, 2, 3, 5, 8],
            features: None,
            gate: false,
            rows: true,
            top_long: None,
            windowed: true,
            cache: identity.as_ref().map(|_| rows_path(history)),
            identity: identity.unwrap_or_default(),
            stable_sample: true,
        },
    )?;
    report.rows.sort_by_key(|row| row.started);
    let path = gate_path(history);
    let opted_in = load_gate(&path);
    let mut decision = decide(&report.rows, &opted_in.unwrap_or(Gate::DEFAULT));
    decision.opted_in = opted_in.is_some();
    let [fit, validate, test] = decision.windows;
    if let (true, Some((gate, score))) = (decision.adopted, &decision.fitted) {
        adopt(
            &if decision.opted_in {
                path
            } else {
                candidate_path(history)
            },
            gate,
            &format!(
                "fitted {now_unix} rows {fit}/{validate}/{test} test_utility {:.1} kept_right {:.1} hidden_wrong {:.1}\n",
                score.utility,
                score.kept_right(),
                score.hidden_wrong()
            ),
        )?;
    }
    // The live gate's own map, refreshed on every refit: its weights and threshold stay,
    // only the map is new. When a gate is opted in that is the live file itself; otherwise a
    // separate file the daemon reads for its estimates, the show gate staying off. Skipped
    // when an adopted candidate took the live gate (it carries its own map).
    if !(decision.adopted && decision.opted_in) {
        if let Some(live_gate) = decision.live_fitted {
            let live_path = if decision.opted_in {
                gate_path(history)
            } else {
                live_gate_path(history)
            };
            let gap = decision
                .live_worst_bucket_gap
                .map_or_else(|| "n/a".to_owned(), |g| format!("{g:.1}%"));
            adopt(
                &live_path,
                &live_gate,
                &format!(
                    "live fitted {now_unix} rows {fit}/{validate}/{test} worst_bucket_gap {gap}\n"
                ),
            )?;
        }
    }
    std::fs::write(
        marker_path(history),
        format!("{now_unix} {}\n", decision.summary()),
    )?;
    Ok(decision)
}

/// Where `run` keeps the gate rows of runs it has replayed.
fn rows_path(history: &Path) -> PathBuf {
    suffixed(&gate_path(history), ".rows")
}

/// Keep the live file as `.prev`, then switch atomically.
fn adopt(path: &Path, gate: &Gate, notes: &str) -> std::io::Result<()> {
    let temporary = suffixed(path, ".tmp");
    std::fs::write(&temporary, gate.render(notes))?;
    if path.exists() {
        std::fs::copy(path, suffixed(path, ".prev"))?;
    }
    std::fs::rename(&temporary, path)
}

/// Ridge logistic regression by Newton's method (IRLS): seven signals, a few
/// thousand rows, converges in a handful of steps.
#[allow(
    clippy::needless_range_loop,
    reason = "matrix algebra reads clearer with indices"
)]
fn fit_logistic(rows: &[GateRow]) -> [f64; GATE_SIGNALS] {
    let mut weights = [0.0; GATE_SIGNALS];
    for _ in 0..50 {
        let mut gradient = [0.0; GATE_SIGNALS];
        let mut hessian = [[0.0; GATE_SIGNALS]; GATE_SIGNALS];
        for row in rows {
            let z: f64 = weights.iter().zip(&row.signals).map(|(w, x)| w * x).sum();
            let p = 1.0 / (1.0 + (-z).exp());
            let residual = f64::from(u8::from(row.right)) - p;
            let curvature = (p * (1.0 - p)).max(1e-9);
            for i in 0..GATE_SIGNALS {
                gradient[i] += residual * row.signals[i];
                for j in 0..GATE_SIGNALS {
                    hessian[i][j] += curvature * row.signals[i] * row.signals[j];
                }
            }
        }
        for i in 0..GATE_SIGNALS {
            let ridge = if i == 0 { 1e-6 } else { RIDGE };
            gradient[i] -= ridge * weights[i];
            hessian[i][i] += ridge;
        }
        let Some(step) = solve(hessian, gradient) else {
            break;
        };
        let mut largest: f64 = 0.0;
        for i in 0..GATE_SIGNALS {
            weights[i] += step[i];
            largest = largest.max(step[i].abs());
        }
        if largest < 1e-8 {
            break;
        }
    }
    weights
}

/// Gaussian elimination with partial pivoting; None for a singular system.
#[allow(
    clippy::needless_range_loop,
    reason = "matrix algebra reads clearer with indices"
)]
fn solve(
    mut matrix: [[f64; GATE_SIGNALS]; GATE_SIGNALS],
    mut vector: [f64; GATE_SIGNALS],
) -> Option<[f64; GATE_SIGNALS]> {
    for column in 0..GATE_SIGNALS {
        let pivot = (column..GATE_SIGNALS)
            .max_by(|&a, &b| matrix[a][column].abs().total_cmp(&matrix[b][column].abs()))?;
        if matrix[pivot][column].abs() < 1e-12 {
            return None;
        }
        matrix.swap(column, pivot);
        vector.swap(column, pivot);
        for row in column + 1..GATE_SIGNALS {
            let factor = matrix[row][column] / matrix[column][column];
            for k in column..GATE_SIGNALS {
                matrix[row][k] -= factor * matrix[column][k];
            }
            vector[row] -= factor * vector[column];
        }
    }
    let mut solution = [0.0; GATE_SIGNALS];
    for row in (0..GATE_SIGNALS).rev() {
        let known: f64 = (row + 1..GATE_SIGNALS)
            .map(|k| matrix[row][k] * solution[k])
            .sum();
        solution[row] = (vector[row] - known) / matrix[row][row];
    }
    solution.iter().all(|x| x.is_finite()).then_some(solution)
}

/// The threshold (0.05 to 0.95) with the best utility on the validate window, over the
/// gate's calibrated estimates; on a tie, the higher one, which shows fewer ghosts.
fn best_threshold(gate: &Gate, rows: &[GateRow]) -> f64 {
    let estimates: Vec<(f64, bool)> = rows
        .iter()
        .map(|row| (gate.probability(&row.signals), row.right))
        .collect();
    let mut best = (f64::NEG_INFINITY, 0.30);
    for step in 5..=95 {
        let threshold = f64::from(step) / 100.0;
        let utility: f64 = estimates
            .iter()
            .filter(|(p, _)| *p >= threshold)
            .map(|(_, right)| if *right { 1.0 } else { -WRONG_COST })
            .sum();
        if utility >= best.0 {
            best = (utility, threshold);
        }
    }
    best.1
}

/// A monotone map from the raw score to the kept-right share, fit on the held-out rows:
/// twenty score bins, pool-adjacent-violators over the non-empty ones, sampled onto the
/// calibration grid. More bins than the ten-percent report buckets, so the map can follow
/// a steep top instead of pooling it flat. Too few rows, or bins that pool into a single
/// flat share, leave the identity map.
fn fit_calibration(weights: &[f64; GATE_SIGNALS], rows: &[GateRow]) -> [f64; CALIBRATION_POINTS] {
    const BINS: usize = 20;
    const MIN_ROWS: usize = 100;
    const MIN_BINS: usize = 2;
    if rows.len() < MIN_ROWS {
        return IDENTITY_CALIBRATION;
    }
    let probe = Gate {
        weights: *weights,
        calibration: IDENTITY_CALIBRATION,
        threshold: 0.5,
    };
    let mut counts = [0usize; BINS];
    let mut rights = [0usize; BINS];
    for row in rows {
        let bin = (probe.probability(&row.signals) * BINS as f64).floor() as usize;
        let bin = bin.min(BINS - 1);
        counts[bin] += 1;
        rights[bin] += usize::from(row.right);
    }
    // Pool adjacent violators: each pool keeps its weighted mean share and the range of
    // bins it spans.
    let mut pools: Vec<(f64, f64, usize, usize)> = Vec::new();
    for bin in 0..BINS {
        if counts[bin] == 0 {
            continue;
        }
        let share = rights[bin] as f64 / counts[bin] as f64;
        pools.push((share, counts[bin] as f64, bin, bin));
        while pools.len() > 1 {
            let (last_share, last_count, first, _) = pools[pools.len() - 2];
            let (share, count, _, last) = pools[pools.len() - 1];
            if last_share <= share {
                break;
            }
            pools.pop();
            pools.pop();
            let merged_count = last_count + count;
            let merged_share = (last_share * last_count + share * count) / merged_count;
            pools.push((merged_share, merged_count, first, last));
        }
    }
    if pools.len() < MIN_BINS {
        return IDENTITY_CALIBRATION;
    }
    // The fitted value of each non-empty bin is the share of the pool that spans it.
    let mut bin_value = [0.0; BINS];
    for (share, _, first, last) in &pools {
        for slot in &mut bin_value[*first..=*last] {
            *slot = *share;
        }
    }
    // Sample the step onto the grid: piecewise linear between the bin centers.
    let centers: Vec<f64> = (0..BINS)
        .filter(|&bin| counts[bin] > 0)
        .map(|bin| (bin as f64 + 0.5) / BINS as f64)
        .collect();
    let values: Vec<f64> = (0..BINS)
        .filter(|&bin| counts[bin] > 0)
        .map(|bin| bin_value[bin])
        .collect();
    let mut map = [0.0; CALIBRATION_POINTS];
    for (point, grid) in map.iter_mut().enumerate() {
        let x = point as f64 / (CALIBRATION_POINTS - 1) as f64;
        *grid = match centers.iter().position(|&center| center > x) {
            None => *values.last().unwrap(),
            Some(0) => values[0],
            Some(i) => {
                let (x0, v0) = (centers[i - 1], values[i - 1]);
                let (x1, v1) = (centers[i], values[i]);
                v0 + (v1 - v0) * (x - x0) / (x1 - x0)
            }
        };
    }
    map
}

/// The worst |mean estimate − kept-right share| over the estimate's ten-percent buckets
/// with 30+ rows, in points; None when no bucket is large enough.
fn worst_bucket_gap(gate: &Gate, rows: &[GateRow]) -> Option<f64> {
    const BUCKETS: usize = 10;
    const MIN_ROWS: usize = 30;
    let mut counts = [0usize; BUCKETS];
    let mut sums = [0.0f64; BUCKETS];
    let mut rights = [0usize; BUCKETS];
    for row in rows {
        let estimate = gate.probability(&row.signals);
        let bucket = (estimate * BUCKETS as f64).floor() as usize;
        let bucket = bucket.min(BUCKETS - 1);
        counts[bucket] += 1;
        sums[bucket] += estimate;
        rights[bucket] += usize::from(row.right);
    }
    let mut worst: Option<f64> = None;
    for bucket in 0..BUCKETS {
        if counts[bucket] < MIN_ROWS {
            continue;
        }
        let mean = sums[bucket] / counts[bucket] as f64;
        let share = rights[bucket] as f64 / counts[bucket] as f64;
        let gap = (mean - share).abs() * 100.0;
        worst = Some(worst.map_or(gap, |w| w.max(gap)));
    }
    worst
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows drawn from a known gate: signals spread over their live ranges, outcomes
    /// sampled from the gate's own estimate (so that gate is calibrated on them).
    fn rows_from(truth: &Gate, count: usize, mut seed: u64) -> Vec<GateRow> {
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        (0..count)
            .map(|index| {
                let signals = [
                    1.0,
                    (1.0 + next() * 30.0).ln(),
                    next() * 2.5,
                    next() * 5.0,
                    (1.0 + next() * 63.0).ln(),
                    f64::from(u8::from(next() > 0.6)),
                    (1.0 + next() * 80.0).ln() / 5.0,
                ];
                let right = next() < truth.probability(&signals);
                GateRow {
                    started: index as i64,
                    signals,
                    right,
                }
            })
            .collect()
    }

    #[test]
    fn the_fit_recovers_the_weights_that_made_the_data() {
        let rows = rows_from(&Gate::DEFAULT, 40_000, 7);
        let weights = fit_logistic(&rows);
        for (fitted, truth) in weights.iter().zip(Gate::DEFAULT.weights) {
            assert!((fitted - truth).abs() < 0.25, "{weights:?}");
        }
    }

    #[test]
    fn on_calibrated_data_the_threshold_lands_where_the_cost_puts_it() {
        let rows = rows_from(&Gate::DEFAULT, 40_000, 11);
        let threshold = best_threshold(&Gate::DEFAULT, &rows);
        assert!((threshold - 0.30).abs() <= 0.06, "{threshold}");
    }

    /// Rows whose top score is overconfident: in the fit window the top rows are right 85%
    /// of the time, in the held-out windows only 40%. The refit keeps the fit window's
    /// belief; only the held-out calibration sees the truth.
    fn overconfident_top_rows(count: usize, mut seed: u64) -> Vec<GateRow> {
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let fit_end = count * 6 / 10;
        (0..count)
            .map(|index| {
                let top_rate = if index < fit_end { 0.85 } else { 0.40 };
                let strong = next() < 0.5;
                let signals = [
                    1.0,
                    (1.0 + next() * 30.0).ln(),
                    if strong {
                        8.0 + next() * 2.0
                    } else {
                        next() * 1.5
                    },
                    next() * 5.0,
                    (1.0 + next() * 63.0).ln(),
                    f64::from(u8::from(next() > 0.6)),
                    (1.0 + next() * 80.0).ln() / 5.0,
                ];
                let right = next() < if strong { top_rate } else { 0.10 };
                GateRow {
                    started: index as i64,
                    signals,
                    right,
                }
            })
            .collect()
    }

    /// The same overconfident top, but concentrated in a narrow band: only a small share of
    /// rows reach it, like the real data where the top estimate bucket is thin.
    fn narrow_overconfident_top_rows(count: usize, mut seed: u64) -> Vec<GateRow> {
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let fit_end = count * 6 / 10;
        (0..count)
            .map(|index| {
                let top_rate = if index < fit_end { 0.85 } else { 0.40 };
                let strong = next() < 0.15;
                let signals = [
                    1.0,
                    (1.0 + next() * 30.0).ln(),
                    if strong {
                        8.0 + next() * 2.0
                    } else {
                        next() * 1.5
                    },
                    next() * 5.0,
                    (1.0 + next() * 63.0).ln(),
                    f64::from(u8::from(next() > 0.6)),
                    (1.0 + next() * 80.0).ln() / 5.0,
                ];
                let right = next() < if strong { top_rate } else { 0.10 };
                GateRow {
                    started: index as i64,
                    signals,
                    right,
                }
            })
            .collect()
    }

    #[test]
    fn calibration_pulls_an_overconfident_top_back_to_the_kept_right_share() {
        let rows = overconfident_top_rows(20_000, 7);
        let decision = decide(&rows, &Gate::DEFAULT);
        assert!(decision.fitted.is_some(), "{}", decision.summary());
        let (gate, _) = decision.fitted.unwrap();
        assert!(
            gate.calibration.windows(2).all(|pair| pair[0] <= pair[1]),
            "{:?}",
            gate.calibration
        );
        let test = &rows[rows.len() * 8 / 10..];
        let scored = &test[test.len() / 2..];
        let raw = Gate {
            calibration: IDENTITY_CALIBRATION,
            ..gate
        };
        let before = worst_bucket_gap(&raw, scored).expect("a bucket with 30+ rows");
        let after = decision.worst_bucket_gap.expect("a bucket with 30+ rows");
        eprintln!("overconfident top: raw worst bucket gap {before:.1}%, calibrated {after:.1}%");
        assert!(
            before > 20.0,
            "the raw fit must be overconfident at the top"
        );
        assert!(after <= 10.0, "{}", decision.summary());
    }

    #[test]
    fn calibration_pulls_a_narrow_overconfident_top_back_to_the_kept_right_share() {
        let rows = narrow_overconfident_top_rows(20_000, 7);
        let decision = decide(&rows, &Gate::DEFAULT);
        assert!(decision.fitted.is_some(), "{}", decision.summary());
        let (gate, _) = decision.fitted.unwrap();
        let test = &rows[rows.len() * 8 / 10..];
        let scored = &test[test.len() / 2..];
        let raw = Gate {
            calibration: IDENTITY_CALIBRATION,
            ..gate
        };
        let before = worst_bucket_gap(&raw, scored).expect("a bucket with 30+ rows");
        let after = decision.worst_bucket_gap.expect("a bucket with 30+ rows");
        eprintln!("narrow overconfident top: raw {before:.1}%, calibrated {after:.1}%");
        assert!(
            before > 20.0,
            "the raw fit must be overconfident at the top"
        );
        assert!(after <= 10.0, "{}", decision.summary());
    }

    /// The map is fit on the older half of the test window and scored on the newer half, so a
    /// share that drifts inside the window shows up as a gap instead of being fit away.
    #[test]
    fn the_reported_gap_is_measured_on_rows_the_map_did_not_see() {
        let mut rows = overconfident_top_rows(20_000, 7);
        let test_start = rows.len() * 8 / 10;
        let half = test_start + (rows.len() - test_start) / 2;
        // Flip the newer half: its strong rows are right 95% of the time, not 40%.
        let mut seed = 99u64;
        for row in &mut rows[half..] {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let draw = (seed >> 11) as f64 / (1u64 << 53) as f64;
            if row.signals[2] >= 8.0 {
                row.right = draw < 0.95;
            }
        }
        let decision = decide(&rows, &Gate::DEFAULT);
        let gap = decision.worst_bucket_gap.expect("a bucket with 30+ rows");
        assert!(
            gap > 20.0,
            "a map fit before the drift must not look calibrated after it: {}",
            decision.summary()
        );
    }

    #[test]
    fn the_live_gate_gains_a_fitted_map_and_keeps_its_weights_and_threshold() {
        let rows = overconfident_top_rows(20_000, 7);
        let live = Gate::DEFAULT; // the identity map, as the live gate has until a refit
        let decision = decide(&rows, &live);
        let live_fitted = decision.live_fitted.expect("a fitted live gate");
        assert_eq!(live_fitted.weights, live.weights, "weights untouched");
        assert_eq!(live_fitted.threshold, live.threshold, "threshold untouched");
        assert_ne!(
            live_fitted.calibration, IDENTITY_CALIBRATION,
            "the map should be fitted, not identity"
        );
        assert!(
            live_fitted
                .calibration
                .windows(2)
                .all(|pair| pair[0] <= pair[1]),
            "the map stays monotone"
        );
    }

    #[test]
    fn a_gate_that_explains_the_history_better_is_adopted() {
        // History where context matters far more, and the score less, than the live gate assumes.
        let truth = Gate {
            weights: [-1.2, 0.5, 0.2, 0.3, -0.6, 2.4, -0.4],
            threshold: 0.30,
            calibration: IDENTITY_CALIBRATION,
        };
        let decision = decide(&rows_from(&truth, 20_000, 3), &Gate::DEFAULT);
        assert!(decision.adopted, "{}", decision.summary());
        let (_, score) = decision.fitted.unwrap();
        assert!(score.utility > decision.live.utility);
    }

    #[test]
    fn the_live_gate_stays_unless_the_new_one_wins_on_unseen_rows() {
        let decision = decide(&rows_from(&Gate::DEFAULT, 20_000, 5), &Gate::DEFAULT);
        if decision.adopted {
            let (_, score) = decision.fitted.unwrap();
            assert!(score.utility > decision.live.utility * (1.0 + MARGIN));
        } else {
            assert_eq!(decision.reason, "not-better-on-test");
        }
        let few = decide(&rows_from(&Gate::DEFAULT, 500, 5), &Gate::DEFAULT);
        assert!(!few.adopted);
        assert_eq!(few.reason, "too-little-history");
    }

    /// A window of 100 right ghosts with `right_shown` of them shown, and `utility` as given.
    fn window(utility: f64, right_shown: usize) -> Score {
        Score {
            utility,
            right: 100,
            right_shown,
            wrong: 100,
            wrong_shown: 0,
        }
    }

    #[test]
    fn a_utility_gain_that_keeps_fewer_right_ghosts_is_not_adopted() {
        let live = window(10.0, 50);
        assert_eq!(choose(live, window(20.0, 40)), (false, "fewer-kept-right"));
        assert_eq!(choose(live, window(20.0, 48)), (false, "fewer-kept-right"));
    }

    #[test]
    fn a_fit_within_the_one_point_band_of_kept_right_is_adopted() {
        let live = window(10.0, 50);
        assert_eq!(choose(live, window(20.0, 49)), (true, "better-on-test"));
        assert_eq!(choose(live, window(20.0, 60)), (true, "better-on-test"));
    }

    #[test]
    fn a_fit_without_the_utility_margin_is_not_adopted_whatever_it_keeps() {
        let live = window(10.0, 50);
        assert_eq!(
            choose(live, window(10.05, 60)),
            (false, "not-better-on-test")
        );
    }

    #[test]
    fn adopting_keeps_the_previous_gate_and_the_file_reads_back() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".tmp")
            .join(format!("refit-adopt-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let history = directory.join("history.db");
        let path = gate_path(&history);
        let first = Gate {
            threshold: 0.35,
            ..Gate::DEFAULT
        };
        adopt(&path, &first, "fitted 1\n").unwrap();
        assert_eq!(load_gate(&path), Some(first));
        adopt(&path, &Gate::DEFAULT, "fitted 2\n").unwrap();
        assert_eq!(load_gate(&path), Some(Gate::DEFAULT));
        assert_eq!(load_gate(&suffixed(&path, ".prev")), Some(first));
        std::fs::remove_dir_all(directory).unwrap();
    }
}
