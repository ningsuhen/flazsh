use crate::{Environment, Failure, FailureKind};
use base64::{
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    Engine,
};
use flate2::read::ZlibDecoder;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::SystemTime,
};
const MAX_PATHS: usize = 1024;
const MAX_FILE: usize = 1024 * 1024;
const MAX_HASH_BYTES: usize = 8 * 1024 * 1024;
#[derive(Debug, Clone, PartialEq, Eq)]
/// Identity and timestamps of a file, used to detect changes.
pub struct FileStamp {
    /// Device ID.
    pub device: u64,
    /// Inode number.
    pub inode: u64,
    /// Size in bytes.
    pub length: u64,
    /// Unix mode bits.
    pub mode: u32,
    /// Modification time, whole seconds since the Unix epoch.
    pub modified_seconds: i64,
    /// Modification time, nanosecond part.
    pub modified_nanos: i64,
    /// Status-change time, whole seconds since the Unix epoch.
    pub changed_seconds: i64,
    /// Status-change time, nanosecond part.
    pub changed_nanos: i64,
}
impl FileStamp {
    fn new(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            mode: metadata.mode(),
            modified_seconds: metadata.mtime(),
            modified_nanos: metadata.mtime_nsec(),
            changed_seconds: metadata.ctime(),
            changed_nanos: metadata.ctime_nsec(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
/// What was observed about a watched path; two equal fingerprints mean unchanged.
pub struct Fingerprint {
    /// Stamp of the path itself (a symlink if it is one); `None` if absent.
    pub link: Option<FileStamp>,
    /// Stamp of the resolved target; `None` if absent.
    pub target: Option<FileStamp>,
    /// SHA-256 of the contents, when hashed.
    pub content_hash: Option<[u8; 32]>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Where a watched path came from.
pub enum WatchSource {
    /// Found by walking up from the working directory.
    Discovery,
    /// A direnv config file.
    Config,
    /// direnv's allow/deny state.
    AllowState,
    /// Reported by direnv's own watch list.
    DirenvWatch,
    /// The direnv binary.
    Executable,
}
#[derive(Debug, Clone)]
/// One path an export depends on.
pub struct WatchInput {
    /// Absolute path being watched.
    pub path: PathBuf,
    /// Why the path is watched.
    pub source: WatchSource,
    /// Nearest existing directory, for shared watchers when path is absent.
    pub watch_parent: PathBuf,
    /// Observation taken during the export.
    pub fingerprint: Fingerprint,
}
#[derive(Debug, Clone, Default)]
/// The full set of inputs an export depended on.
pub struct InputMetadata {
    /// The watched inputs.
    pub paths: Vec<WatchInput>,
    /// True if every input was captured, so unchanged checks are trustworthy.
    pub complete: bool,
    /// True if no input changed while being captured.
    pub consistent: bool,
}
impl InputMetadata {
    pub(crate) fn bytes(&self) -> usize {
        self.paths
            .iter()
            .map(|input| input.path.as_os_str().len() + input.watch_parent.as_os_str().len() + 256)
            .sum()
    }
    pub(crate) fn unchanged(&self) -> bool {
        if !self.complete {
            return false;
        }
        let mut budget = MAX_HASH_BYTES;
        self.paths.iter().all(|input| {
            fingerprint(&input.path, input.source, &mut budget)
                .is_ok_and(|value| value == input.fingerprint)
        })
    }
    pub(crate) fn changed_since(&self, before: &Self) -> bool {
        before.paths.iter().any(|old| {
            self.paths
                .iter()
                .find(|current| current.path == old.path)
                .is_none_or(|current| current.fingerprint != old.fingerprint)
        })
    }
}
#[derive(Deserialize)]
struct DirenvWatch {
    path: PathBuf,
    modtime: i64,
    exists: bool,
}
fn absolute(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}
fn configured(
    environment: &Environment,
    cwd: &Path,
    explicit: &str,
    xdg: &str,
    home_suffix: &str,
) -> Option<PathBuf> {
    if let Some(path) = environment.get(explicit).filter(|path| !path.is_empty()) {
        return Some(absolute(cwd, Path::new(path)));
    }
    if let Some(path) = environment.get(xdg).filter(|path| !path.is_empty()) {
        return Some(absolute(cwd, Path::new(path)).join("direnv"));
    }
    environment
        .get("HOME")
        .filter(|path| !path.is_empty())
        .map(|path| absolute(cwd, Path::new(path)).join(home_suffix))
}
fn watches(value: &std::ffi::OsStr) -> Result<Vec<DirenvWatch>, Failure> {
    let encoded = value
        .to_str()
        .ok_or_else(|| Failure::new(FailureKind::WatchLimit))?
        .trim();
    if encoded.len() > crate::MAX_STDOUT {
        return Err(Failure::new(FailureKind::WatchLimit));
    }
    let compressed = URL_SAFE
        .decode(encoded)
        .or_else(|_| URL_SAFE_NO_PAD.decode(encoded))
        .map_err(|_| Failure::new(FailureKind::WatchLimit))?;
    let decoder = ZlibDecoder::new(compressed.as_slice());
    let mut json = Vec::new();
    decoder
        .take(MAX_FILE as u64 + 1)
        .read_to_end(&mut json)
        .map_err(Failure::io)?;
    if json.len() > MAX_FILE {
        return Err(Failure::new(FailureKind::WatchLimit));
    }
    let values: Vec<DirenvWatch> =
        serde_json::from_slice(&json).map_err(|_| Failure::new(FailureKind::WatchLimit))?;
    if values.len() > MAX_PATHS {
        return Err(Failure::new(FailureKind::WatchLimit));
    }
    Ok(values)
}
pub(crate) fn collect(
    cwd: &Path,
    environment: &Environment,
    executable: &Path,
    output_watches: Option<&std::ffi::OsStr>,
    started: Option<SystemTime>,
) -> InputMetadata {
    let mut paths = BTreeMap::new();
    let mut complete = true;
    let mut consistent = true;
    paths.insert(executable.to_path_buf(), WatchSource::Executable);
    for ancestor in cwd.ancestors().take(128) {
        paths.insert(ancestor.join(".envrc"), WatchSource::Discovery);
        paths.insert(ancestor.join(".env"), WatchSource::Discovery);
    }
    if cwd.ancestors().count() > 128 {
        complete = false;
    }
    if let Some(config) = configured(
        environment,
        cwd,
        "DIRENV_CONFIG",
        "XDG_CONFIG_HOME",
        ".config/direnv",
    ) {
        for suffix in ["", "direnv.toml", "config.toml", "direnvrc", "lib"] {
            paths.insert(config.join(suffix), WatchSource::Config);
        }
        match fs::read_dir(config.join("lib")) {
            Ok(entries) => {
                for entry in entries.take(MAX_PATHS + 1) {
                    match entry {
                        Ok(entry) => {
                            paths.insert(entry.path(), WatchSource::Config);
                        }
                        Err(_) => complete = false,
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => complete = false,
        }
    }
    if let Some(data) = configured(environment, cwd, "", "XDG_DATA_HOME", ".local/share/direnv") {
        paths.insert(data.clone(), WatchSource::AllowState);
        paths.insert(data.join("allow"), WatchSource::AllowState);
        paths.insert(data.join("deny"), WatchSource::AllowState);
    }
    if let Some(path) = environment
        .get("DIRENV_FILE")
        .filter(|path| !path.is_empty())
    {
        paths.insert(absolute(cwd, Path::new(path)), WatchSource::DirenvWatch);
    }
    let mut declared = Vec::new();
    for (value, is_output) in [
        (environment.get("DIRENV_WATCHES"), false),
        (output_watches, true),
    ]
    .into_iter()
    .filter_map(|(value, output)| {
        value
            .filter(|value| !value.is_empty())
            .map(|value| (value, output))
    }) {
        match watches(value) {
            Ok(values) => {
                for value in values {
                    let path = absolute(cwd, &value.path);
                    paths.insert(path.clone(), WatchSource::DirenvWatch);
                    if is_output || output_watches.is_none() {
                        declared.push((path, value.modtime, value.exists));
                    }
                }
            }
            Err(_) => complete = false,
        }
    }
    if paths.len() > MAX_PATHS {
        complete = false;
    }
    let mut budget = MAX_HASH_BYTES;
    let mut result = Vec::new();
    for (path, source) in paths.into_iter().take(MAX_PATHS) {
        if path.as_os_str().as_bytes().len() > 4096 {
            complete = false;
            continue;
        }
        let observed = match fingerprint(&path, source, &mut budget) {
            Ok(value) => value,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let mut parent = path.parent().unwrap_or(Path::new("/")).to_path_buf();
        while !parent.is_dir() {
            if !parent.pop() {
                break;
            }
        }
        result.push(WatchInput {
            path,
            source,
            watch_parent: parent,
            fingerprint: observed,
        });
    }
    // Output watches record second-resolution input times. Refuse to cache a
    // version that direnv already says is stale, including changes during export.
    for (path, modified, exists) in declared {
        if let Some(input) = result.iter().find(|input| input.path == path) {
            if input.fingerprint.target.is_some() != exists
                || input.fingerprint.target.as_ref().is_some_and(|stamp| {
                    stamp.modified_seconds.max(
                        input
                            .fingerprint
                            .link
                            .as_ref()
                            .map_or(i64::MIN, |link| link.modified_seconds),
                    ) != modified
                })
            {
                complete = false;
                consistent = false;
            }
            if started.is_some_and(|started| {
                fs::metadata(&path)
                    .ok()
                    .and_then(|metadata| metadata.modified().ok())
                    .is_some_and(|modified| modified > started)
            }) {
                complete = false;
                consistent = false;
            }
        } else {
            complete = false;
            consistent = false;
        }
    }
    InputMetadata {
        paths: result,
        complete,
        consistent,
    }
}
fn fingerprint(
    path: &Path,
    source: WatchSource,
    budget: &mut usize,
) -> Result<Fingerprint, Failure> {
    let link = match fs::symlink_metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(Failure::io(error)),
    };
    let target = match fs::metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(Failure::io(error)),
    };
    let content_hash = if source != WatchSource::Executable
        && target.as_ref().is_some_and(|metadata| metadata.is_file())
    {
        let length = target.as_ref().unwrap().len();
        if length > MAX_FILE as u64 || length > *budget as u64 {
            return Err(Failure::new(FailureKind::WatchLimit));
        }
        let file = fs::File::open(path).map_err(Failure::io)?;
        let mut bytes = Vec::new();
        file.take(length + 1)
            .read_to_end(&mut bytes)
            .map_err(Failure::io)?;
        if bytes.len() != length as usize {
            return Err(Failure::new(FailureKind::InputsChanged));
        }
        *budget -= bytes.len();
        Some(Sha256::digest(&bytes).into())
    } else {
        None
    };
    Ok(Fingerprint {
        link: link.as_ref().map(FileStamp::new),
        target: target.as_ref().map(FileStamp::new),
        content_hash,
    })
}
