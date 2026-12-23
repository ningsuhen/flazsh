//! The dashboard model: what `flazsh-ctl dashboard` renders. Built from snapshots.
//! The renderer consumes this JSON shape and nothing else.
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::history::{HistoryAgg, ProgramDay};
use crate::model::{Histogram, Snapshot};

/// Persistent utility counters: all-time totals from a table, not reset at boot. Their
/// deltas run across boots; the first snapshot in range is only the baseline.
pub const ELIGIBLE: &str = "eligible_commands";
/// Counter: suggestion episodes shown to the user.
pub const SHOWN: &str = "shown_episodes";
/// Counter: accepted suggestions that were then executed.
pub const USEFUL: &str = "useful_executed_accepts";
/// Counter: estimated keystrokes saved by accepted suggestions.
pub const SAVED_KEYS: &str = "estimated_saved_keys";
/// Counter: typo corrections applied.
pub const CORRECTIONS: &str = "correction_actions";
/// Counter: suggestion episodes cancelled before completing.
pub const CANCELLED: &str = "cancelled_episodes";
/// Per-boot counters: they start at zero at each daemon start.
pub const PROMPTS: &str = "context_preps";
/// Counter: total worker time spent on git jobs (microseconds).
pub const GIT_JOB_US: &str = "git_job_us";
/// Counter: native watch stream starts.
pub const WATCH_RESTARTS: &str = "watch_stream_restarts";
/// Gauge: the day's maximum is kept, never a delta.
pub const FOOTPRINT_KB: &str = "footprint_kb";
/// Histogram names.
pub const H_CONTEXT: &str = "context_prep";
/// Histogram: context refresh latency.
pub const H_REFRESH: &str = "refresh";
/// Histogram: git job latency.
pub const H_GIT: &str = "git_job";

const DAY_S: i64 = 86_400;
const WEEK_DAYS: i64 = 7;
/// Areas below this many seconds a week are dropped.
const MIN_IMPACT_S: f64 = 5.0;
const PROMPT_BUDGET_MS: f64 = 50.0;
const TOP_N: usize = 3;

/// Counter values, or deltas of them. A `Counts` holds either the per-boot fields or the
/// persistent utility fields, never both: the other fields stay zero.
#[derive(Debug, Clone, Copy, Default)]
struct Counts {
    eligible: u64,
    shown: u64,
    useful: u64,
    saved_keys: u64,
    corrections: u64,
    cancelled: u64,
    prompts: u64,
    git_us: u64,
    watch_restarts: u64,
}

impl Counts {
    /// The persistent utility counters at one snapshot.
    fn utility(snap: &Snapshot) -> Self {
        let get = |name: &str| snap.counter(name).unwrap_or(0);
        Self {
            eligible: get(ELIGIBLE),
            shown: get(SHOWN),
            useful: get(USEFUL),
            saved_keys: get(SAVED_KEYS),
            corrections: get(CORRECTIONS),
            cancelled: get(CANCELLED),
            ..Self::default()
        }
    }

    /// The per-boot counters at one snapshot.
    fn boot(snap: &Snapshot) -> Self {
        let get = |name: &str| snap.counter(name).unwrap_or(0);
        Self {
            prompts: get(PROMPTS),
            git_us: get(GIT_JOB_US),
            watch_restarts: get(WATCH_RESTARTS),
            ..Self::default()
        }
    }

    /// Per-boot delta: `self - earlier` inside one boot; a drop is a reset, so `None`.
    fn boot_since(&self, earlier: &Counts) -> Option<Self> {
        Some(Self {
            prompts: self.prompts.checked_sub(earlier.prompts)?,
            git_us: self.git_us.checked_sub(earlier.git_us)?,
            watch_restarts: self.watch_restarts.checked_sub(earlier.watch_restarts)?,
            ..Self::default()
        })
    }

    /// Utility delta across boots: `self - earlier`; a drop is a reset, so `None`.
    fn utility_since(&self, earlier: &Counts) -> Option<Self> {
        Some(Self {
            eligible: self.eligible.checked_sub(earlier.eligible)?,
            shown: self.shown.checked_sub(earlier.shown)?,
            useful: self.useful.checked_sub(earlier.useful)?,
            saved_keys: self.saved_keys.checked_sub(earlier.saved_keys)?,
            corrections: self.corrections.checked_sub(earlier.corrections)?,
            cancelled: self.cancelled.checked_sub(earlier.cancelled)?,
            ..Self::default()
        })
    }

    /// Saturating: a corrupted counter must not panic the dashboard.
    fn add(&mut self, other: &Counts) {
        self.eligible = self.eligible.saturating_add(other.eligible);
        self.shown = self.shown.saturating_add(other.shown);
        self.useful = self.useful.saturating_add(other.useful);
        self.saved_keys = self.saved_keys.saturating_add(other.saved_keys);
        self.corrections = self.corrections.saturating_add(other.corrections);
        self.cancelled = self.cancelled.saturating_add(other.cancelled);
        self.prompts = self.prompts.saturating_add(other.prompts);
        self.git_us = self.git_us.saturating_add(other.git_us);
        self.watch_restarts = self.watch_restarts.saturating_add(other.watch_restarts);
    }
}

fn hist(snap: &Snapshot, name: &str) -> Histogram {
    snap.histogram(name).copied().unwrap_or_default()
}

/// What one interval (or one first-of-boot snapshot) adds.
#[derive(Debug, Clone, Copy, Default)]
struct Flow {
    counts: Counts,
    context: Histogram,
    refresh: Histogram,
    git: Histogram,
}

impl Flow {
    /// The first snapshot of a boot: per-boot counters started at zero, so it is its own
    /// delta. Utility counters are handled across boots by the caller.
    fn first(snap: &Snapshot) -> Self {
        Self {
            counts: Counts::boot(snap),
            context: hist(snap, H_CONTEXT),
            refresh: hist(snap, H_REFRESH),
            git: hist(snap, H_GIT),
        }
    }

    /// The per-boot delta from `earlier` inside the same boot; `None` on any reset.
    /// `hist_base` is the last snapshot of this boot that carried histograms; with none, the
    /// histograms started at zero at boot and the snapshot is its own delta.
    fn since(snap: &Snapshot, earlier: &Snapshot, hist_base: Option<&Snapshot>) -> Option<Self> {
        let counts = Counts::boot(snap).boot_since(&Counts::boot(earlier))?;
        // A snapshot without histograms (the live reading) adds no latency samples for its
        // interval: that is no delta, not a reset.
        let (context, refresh, git) = if snap.histograms.is_empty() {
            Default::default()
        } else {
            let delta = |name| match hist_base {
                Some(base) => hist(snap, name).delta(&hist(base, name)),
                None => Some(hist(snap, name)),
            };
            (delta(H_CONTEXT)?, delta(H_REFRESH)?, delta(H_GIT)?)
        };
        Some(Self {
            counts,
            context,
            refresh,
            git,
        })
    }

    fn add(&mut self, other: &Flow) {
        self.counts.add(&other.counts);
        self.context.merge(&other.context);
        self.refresh.merge(&other.refresh);
        self.git.merge(&other.git);
    }
}

/// Everything aggregated over a set of days. A per-day `Agg` has `days == 1`.
#[derive(Debug, Clone, Default)]
struct Agg {
    days: u64,
    commands: u64,
    failures: u64,
    not_found: u64,
    restarts: u64,
    /// Daily maxima summed; divided by `footprint_days` for the average.
    footprint_kb_max: u64,
    footprint_days: u64,
    flow: Flow,
}

impl Agg {
    /// Saturating: window sums of corrupted per-day values must not panic.
    fn add(&mut self, other: &Agg) {
        self.days = self.days.saturating_add(other.days);
        self.commands = self.commands.saturating_add(other.commands);
        self.failures = self.failures.saturating_add(other.failures);
        self.not_found = self.not_found.saturating_add(other.not_found);
        self.restarts = self.restarts.saturating_add(other.restarts);
        self.footprint_kb_max = self.footprint_kb_max.saturating_add(other.footprint_kb_max);
        self.footprint_days = self.footprint_days.saturating_add(other.footprint_days);
        self.flow.add(&other.flow);
    }
}

fn new_day() -> Agg {
    Agg {
        days: 1,
        ..Agg::default()
    }
}

/// `YYYY-MM-DD` for a day index (days since 1970-01-01), proleptic Gregorian.
fn civil(day: i64) -> String {
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

fn ratio(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| part as f64 * 100.0 / whole as f64)
}

fn per_day(total: f64, agg: &Agg) -> Option<f64> {
    (agg.days > 0).then(|| total / agg.days as f64)
}

type Measure = fn(&Agg) -> Option<f64>;

fn kpi_accept(agg: &Agg) -> Option<f64> {
    ratio(agg.flow.counts.useful, agg.flow.counts.shown)
}
fn kpi_keys_saved(agg: &Agg) -> Option<f64> {
    (agg.commands > 0).then(|| agg.flow.counts.saved_keys as f64 * 100.0 / agg.commands as f64)
}
fn kpi_corrections(agg: &Agg) -> Option<f64> {
    ratio(agg.flow.counts.corrections, agg.flow.counts.shown)
}
fn kpi_prompt_p95(agg: &Agg) -> Option<f64> {
    agg.flow
        .context
        .quantile_us(0.95)
        .map(|us| us as f64 / 1000.0)
}
fn kpi_git_time(agg: &Agg) -> Option<f64> {
    per_day(agg.flow.counts.git_us as f64 / 1e6, agg)
}
fn kpi_failure_rate(agg: &Agg) -> Option<f64> {
    ratio(agg.failures, agg.commands)
}
fn kpi_watch_restarts(agg: &Agg) -> Option<f64> {
    per_day(agg.flow.counts.watch_restarts as f64, agg)
}
fn kpi_memory(agg: &Agg) -> Option<f64> {
    (agg.footprint_days > 0)
        .then(|| agg.footprint_kb_max as f64 / agg.footprint_days as f64 / 1024.0)
}

/// id, label, icon, unit, good, measure: the order is the dashboard's order.
const KPIS: [(&str, &str, &str, &str, Good, Measure); 8] = [
    (
        "accept_rate",
        "Useful accepts",
        "sparkles",
        "%",
        Good::Up,
        kpi_accept,
    ),
    (
        "keys_saved",
        "Keys saved",
        "keyboard",
        "/100 cmds",
        Good::Up,
        kpi_keys_saved,
    ),
    (
        "correction_rate",
        "Corrections",
        "undo-2",
        "%",
        Good::Down,
        kpi_corrections,
    ),
    (
        "prompt_p95",
        "Context p95",
        "gauge",
        "ms",
        Good::Down,
        kpi_prompt_p95,
    ),
    (
        "git_time",
        "Git time",
        "git-branch",
        "s/day",
        Good::Down,
        kpi_git_time,
    ),
    (
        "failure_rate",
        "Failed commands",
        "circle-x",
        "%",
        Good::Down,
        kpi_failure_rate,
    ),
    (
        "watch_restarts",
        "Watch restarts",
        "eye",
        "/day",
        Good::Down,
        kpi_watch_restarts,
    ),
    (
        "footprint",
        "Memory",
        "memory-stick",
        "MB",
        Good::Down,
        kpi_memory,
    ),
];

/// Sum of one field over the programs in `rows`, with the top names for evidence.
fn program_sums(rows: &[&ProgramDay], field: fn(&ProgramDay) -> u64) -> (u64, String) {
    let mut by_name: BTreeMap<&str, u64> = BTreeMap::new();
    for row in rows {
        *by_name.entry(row.program.as_str()).or_default() += field(row);
    }
    let total = by_name.values().sum();
    // Unnamed programs count toward the total but are no actionable example.
    let mut top: Vec<(&str, u64)> = by_name
        .into_iter()
        .filter(|(name, n)| *n > 0 && *name != crate::history::UNKNOWN)
        .collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let names = top
        .iter()
        .take(TOP_N)
        .map(|(name, n)| format!("`{name}` {n}×"))
        .collect::<Vec<_>>()
        .join(", ");
    (total, names)
}

fn trend(current: f64, previous: f64) -> Option<f64> {
    (previous > 0.0).then(|| current / previous - 1.0)
}

/// " (`a` 3×, …)" for the named top programs, or "" when none is named (all masked).
fn top_clause(names: &str) -> String {
    if names.is_empty() {
        String::new()
    } else {
        format!(" ({names})")
    }
}

/// Build the dashboard. `now_ms` picks "today" and the 7-day windows; `utc_offset_s` sets
/// the local day boundary used for every per-day row.
pub fn build(
    snapshots: &[Snapshot],
    history: &HistoryAgg,
    now_ms: i64,
    utc_offset_s: i32,
    host_label: &str,
) -> Dashboard {
    let day_of = |unix_s: i64| (unix_s + i64::from(utc_offset_s)).div_euclid(DAY_S);
    let mut by_day: BTreeMap<i64, Agg> = BTreeMap::new();
    let mut boots: BTreeSet<i64> = BTreeSet::new();
    let mut releases = Vec::new();

    let mut sorted: Vec<&Snapshot> = snapshots.iter().collect();
    sorted.sort_by_key(|snap| snap.at_ms);
    let mut last: Option<&Snapshot> = None;
    // The last snapshot that carried the utility counters: one without them (the daemon
    // could not read the table in time) must not read as zeros and inflate the next delta.
    let mut last_utility: Option<&Snapshot> = None;
    let mut last_build: Option<&str> = None;
    // The last snapshot that carried histograms: the baseline for latency deltas.
    let mut last_hist: Option<&Snapshot> = None;
    for snap in sorted {
        let day = day_of(snap.at_ms.div_euclid(1000));
        let agg = by_day.entry(day).or_insert_with(new_day);
        let same_boot = last.filter(|prior| prior.boot_ms == snap.boot_ms);
        let hist_base = last_hist.filter(|prior| prior.boot_ms == snap.boot_ms);
        let flow = match same_boot {
            None => Some(Flow::first(snap)),
            Some(prior) => Flow::since(snap, prior, hist_base),
        };
        if !snap.histograms.is_empty() {
            last_hist = Some(snap);
        }
        if let Some(flow) = flow {
            agg.flow.add(&flow);
        }
        // Utility counters persist across boots: the delta runs from the previous snapshot
        // whatever its boot. The first snapshot in range is the baseline.
        if snap.counter(ELIGIBLE).is_some() {
            if let Some(prior) = last_utility {
                if let Some(delta) = Counts::utility(snap).utility_since(&Counts::utility(prior)) {
                    agg.flow.counts.add(&delta);
                }
            }
            last_utility = Some(snap);
        }
        if let Some(kb) = snap.counter(FOOTPRINT_KB) {
            agg.footprint_kb_max = agg.footprint_kb_max.max(kb);
            agg.footprint_days = 1;
        }
        boots.insert(snap.boot_ms);
        // A live reading carries no real build: it never marks a release, nor resets one.
        if snap.build != crate::model::LIVE_BUILD {
            if last_build.is_some_and(|build| build != snap.build) {
                releases.push(Release {
                    at_ms: snap.at_ms,
                    build: snap.build.clone(),
                });
            }
            last_build = Some(snap.build.as_str());
        }
        last = Some(snap);
    }
    for boot in boots {
        by_day
            .entry(day_of(boot.div_euclid(1000)))
            .or_insert_with(new_day)
            .restarts += 1;
    }
    for row in &history.program_days {
        let agg = by_day.entry(row.day).or_insert_with(new_day);
        agg.commands = agg.commands.saturating_add(row.runs);
        agg.failures = agg.failures.saturating_add(row.failures);
        agg.not_found = agg.not_found.saturating_add(row.not_found);
    }
    let per_day: Vec<(i64, Agg)> = by_day.into_iter().collect();

    let days = per_day
        .iter()
        .map(|(day, agg)| Day {
            date: civil(*day),
            commands: agg.commands,
            failures: agg.failures,
            not_found: agg.not_found,
            eligible: agg.flow.counts.eligible,
            shown: agg.flow.counts.shown,
            useful: agg.flow.counts.useful,
            saved_keys: agg.flow.counts.saved_keys,
            corrections: agg.flow.counts.corrections,
            prompt_p50_us: agg.flow.context.quantile_us(0.5),
            prompt_p95_us: agg.flow.context.quantile_us(0.95),
            git_p95_us: agg.flow.git.quantile_us(0.95),
            git_seconds: agg.flow.counts.git_us as f64 / 1e6,
            watch_restarts: agg.flow.counts.watch_restarts,
            daemon_restarts: agg.restarts,
            footprint_kb_max: (agg.footprint_days > 0).then_some(agg.footprint_kb_max),
        })
        .collect();

    let window = |from: i64, to: i64| -> Agg {
        let mut total = Agg::default();
        for (day, agg) in &per_day {
            if (from..=to).contains(day) {
                total.add(agg);
            }
        }
        total
    };
    let today = day_of(now_ms.div_euclid(1000));
    let current = window(today - WEEK_DAYS + 1, today);
    let prior_week = window(today - 2 * WEEK_DAYS + 1, today - WEEK_DAYS);

    let kpis = KPIS
        .iter()
        .map(|(id, label, icon, unit, good, measure)| Kpi {
            id: (*id).to_owned(),
            label: (*label).to_owned(),
            icon: (*icon).to_owned(),
            unit: (*unit).to_owned(),
            value: measure(&current).unwrap_or(0.0),
            previous: measure(&prior_week),
            good: *good,
            series: per_day.iter().map(|(_, agg)| measure(agg)).collect(),
        })
        .collect();

    let programs_in = |from: i64, to: i64| -> Vec<&ProgramDay> {
        history
            .program_days
            .iter()
            .filter(|row| (from..=to).contains(&row.day))
            .collect()
    };
    let now_rows = programs_in(today - WEEK_DAYS + 1, today);
    let prior_rows = programs_in(today - 2 * WEEK_DAYS + 1, today - WEEK_DAYS);
    let areas = build_areas(
        &current,
        &prior_week,
        &history.aliases,
        &now_rows,
        &prior_rows,
    );

    let mut totals: BTreeMap<&str, ProgramStat> = BTreeMap::new();
    for row in &history.program_days {
        let stat = totals
            .entry(row.program.as_str())
            .or_insert_with(|| ProgramStat {
                program: row.program.clone(),
                runs: 0,
                failures: 0,
                not_found: 0,
                total_ms: 0,
            });
        stat.runs = stat.runs.saturating_add(row.runs);
        stat.failures = stat.failures.saturating_add(row.failures);
        stat.not_found = stat.not_found.saturating_add(row.not_found);
        stat.total_ms = stat.total_ms.saturating_add(row.total_ms);
    }
    let mut programs: Vec<ProgramStat> = totals.into_values().collect();
    programs.sort_by(|a, b| b.runs.cmp(&a.runs).then(a.program.cmp(&b.program)));

    let all = window(i64::MIN, i64::MAX);
    let latency = [
        (H_CONTEXT, &all.flow.context),
        (H_REFRESH, &all.flow.refresh),
        (H_GIT, &all.flow.git),
    ]
    .into_iter()
    .map(|(name, histogram)| LatencyStat {
        name: name.to_owned(),
        p50_us: histogram.quantile_us(0.5),
        p95_us: histogram.quantile_us(0.95),
        p99_us: histogram.quantile_us(0.99),
        buckets: histogram.buckets.to_vec(),
    })
    .collect();

    Dashboard {
        generated_ms: now_ms,
        since: per_day
            .first()
            .map_or_else(|| civil(today), |(day, _)| civil(*day)),
        host_label: host_label.to_owned(),
        kpis,
        days,
        releases,
        areas,
        programs,
        // TODO(worktrees): snapshots carry no per-worktree git list; wire it from STATS
        // (`git_top_worktrees`) once the daemon writes it into snapshots.
        worktrees: Vec::new(),
        latency,
    }
}

/// The ranked areas: each measure this week, its estimated seconds lost per week, and the
/// week-over-week trend.
fn build_areas(
    current: &Agg,
    prior: &Agg,
    aliases: &[crate::history::AliasCandidates],
    now_rows: &[&ProgramDay],
    prior_rows: &[&ProgramDay],
) -> Vec<Area> {
    let mut areas = Vec::new();
    let mut push = |id: &str,
                    title: &str,
                    icon: &str,
                    section: &str,
                    detail: String,
                    action: &str,
                    impact: f64,
                    trend: Option<f64>| {
        if impact >= MIN_IMPACT_S {
            areas.push(Area {
                id: id.to_owned(),
                title: title.to_owned(),
                icon: icon.to_owned(),
                section: section.to_owned(),
                detail,
                action: action.to_owned(),
                impact_s_week: impact,
                trend,
            });
        }
    };

    let (nf_now, nf_top) = program_sums(now_rows, |row| row.not_found);
    let (nf_prior, _) = program_sums(prior_rows, |row| row.not_found);
    push(
        "not-found-programs",
        "Commands not found",
        "search-x",
        "shell",
        format!(
            "{nf_now} {} exited 127 this week{}; 3 s each.",
            if nf_now == 1 { "run" } else { "runs" },
            top_clause(&nf_top)
        ),
        "Install the missing programs or fix PATH for them.",
        nf_now as f64 * 3.0,
        trend(nf_now as f64, nf_prior as f64),
    );

    let (rt_now, rt_top) = program_sums(now_rows, |row| row.retyped);
    let (rt_prior, _) = program_sums(prior_rows, |row| row.retyped);
    push(
        "retyped-failures",
        "Retyped failures",
        "repeat",
        "shell",
        format!(
            "{rt_now} failed {} retyped within 60 s this week{}; 5 s each.",
            if rt_now == 1 {
                "command was"
            } else {
                "commands were"
            },
            top_clause(&rt_top)
        ),
        "Fix the invocation of the top program, or wrap it in an alias that checks its arguments.",
        rt_now as f64 * 5.0,
        trend(rt_now as f64, rt_prior as f64),
    );

    let alias_impact: f64 = aliases
        .iter()
        .map(|alias| alias.runs as f64 * alias.mean_len * 0.15)
        .sum();
    let alias_commands: u64 = aliases.iter().map(|alias| alias.commands).sum();
    let alias_runs: u64 = aliases.iter().map(|alias| alias.runs).sum();
    push(
        "alias-candidates",
        "Long commands repeated",
        "wand-sparkles",
        "suggestions",
        format!("{alias_commands} commands of 40+ characters ran {alias_runs} times this week."),
        "Save the most repeated ones as aliases.",
        alias_impact,
        None,
    );

    let p95_now = current.flow.context.quantile_us(0.95);
    if let Some(p95_us) = p95_now {
        let p95_ms = p95_us as f64 / 1000.0;
        let prompts = current.flow.counts.prompts as f64;
        let p95_prior = prior
            .flow
            .context
            .quantile_us(0.95)
            .map(|us| us as f64 / 1000.0);
        push(
            "prompt-latency",
            "Slow context preparation",
            "timer",
            "latency",
            format!("Context p95 is {p95_ms:.0} ms against a {PROMPT_BUDGET_MS:.0} ms budget over {prompts:.0} prompts."),
            "Profile the slowest directories and the context providers they use.",
            (p95_ms - PROMPT_BUDGET_MS).max(0.0) / 1000.0 * prompts,
            p95_prior.and_then(|before| trend(p95_ms, before)),
        );
    }

    let git_now = current.flow.counts.git_us as f64 / 1e6;
    let git_prior = prior.flow.counts.git_us as f64 / 1e6;
    push(
        "slow-git",
        "Git time in the background",
        "git-branch",
        "git",
        format!("Git jobs took {git_now:.0} s this week."),
        "Reduce the git status scope in the largest worktrees.",
        git_now * 0.1,
        trend(git_now, git_prior),
    );

    let restarts_now = current.flow.counts.watch_restarts as f64;
    let restarts_prior = prior.flow.counts.watch_restarts as f64;
    push(
        "watch-restarts",
        "Watch stream restarts",
        "eye",
        "resources",
        format!("The file-watch streams restarted {restarts_now:.0} times this week."),
        "Find the churny directories that break the watch streams.",
        restarts_now * 2.0,
        trend(restarts_now, restarts_prior),
    );

    if let (Some(now_mb), Some(prior_mb)) = (kpi_memory(current), kpi_memory(prior)) {
        if now_mb > prior_mb * 1.10 {
            push(
                "memory-growth",
                "Memory growth",
                "memory-stick",
                "resources",
                format!(
                    "Average memory rose from {prior_mb:.0} MB to {now_mb:.0} MB week over week."
                ),
                "Compare the cache sizes in STATS before and after the last release.",
                60.0,
                trend(now_mb, prior_mb),
            );
        }
    }

    areas.sort_by(|a, b| {
        b.impact_s_week
            .partial_cmp(&a.impact_s_week)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    areas
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
/// The full dashboard payload, serialized to the page.
pub struct Dashboard {
    /// Unix milliseconds when the dashboard was built.
    pub generated_ms: i64,
    /// Oldest day covered, `YYYY-MM-DD`, local time.
    pub since: String,
    /// Display name of the host.
    pub host_label: String,
    /// Headline indicators.
    pub kpis: Vec<Kpi>,
    /// One row per local day, oldest first; gaps (daemon down all day) are absent.
    pub days: Vec<Day>,
    /// Build changes, drawn as markers on every time chart.
    pub releases: Vec<Release>,
    /// Ranked worst first.
    pub areas: Vec<Area>,
    /// Program (first word only) usage and failures over the whole range.
    pub programs: Vec<ProgramStat>,
    /// Worktrees by git job time in the latest boot.
    pub worktrees: Vec<WorktreeStat>,
    /// Latency distributions over the range, for the Latency section.
    pub latency: Vec<LatencyStat>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
/// Which direction of change is an improvement.
pub enum Good {
    /// Higher values are better.
    Up,
    /// Lower values are better.
    Down,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
/// One headline indicator with trend and sparkline.
pub struct Kpi {
    /// Stable id, e.g. `accept_rate`.
    pub id: String,
    /// Display name.
    pub label: String,
    /// Lucide icon name, e.g. `sparkles`.
    pub icon: String,
    /// `%`, `ms`, `MB`, `s/day`, `/100 cmds`, or empty.
    pub unit: String,
    /// Last 7 days.
    pub value: f64,
    /// The 7 days before that; `None` without data.
    pub previous: Option<f64>,
    /// Which direction counts as improvement.
    pub good: Good,
    /// Daily values over the range for the sparkline, aligned with `Dashboard::days`.
    pub series: Vec<Option<f64>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
/// Totals for one local day.
pub struct Day {
    /// Local date, `YYYY-MM-DD`.
    pub date: String,
    /// Commands run (count).
    pub commands: u64,
    /// Commands that exited non-zero (count).
    pub failures: u64,
    /// Commands that failed as not found (count).
    pub not_found: u64,
    /// Commands eligible for a suggestion (count).
    pub eligible: u64,
    /// Suggestion episodes shown (count).
    pub shown: u64,
    /// Accepted suggestions that were executed (count).
    pub useful: u64,
    /// Estimated keystrokes saved (count).
    pub saved_keys: u64,
    /// Typo corrections applied (count).
    pub corrections: u64,
    /// Median prompt preparation latency (microseconds).
    pub prompt_p50_us: Option<u64>,
    /// 95th percentile prompt preparation latency (microseconds).
    pub prompt_p95_us: Option<u64>,
    /// 95th percentile git job latency (microseconds).
    pub git_p95_us: Option<u64>,
    /// Total git worker time (seconds).
    pub git_seconds: f64,
    /// Native watch stream starts (count).
    pub watch_restarts: u64,
    /// Daemon boots seen that day (count).
    pub daemon_restarts: u64,
    /// Peak daemon memory footprint (kilobytes).
    pub footprint_kb_max: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
/// A build change, shown as a marker on time charts.
pub struct Release {
    /// Unix milliseconds when the build first appeared.
    pub at_ms: i64,
    /// Short build identity.
    pub build: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
/// One ranked improvement opportunity.
pub struct Area {
    /// Stable identifier.
    pub id: String,
    /// Short heading.
    pub title: String,
    /// Lucide icon name.
    pub icon: String,
    /// Section it links to: `suggestions`, `latency`, `git`, `shell`, `resources`.
    pub section: String,
    /// One sentence of evidence with numbers.
    pub detail: String,
    /// One concrete next step.
    pub action: String,
    /// Estimated seconds lost per week; the ranking key.
    pub impact_s_week: f64,
    /// Week-over-week change of the underlying measure, as a fraction (+0.2 = 20% worse).
    pub trend: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
/// Usage and failure totals for one program over the range.
pub struct ProgramStat {
    /// Program name (first word of the command).
    pub program: String,
    /// Commands run (count).
    pub runs: u64,
    /// Runs that exited non-zero (count).
    pub failures: u64,
    /// Runs that failed as not found (count).
    pub not_found: u64,
    /// Total wall time across runs (milliseconds).
    pub total_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
/// Git job cost for one worktree.
pub struct WorktreeStat {
    /// Home-relative label (`~/…`), never an absolute path.
    pub label: String,
    /// Git jobs run (count).
    pub jobs: u64,
    /// Total worker time (seconds).
    pub seconds: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
/// Latency distribution of one histogram over the range.
pub struct LatencyStat {
    /// `context_prep`, `refresh`, `git_job`.
    pub name: String,
    /// Median (microseconds).
    pub p50_us: Option<u64>,
    /// 95th percentile (microseconds).
    pub p95_us: Option<u64>,
    /// 99th percentile (microseconds).
    pub p99_us: Option<u64>,
    /// Bucket counts as in `model::Histogram`.
    pub buckets: Vec<u64>,
}

#[cfg(test)]
mod tests {
    use super::{civil, program_sums, top_clause};
    use crate::history::{ProgramDay, UNKNOWN};

    #[test]
    fn masked_top_program_leaves_no_empty_parentheses() {
        let masked = ProgramDay {
            program: UNKNOWN.into(),
            retyped: 1,
            ..Default::default()
        };
        let (total, names) = program_sums(&[&masked], |row| row.retyped);
        assert_eq!((total, top_clause(&names)), (1, String::new()));
        let named = ProgramDay {
            program: "make".into(),
            retyped: 2,
            ..Default::default()
        };
        let (_, names) = program_sums(&[&masked, &named], |row| row.retyped);
        assert_eq!(top_clause(&names), " (`make` 2×)");
    }

    #[test]
    fn civil_days() {
        assert_eq!(civil(0), "1970-01-01");
        assert_eq!(civil(11_016), "2000-02-29");
        assert_eq!(civil(11_017), "2000-03-01");
        assert_eq!(civil(20_000), "2024-10-04");
    }
}
