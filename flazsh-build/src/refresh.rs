//! Change-triggered rebuilds. Detection reuses the dependency contract; promotion
//! reuses `build`, so a new immutable generation is sealed and `current` is
//! switched atomically. Existing generations are never touched.
use crate::{dependencies::Contract, Result};
use std::fs::{self, File, TryLockError};
use std::path::Path;
use std::process::ExitCode;

/// One-shot, idempotent and safe to trigger from file watchers or timers.
/// Concurrent refreshes serialize on a store lock; the loser exits with
/// `EX_TEMPFAIL` (75) so its trigger can be retried, never blocking a watcher.
pub fn run(config: &Path, store: &Path) -> Result<ExitCode> {
    fs::create_dir_all(store)?;
    let store = crate::canonical(store)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(store.join(".refresh.lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            println!("busy");
            return Ok(ExitCode::from(75));
        }
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    let contract = Contract::discover(config, &store)?
        .ok_or("refresh requires a dependency contract (.dependencies sidecar)")?;
    drop(contract); // Validates the contract before deciding.
    let current = store.join("current");
    if current.exists() && Contract::verify(&current).is_ok() {
        println!("unchanged {}", fs::canonicalize(&current)?.display());
        return Ok(ExitCode::SUCCESS);
    }
    println!("promoted {}", crate::build(config, &store)?.display());
    Ok(ExitCode::SUCCESS)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Prints a launchd agent definition to stdout. Nothing is installed or loaded.
/// `WatchPaths` fires for changes to each listed path (a directory reports its
/// direct entries, not its whole tree), so a periodic run backstops deep edits.
pub fn agent_plist(config: &Path, store: &Path) -> Result<ExitCode> {
    fs::create_dir_all(store)?;
    let store = crate::canonical(store)?;
    let contract = Contract::discover(config, &store)?
        .ok_or("agent-plist requires a dependency contract (.dependencies sidecar)")?;
    let executable = std::env::current_exe()?;
    let config = crate::canonical(config)?;
    let text = |path: &Path| -> Result<String> {
        Ok(escape(path.to_str().ok_or("paths must be valid UTF-8")?))
    };
    let mut plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key><string>com.ningsuhen.flazsh-build</string>\n  <key>ProgramArguments</key>\n  <array>\n    <string>{}</string>\n    <string>refresh</string>\n    <string>{}</string>\n    <string>{}</string>\n  </array>\n  <key>WatchPaths</key>\n  <array>\n",
        text(&executable)?,
        text(&config)?,
        text(&store)?
    );
    for root in contract.roots() {
        plist.push_str(&format!("    <string>{}</string>\n", text(root)?));
    }
    plist.push_str("  </array>\n  <key>EnvironmentVariables</key>\n  <dict>\n");
    plist.push_str(&format!(
        "    <key>PATH</key><string>{}</string>\n",
        escape(&agent_path(std::env::var_os("PATH")))
    ));
    if let Some(direnv) = find_direnv(std::env::var_os("PATH")) {
        plist.push_str(&format!(
            "    <key>FLAZSH_DIRENV</key><string>{}</string>\n",
            text(&direnv)?
        ));
    }
    for name in PINNED {
        if let Some(value) = std::env::var_os(name) {
            let value = value
                .to_str()
                .ok_or("pinned environment must be valid UTF-8")?;
            plist.push_str(&format!(
                "    <key>{name}</key><string>{}</string>\n",
                escape(value)
            ));
        }
    }
    plist.push_str("  </dict>\n");
    // An unattended build that fails must say why somewhere the owner can look.
    let home = std::env::var_os("HOME").ok_or("HOME is required for the agent log")?;
    let log = Path::new(&home).join("Library/Logs/flazsh-build.log");
    plist.push_str(&format!(
        "  <key>StandardOutPath</key><string>{0}</string>\n  <key>StandardErrorPath</key><string>{0}</string>\n",
        text(&log)?
    ));
    plist.push_str(
        "  <key>StartInterval</key><integer>900</integer>\n  <key>ThrottleInterval</key><integer>30</integer>\n  <key>ProcessType</key><string>Background</string>\n  <key>LowPriorityIO</key><true/>\n  <key>Umask</key><integer>63</integer>\n</dict>\n</plist>\n",
    );
    print!("{plist}");
    Ok(ExitCode::SUCCESS)
}

const SYSTEM_PATH: [&str; 4] = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];

/// What launchd would not provide, pinned from the caller when set, so an unattended refresh
/// builds the same profile as a build run from a terminal:
/// - the trusted wrapper's input (`profile.zsh`): which rc is the build input; without it the
///   agent builds the wrong config;
/// - the terminal and editor a real shell starts with. Without `TERM`, plugins such as
///   zsh-autocomplete skip loading (30 functions, its precmd hooks and zpty/terminfo modules
///   vanished), and zsh picks the main keymap from `EDITOR`/`VISUAL` (up-arrow changed).
///   None of these carry secrets; exported credentials are never pinned.
const PINNED: [&str; 6] = [
    "FLAZSH_PROFILE_RC",
    "TERM",
    "LANG",
    "EDITOR",
    "VISUAL",
    "PAGER",
];

/// launchd starts agents with a minimal PATH, so pin the caller's absolute
/// directories (de-duplicated, order kept) followed by the system ones.
fn agent_path(path: Option<std::ffi::OsString>) -> String {
    let mut dirs: Vec<String> = Vec::new();
    for dir in std::env::split_paths(&path.unwrap_or_default()) {
        if let Some(dir) = dir
            .to_str()
            .filter(|d| d.starts_with('/') && !d.contains(':'))
        {
            if !dirs.iter().any(|seen| seen == dir) {
                dirs.push(dir.to_owned());
            }
        }
    }
    for dir in SYSTEM_PATH {
        if !dirs.iter().any(|seen| seen == dir) {
            dirs.push(dir.to_owned());
        }
    }
    dirs.join(":")
}

fn find_direnv(path: Option<std::ffi::OsString>) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(&path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("direnv"))
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_path_pins_absolute_dirs_then_system() {
        assert_eq!(
            agent_path(Some("/opt/bin:rel:/usr/bin:/opt/bin".into())),
            "/opt/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        );
    }

    #[test]
    fn direnv_found_only_when_executable_on_path() {
        let dir = std::env::temp_dir().join(format!("flazsh-direnv-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(find_direnv(Some(dir.clone().into())).is_none());
        let exe = dir.join("direnv");
        fs::write(&exe, "").unwrap();
        fs::set_permissions(&exe, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert_eq!(find_direnv(Some(dir.clone().into())), Some(exe));
        fs::remove_dir_all(dir).unwrap();
    }
}
