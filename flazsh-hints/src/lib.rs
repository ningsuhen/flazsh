//! Failure hints: when a command fails, say what went wrong and offer the fix.
//!
//! This crate is the pure core. From one failed command it decides whether to
//! speak (`engine::eligible`), finds at most three fixes (`engine::suggest`) and
//! renders the help row (`row::render`). It reads what worked before
//! (`vocab`), what the user corrected and confirmed (`learned`), and the
//! machine through bounded, fork-free reads (`probe`).
//!
//! Design: `docs/design/pages/overview.md`, the Failure hints section.
#![deny(missing_docs)]

pub mod config;
pub mod engine;
pub mod lane;
pub mod learned;
pub mod log;
pub mod outcomes;
pub mod probe;
pub mod rewrite;
pub mod row;
pub mod scan;
pub mod seed;
pub mod store;
pub mod text;
pub mod typos;
pub mod vocab;
