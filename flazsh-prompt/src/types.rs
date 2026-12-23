/// Request from client to server: tab-delimited single line.
/// Format: PWD\tVIRTUAL_ENV\tEXIT_CODE\tTERM_WIDTH\tDURATION_SECS\tBG_JOBS\n
#[derive(Debug, Default)]
pub struct Request {
    /// Shell's current directory.
    pub pwd: String,
    /// Active `VIRTUAL_ENV` path, empty if none.
    pub virtual_env: String,
    /// Exit status of the last command.
    pub exit_code: i32,
    /// Terminal width in columns.
    pub term_width: u16,
    /// Wall-clock seconds the last command ran.
    pub duration_secs: f32,
    /// Number of background jobs in the shell.
    pub bg_jobs: u16,
}

impl Request {
    /// Serializes to the newline-terminated tab-separated wire line.
    pub fn encode(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}\n",
            self.pwd,
            self.virtual_env,
            self.exit_code,
            self.term_width,
            self.duration_secs,
            self.bg_jobs,
        )
    }

    /// Parses a wire line; `None` if it has fewer than six fields. Unparseable numbers fall back to defaults.
    pub fn decode(line: &str) -> Option<Self> {
        let line = line.trim_end_matches('\n');
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 6 {
            return None;
        }
        Some(Self {
            pwd: parts[0].to_string(),
            virtual_env: parts[1].to_string(),
            exit_code: parts[2].parse().unwrap_or(0),
            term_width: parts[3].parse().unwrap_or(120),
            duration_secs: parts[4].parse().unwrap_or(0.0),
            bg_jobs: parts[5].parse().unwrap_or(0),
        })
    }
}

/// Git repository status
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct GitInfo {
    /// True if the data may be out of date (refresh pending).
    pub stale: bool,
    /// Current branch name, or a detached-HEAD description.
    pub branch: String,
    /// Count of files with staged changes.
    pub staged: u32,
    /// Count of files with unstaged changes.
    pub unstaged: u32,
    /// Count of untracked files.
    pub untracked: u32,
    /// Count of files with merge conflicts.
    pub conflicted: u32,
    /// Commits ahead of upstream.
    pub ahead: u32,
    /// Commits behind upstream.
    pub behind: u32,
    /// Number of stash entries.
    pub stashes: u32,
}

impl GitInfo {
    /// True if any staged, unstaged or conflicted changes exist (untracked files do not count).
    pub fn is_dirty(&self) -> bool {
        self.staged > 0 || self.unstaged > 0 || self.conflicted > 0
    }
}

/// System load level
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LoadLevel {
    /// Load is comfortable.
    Normal,
    /// Load is elevated.
    Warning,
    /// Load is at or beyond CPU capacity.
    Critical,
}
