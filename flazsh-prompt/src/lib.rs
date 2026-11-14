//! Library only: merged into the single flazsh daemon, never another server.
pub mod background;
pub mod cache;
#[cfg(target_os = "macos")]
mod fsevents;
pub mod render;
pub mod types;
pub mod watch;

#[derive(Debug, Clone, Copy)]
pub struct DirectoryFacts {
    pub has_venv: bool,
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
