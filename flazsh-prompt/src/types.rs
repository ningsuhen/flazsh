/// Request from client to server: tab-delimited single line.
/// Format: PWD\tVIRTUAL_ENV\tEXIT_CODE\tTERM_WIDTH\tDURATION_SECS\tBG_JOBS\n
#[derive(Debug, Default)]
pub struct Request {
    pub pwd: String,
    pub virtual_env: String,
    pub exit_code: i32,
    pub term_width: u16,
    pub duration_secs: f32,
    pub bg_jobs: u16,
}

impl Request {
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
#[derive(Debug, Default, Clone)]
pub struct GitInfo {
    pub stale: bool,
    pub branch: String,
    pub staged: u32,
    pub unstaged: u32,
    pub untracked: u32,
    pub conflicted: u32,
    pub ahead: u32,
    pub behind: u32,
    pub stashes: u32,
}

impl GitInfo {
    pub fn is_dirty(&self) -> bool {
        self.staged > 0 || self.unstaged > 0 || self.conflicted > 0
    }
}

/// System load level
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LoadLevel {
    Normal,
    Warning,
    Critical,
}
