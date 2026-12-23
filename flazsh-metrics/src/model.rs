//! The snapshot shape shared by the daemon (writer) and the dashboard (reader).

use std::sync::atomic::{AtomicU64, Ordering};

/// Latency buckets: bucket `i` counts samples in `[2^(i-1), 2^i)` µs, bucket 0 counts 0 µs,
/// and the last bucket also takes everything above. 24 buckets reach ~8.4 s.
pub const BUCKETS: usize = 24;

/// A log2 latency histogram, cumulative since boot like every other counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Histogram {
    /// Sample counts per log2 bucket (see [`BUCKETS`]); each is a cumulative count.
    pub buckets: [u64; BUCKETS],
}

impl Histogram {
    /// The bucket a sample of `micros` falls into.
    pub fn bucket(micros: u64) -> usize {
        ((u64::BITS - micros.leading_zeros()) as usize).min(BUCKETS - 1)
    }

    /// Element-wise `self - earlier`; a reset (any bucket going down) returns `None`.
    pub fn delta(&self, earlier: &Histogram) -> Option<Histogram> {
        let mut out = Histogram::default();
        for (index, slot) in out.buckets.iter_mut().enumerate() {
            *slot = self.buckets[index].checked_sub(earlier.buckets[index])?;
        }
        Some(out)
    }

    /// Adds `other`'s bucket counts into `self`.
    ///
    /// Saturating: merging corrupted bucket counts must not panic.
    pub fn merge(&mut self, other: &Histogram) {
        for (slot, value) in self.buckets.iter_mut().zip(other.buckets) {
            *slot = slot.saturating_add(value);
        }
    }

    /// Total number of samples across all buckets.
    ///
    /// Saturating sum: a corrupted histogram must not panic the quantile path.
    pub fn count(&self) -> u64 {
        self.buckets
            .iter()
            .fold(0u64, |acc, value| acc.saturating_add(*value))
    }

    /// Upper bound in µs of the bucket holding quantile `q` (0..=1); `None` when empty.
    pub fn quantile_us(&self, q: f64) -> Option<u64> {
        let total = self.count();
        if total == 0 {
            return None;
        }
        let rank = ((q.clamp(0.0, 1.0) * total as f64).ceil() as u64).max(1);
        let mut seen: u64 = 0;
        for (index, value) in self.buckets.iter().enumerate() {
            seen = seen.saturating_add(*value);
            if seen >= rank {
                return Some(if index == 0 { 0 } else { 1u64 << index });
            }
        }
        None
    }
}

/// A [`Histogram`] recorded from hot paths: one relaxed add per sample, no lock, no allocation.
#[derive(Debug, Default)]
pub struct AtomicHistogram {
    buckets: [AtomicU64; BUCKETS],
}

impl AtomicHistogram {
    /// Counts one sample of `micros` microseconds.
    #[inline]
    pub fn record(&self, micros: u64) {
        self.buckets[Histogram::bucket(micros)].fetch_add(1, Ordering::Relaxed);
    }

    /// Copies the current bucket counts into a plain [`Histogram`].
    pub fn snapshot(&self) -> Histogram {
        let mut out = Histogram::default();
        for (slot, cell) in out.buckets.iter_mut().zip(&self.buckets) {
            *slot = cell.load(Ordering::Relaxed);
        }
        out
    }
}

/// The build of a reading taken live, before its boot has a stored snapshot to name it.
/// Never a release: release detection skips it.
pub const LIVE_BUILD: &str = "live";

/// One row: every daemon counter and gauge at one instant.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    /// Unix milliseconds when taken.
    pub at_ms: i64,
    /// Unix milliseconds when this daemon process started: the reset boundary.
    pub boot_ms: i64,
    /// Identity of the running build (short hash of the binary); a change marks a release.
    pub build: String,
    /// `stats_pairs` as reported by STATS: cumulative counters and gauges.
    pub counters: Vec<(String, u64)>,
    /// Named latency histograms, e.g. `context_prep`, `refresh`, `git_job`.
    pub histograms: Vec<(String, Histogram)>,
}

impl Snapshot {
    /// The counter or gauge named `name`, or `None` if absent.
    pub fn counter(&self, name: &str) -> Option<u64> {
        self.counters
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| *value)
    }

    /// The latency histogram named `name`, or `None` if absent.
    pub fn histogram(&self, name: &str) -> Option<&Histogram> {
        self.histograms
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_and_quantiles() {
        assert_eq!(Histogram::bucket(0), 0);
        assert_eq!(Histogram::bucket(1), 1);
        assert_eq!(Histogram::bucket(3), 2);
        assert_eq!(Histogram::bucket(u64::MAX), BUCKETS - 1);
        let mut histogram = Histogram::default();
        for micros in [100, 200, 300, 5000] {
            histogram.buckets[Histogram::bucket(micros)] += 1;
        }
        assert_eq!(histogram.quantile_us(0.5), Some(256));
        assert_eq!(histogram.quantile_us(0.95), Some(8192));
        let earlier = histogram;
        histogram.buckets[3] += 2;
        assert_eq!(histogram.delta(&earlier).unwrap().count(), 2);
        assert!(earlier.delta(&histogram).is_none());
    }
}
