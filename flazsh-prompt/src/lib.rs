//! Library only: merged into the single flazsh daemon, never another server.
#![deny(missing_docs)]
pub mod background;
pub mod cache;
#[cfg(target_os = "macos")]
mod fsevents;
/// Prompt rendering: turns a request and cached state into left/right prompt strings.
pub mod render;
/// Wire types shared by client and server: requests, git status, load level.
pub mod types;
pub mod watch;

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
/// Cheap filesystem facts about a directory, collected off the prompt path.
pub struct DirectoryFacts {
    /// True if the directory holds a Python virtualenv.
    pub has_venv: bool,
    /// True if the current user can write to the directory.
    pub writable: bool,
}
impl Default for DirectoryFacts {
    fn default() -> Self {
        Self {
            has_venv: false,
            writable: true,
        }
    }
}
