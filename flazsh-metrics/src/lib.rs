//! Metric snapshots over time, and the dashboard model built from them.
//!
//! The daemon appends one [`Snapshot`] every 5 minutes and at shutdown to its own
//! SQLite file ([`store`]), never to the history database: that file holds secrets
//! and pays a full fsync per commit. `flazsh-ctl dashboard` turns snapshots plus
//! privacy-safe history aggregates into a [`report::Dashboard`] and renders it.
//!
//! Counters are cumulative since the daemon started and reset on every restart.
//! Every snapshot carries its boot id, so deltas are only ever taken inside one boot.
#![deny(missing_docs)]

pub mod model;
pub mod store;

#[cfg(feature = "report")]
pub mod history;
#[cfg(feature = "report")]
pub mod report;

pub use model::{Histogram, Snapshot, BUCKETS};
