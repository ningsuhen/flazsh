//! flazsh — one Rust/tokio daemon serving every zsh shell.
//!
//! Step 0: ASCII byte-length transport + protocol + session state. Later steps
//! add the prompt/git lane (1), durable history (3), and suggestions/search/jump
//! (4). See the integrated design (v3.0).

pub mod environment;
pub mod framing;
pub mod hints;
pub mod history;
pub mod metrics;
pub mod prompt;
pub mod protocol;
pub mod state;
pub mod transport;

pub use state::DaemonState;

/// EDIT_RESULT F6: syntax-highlight spans for `buffer` when `FLAZSH_HIGHLIGHT=1` (read once, default
/// off); empty otherwise, which tells the module to leave the in-shell highlighter alone.
pub fn highlight_spans(buffer: &[u8]) -> Vec<u8> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("FLAZSH_HIGHLIGHT").is_some_and(|v| v == "1")) {
        flazsh_highlight::encode(buffer)
    } else {
        Vec::new()
    }
}
