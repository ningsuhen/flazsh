//! Garbage-collect superseded immutable installs: `store/generations/*` and
//! `assets/*`. Each family keeps its live target and the newest other entry
//! (rollback). Anything a live zsh still has open or mapped is kept too, since
//! shells mmap the module and the `.zwc` digests and autoload from them lazily.
//!
//! Only direct children of the two directories are ever removed, never through a
//! symlink, and a failure never aborts an install (GC is best effort).
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Paths currently open or mapped by any live `zsh` process, from `lsof`.
/// An unreadable result is an error: the caller must then delete nothing.
pub fn open_paths_of_zsh() -> Result<Vec<PathBuf>> {
    // macOS keeps lsof in /usr/sbin, Linux in /usr/bin.
    let lsof = ["/usr/sbin/lsof", "/usr/bin/lsof"]
        .into_iter()
        .find(|path| Path::new(path).exists())
        .unwrap_or("/usr/sbin/lsof");
    let output = Command::new(lsof)
        .args(["-w", "-c", "zsh", "-Fn"])
        .output()?;
    // lsof exits 1 when nothing matches; only a spawn failure or other codes are fatal.
    if !output.status.success() && output.status.code() != Some(1) {
        return Err(format!("lsof failed ({})", output.status).into());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix('n'))
        .filter(|name| name.starts_with('/'))
        .map(PathBuf::from)
        .collect())
}

fn created(path: &Path) -> SystemTime {
    fs::symlink_metadata(path)
        .and_then(|meta| meta.created().or_else(|_| meta.modified()))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn in_use(entry: &Path, open: &[PathBuf]) -> bool {
    let entry = fs::canonicalize(entry).unwrap_or_else(|_| entry.to_owned());
    open.iter().any(|path| path.starts_with(&entry))
}

/// Entries of `directory` removed by `collect`; `live` is the resolved target of
/// the pointer that selects the active entry.
fn collect(directory: &Path, live: Option<&Path>, open: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let Ok(read) = fs::read_dir(directory) else {
        return Ok(Vec::new());
    };
    let live = live.and_then(|path| fs::canonicalize(path).ok());
    let mut entries: Vec<PathBuf> = read
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            // Skip staging leftovers and anything that is not a real directory.
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !name.starts_with('.')
                && !name.contains(".tmp.")
                && fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
        })
        .collect();
    // Without a resolvable live target we cannot tell which entry matters: keep all.
    let Some(live) = live else {
        return Ok(Vec::new());
    };
    entries.sort_by_key(|path| std::cmp::Reverse(created(path)));
    let mut removed = Vec::new();
    let mut previous_kept = false;
    for path in entries {
        if fs::canonicalize(&path).is_ok_and(|resolved| resolved == live) {
            continue;
        }
        if !previous_kept {
            previous_kept = true; // newest non-live entry: rollback
            continue;
        }
        if in_use(&path, open) {
            continue;
        }
        // Published entries are sealed read-only; unseal before removal.
        unseal(&path);
        if fs::remove_dir_all(&path).is_ok() {
            removed.push(path);
        }
    }
    Ok(removed)
}

fn unseal(path: &Path) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    if let Ok(read) = fs::read_dir(path) {
        for entry in read.flatten() {
            let child = entry.path();
            let Ok(meta) = fs::symlink_metadata(&child) else {
                continue;
            };
            if meta.is_dir() {
                unseal(&child);
            } else if !meta.file_type().is_symlink() {
                let _ = fs::set_permissions(&child, fs::Permissions::from_mode(0o600));
            }
        }
    }
}

/// A staging directory younger than this may belong to a build that is still
/// starting up, so it is never swept even if its process is gone.
const STAGE_GRACE: Duration = Duration::from_secs(10 * 60);

/// The pid in a `.stage-<pid>-<nanos>` name, or `None` for any other name.
fn stage_pid(name: &str) -> Option<libc::pid_t> {
    let (pid, nanos) = name.strip_prefix(".stage-")?.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(pid) || !digits(nanos) {
        return None;
    }
    pid.parse().ok()
}

fn pid_is_gone(pid: libc::pid_t) -> bool {
    // Signal 0 probes existence only. EPERM means the process exists, so keep it.
    // SAFETY: signal 0 delivers nothing.
    unsafe {
        libc::kill(pid, 0) == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

/// Removes `.stage-<pid>-<nanos>` directories left behind by a build that was
/// killed before its `Stage` guard could clean up. Only real directories (never
/// symlinks) whose pid is gone and whose mtime is past the grace period qualify.
fn sweep_stages(store: &Path) -> Vec<PathBuf> {
    let Ok(read) = fs::read_dir(store) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    for entry in read.flatten() {
        let path = entry.path();
        let Some(pid) = entry.file_name().to_str().and_then(stage_pid) else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let stale = meta
            .modified()
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > STAGE_GRACE);
        if !meta.is_dir() || !stale || !pid_is_gone(pid) {
            continue;
        }
        unseal(&path);
        if fs::remove_dir_all(&path).is_ok() {
            removed.push(path);
        }
    }
    removed
}

/// `store/generations/*`, keeping `store/current`'s target plus one previous,
/// and sweeping staging directories abandoned by killed builds.
pub fn generations(store: &Path, open: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut removed = sweep_stages(store);
    removed.extend(collect(
        &store.join("generations"),
        Some(&store.join("current")),
        open,
    )?);
    Ok(removed)
}

/// `assets/*`, keeping `<home>/runtime`'s target plus one previous.
pub fn assets(home: &Path, open: &[PathBuf]) -> Result<Vec<PathBuf>> {
    collect(&home.join("assets"), Some(&home.join("runtime")), open)
}

/// Run both collections for a flazsh home (`~/.local/share/flazsh`).
pub fn run(home: &Path) -> Result<std::process::ExitCode> {
    let open = open_paths_of_zsh()?;
    let mut removed: BTreeSet<PathBuf> = BTreeSet::new();
    removed.extend(generations(&home.join("store"), &open)?);
    removed.extend(assets(home, &open)?);
    for path in &removed {
        println!("removed {}", path.display());
    }
    println!("gc: removed {} superseded installs", removed.len());
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn fixture(name: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("gc-{name}-{}", std::process::id()));
        unseal(&root);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::canonicalize(root).unwrap()
    }
    fn sealed_entry(parent: &Path, id: &str) {
        let dir = parent.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("init.zsh"), id).unwrap();
        fs::set_permissions(dir.join("init.zsh"), fs::Permissions::from_mode(0o400)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        // Distinct creation times keep the newest-first order deterministic.
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    fn names(parent: &Path) -> Vec<String> {
        let mut list: Vec<_> = fs::read_dir(parent)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        list.sort();
        list
    }

    #[test]
    fn keeps_live_previous_and_open_entries_and_removes_the_rest() {
        let home = fixture("generations");
        let generations = home.join("store/generations");
        fs::create_dir_all(&generations).unwrap();
        for id in ["g1", "g2", "g3", "g4", "g5"] {
            sealed_entry(&generations, id);
        }
        symlink("generations/g5", home.join("store/current")).unwrap();
        // g2 is mapped by a live shell; g4 is the rollback; g5 is live.
        let open = vec![generations.join("g2/init.zsh")];
        let removed = generations_of(&home, &open);
        assert_eq!(names(&generations), ["g2", "g4", "g5"]);
        assert_eq!(removed.len(), 2);
        unseal(&home);
        fs::remove_dir_all(&home).unwrap();
    }
    fn generations_of(home: &Path, open: &[PathBuf]) -> Vec<PathBuf> {
        generations(&home.join("store"), open).unwrap()
    }

    #[test]
    fn assets_use_the_runtime_pointer_and_skip_staging_dirs() {
        let home = fixture("assets");
        let assets = home.join("assets");
        fs::create_dir_all(&assets).unwrap();
        for id in ["a1", "a2", "a3"] {
            sealed_entry(&assets, id);
        }
        fs::create_dir_all(assets.join("a9.tmp.123")).unwrap();
        symlink("assets/a3", home.join("runtime")).unwrap();
        let removed = super::assets(&home, &[]).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(names(&assets), ["a2", "a3", "a9.tmp.123"]);
        unseal(&home);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn nothing_is_removed_without_a_resolvable_live_pointer() {
        let home = fixture("nopointer");
        let assets = home.join("assets");
        fs::create_dir_all(&assets).unwrap();
        for id in ["a1", "a2", "a3"] {
            sealed_entry(&assets, id);
        }
        assert!(super::assets(&home, &[]).unwrap().is_empty());
        symlink("assets/missing", home.join("runtime")).unwrap();
        assert!(super::assets(&home, &[]).unwrap().is_empty());
        assert_eq!(names(&assets).len(), 3);
        unseal(&home);
        fs::remove_dir_all(&home).unwrap();
    }
}
