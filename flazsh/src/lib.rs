//! flazsh — one Rust/tokio daemon serving every zsh shell.
//!
//! Step 0: ASCII byte-length transport + protocol + session state. Later steps
//! add the prompt/git lane (1), durable history (3), and suggestions/search/jump
//! (4). See the integrated design (v3.0).

pub mod environment;
pub mod framing;
pub mod history;
pub mod prompt;
pub mod protocol;
pub mod state;
pub mod transport;

pub use state::DaemonState;
