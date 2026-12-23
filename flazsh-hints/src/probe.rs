//! Bounded reads of the machine: executables on PATH, one directory, git refs
//! as files, the Homebrew name index. Never a fork; every read has a cap.

use crate::text::{Closest, MAX_WORD};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Names read once at start-up (the PATH scan).
const MAX_ENTRIES: usize = 4096;
/// One probe per command: at most this many entries, directories and wall time.
/// Past any of them the probe reports nothing, never a partial list.
const MAX_READS: usize = 2048;
const MAX_DIRS: usize = 256;
/// Unit tests run unoptimised on a loaded machine, so they get a budget that
/// only the count caps can exceed in practice.
const PROBE_BUDGET: Duration = if cfg!(test) {
    Duration::from_secs(5)
} else {
    Duration::from_millis(2)
};
/// Homebrew program-to-formula entries kept in memory (the real index: ~7k lines).
const MAX_BREW_ENTRIES: usize = 16_384;
const MAX_FILE: u64 = 1024 * 1024;
const MAX_ASCENT: usize = 32;

/// The budget of one probe.
struct Reads {
    entries: usize,
    dirs: usize,
    deadline: Instant,
}

impl Reads {
    fn new() -> Self {
        Self {
            entries: 0,
            dirs: 0,
            deadline: Instant::now() + PROBE_BUDGET,
        }
    }

    fn over(&self) -> bool {
        self.entries > MAX_READS || self.dirs > MAX_DIRS || Instant::now() > self.deadline
    }

    /// Open a directory; `None` when it cannot be read or the budget is spent.
    fn open(&mut self, directory: &Path) -> Option<std::fs::ReadDir> {
        self.dirs += 1;
        if self.over() {
            return None;
        }
        std::fs::read_dir(directory).ok()
    }
}

/// A file read whole. Larger than the cap is no answer at all: a cut list misleads.
fn read_small(file: &Path) -> Option<Vec<u8>> {
    read_capped(file, MAX_FILE + 1).filter(|bytes| bytes.len() as u64 <= MAX_FILE)
}

/// Names of the executables on PATH: one sorted arena, a few bytes a name.
#[derive(Debug, Default)]
pub struct PathIndex {
    names: Vec<u8>,
    starts: Vec<u32>,
}

impl PathIndex {
    /// Build the index from the executables in each absolute directory of `path`.
    pub fn scan(path: &OsStr) -> Self {
        let mut found: Vec<Vec<u8>> = Vec::new();
        for directory in std::env::split_paths(path).filter(|directory| directory.is_absolute()) {
            let Ok(entries) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten().take(MAX_ENTRIES) {
                let name = entry.file_name().into_vec();
                // Symlinks count: resolving each one would cost a stat per entry.
                let runnable = entry.file_type().is_ok_and(|kind| {
                    kind.is_symlink()
                        || (kind.is_file()
                            && entry
                                .metadata()
                                .is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0))
                });
                if runnable && name.len() <= MAX_WORD && !name.contains(&b'\n') {
                    found.push(name);
                }
            }
        }
        Self::from_names(found)
    }

    /// Build the index from names, sorted and deduplicated.
    pub fn from_names(mut found: Vec<Vec<u8>>) -> Self {
        found.sort_unstable();
        found.dedup();
        let mut index = Self::default();
        for name in found {
            index.starts.push(index.names.len() as u32);
            index.names.extend_from_slice(&name);
        }
        index.names.shrink_to_fit();
        index.starts.shrink_to_fit();
        index
    }

    fn name(&self, at: usize) -> &[u8] {
        let start = self.starts[at] as usize;
        let end = self
            .starts
            .get(at + 1)
            .map_or(self.names.len(), |next| *next as usize);
        &self.names[start..end]
    }

    /// Whether an executable of this name is on the path.
    pub fn contains(&self, name: &[u8]) -> bool {
        let (mut low, mut high) = (0, self.starts.len());
        while low < high {
            let middle = (low + high) / 2;
            match self.name(middle).cmp(name) {
                std::cmp::Ordering::Equal => return true,
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
            }
        }
        false
    }

    /// All names in sorted order.
    pub fn names(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.starts.len()).map(|at| self.name(at))
    }

    /// Number of names.
    pub fn len(&self) -> usize {
        self.starts.len()
    }

    /// Whether the index has no names.
    pub fn is_empty(&self) -> bool {
        self.starts.is_empty()
    }
}

fn path(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

fn read_capped(file: &Path, limit: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(file)
        .ok()?
        .take(limit)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

/// What a path names on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Nothing exists there.
    Missing,
    /// A directory.
    Directory,
    /// A file.
    File {
        /// Whether any execute bit is set.
        executable: bool,
    },
}

/// What a word names, relative to the directory the command ran in.
pub fn kind(cwd: &[u8], word: &[u8]) -> Kind {
    match std::fs::metadata(path(cwd).join(path(word))) {
        Ok(meta) if meta.is_dir() => Kind::Directory,
        Ok(meta) => Kind::File {
            executable: meta.permissions().mode() & 0o111 != 0,
        },
        Err(_) => Kind::Missing,
    }
}

/// A path whose first missing part is a typo of an entry that exists: the
/// corrected paths, closest first. One directory read.
pub fn repair_path(cwd: &[u8], word: &[u8]) -> Vec<Vec<u8>> {
    let whole = path(cwd).join(path(word));
    if whole.symlink_metadata().is_ok() {
        return Vec::new();
    }
    let mut reads = Reads::new();
    let mut parent = if word.starts_with(b"/") {
        PathBuf::from("/")
    } else {
        path(cwd).to_path_buf()
    };
    let mut at = 0;
    while at < word.len() {
        if word[at] == b'/' {
            at += 1;
            continue;
        }
        let end = word[at..]
            .iter()
            .position(|byte| *byte == b'/')
            .map_or(word.len(), |slash| at + slash);
        let part = &word[at..end];
        let next = parent.join(path(part));
        if next.symlink_metadata().is_ok() {
            parent = next;
            at = end;
            continue;
        }
        if matches!(part, b"." | b"..") {
            return Vec::new();
        }
        let Some(entries) = reads.open(&parent) else {
            return Vec::new();
        };
        let mut closest = Closest::new(part);
        for entry in entries.flatten() {
            reads.entries += 1;
            if reads.over() {
                return Vec::new();
            }
            closest.offer(entry.file_name().as_bytes(), 0);
        }
        return closest
            .decisive()
            .map(|name| [&word[..at], name.as_slice(), &word[end..]].concat())
            .into_iter()
            .collect();
    }
    Vec::new()
}

/// The repository's git directory and the directory its refs live in.
fn git_directories(cwd: &[u8]) -> Option<(PathBuf, PathBuf)> {
    let mut directory = path(cwd).to_path_buf();
    for _ in 0..MAX_ASCENT {
        let dot = directory.join(".git");
        if let Ok(meta) = dot.symlink_metadata() {
            let git = if meta.is_dir() {
                dot
            } else {
                // A worktree: `.git` is a file naming its private directory.
                let text = read_capped(&dot, 4096)?;
                let target = text.strip_prefix(b"gitdir: ")?.trim_ascii_end();
                directory.join(path(target))
            };
            let common = match read_capped(&git.join("commondir"), 4096) {
                Some(text) => git.join(path(text.trim_ascii_end())),
                None => git.clone(),
            };
            return Some((git, common));
        }
        if !directory.pop() {
            return None;
        }
    }
    None
}

fn loose_refs(
    reads: &mut Reads,
    directory: &Path,
    prefix: &mut Vec<u8>,
    depth: usize,
    out: &mut Vec<Vec<u8>>,
) {
    let Some(entries) = reads.open(directory) else {
        return;
    };
    for entry in entries.flatten() {
        reads.entries += 1;
        if reads.over() || out.len() >= MAX_ENTRIES {
            return;
        }
        let name = entry.file_name();
        let length = prefix.len();
        prefix.extend_from_slice(name.as_bytes());
        match entry.file_type() {
            Ok(kind) if kind.is_dir() && depth > 0 => {
                prefix.push(b'/');
                loose_refs(reads, &entry.path(), prefix, depth - 1, out);
            }
            Ok(kind) if kind.is_file() => out.push(prefix.clone()),
            _ => {}
        }
        prefix.truncate(length);
    }
}

/// Branch names read from the repository's files: local heads, then the names
/// remote branches would get. `None` outside a repository, or when the local
/// heads were not all read within budget. Remote names are dropped, not
/// listed partially, when their own budget runs out.
pub fn branches(cwd: &[u8]) -> Option<Vec<Vec<u8>>> {
    let (_, common) = git_directories(cwd)?;
    let mut heads = Reads::new();
    let mut names = Vec::new();
    loose_refs(
        &mut heads,
        &common.join("refs/heads"),
        &mut Vec::new(),
        4,
        &mut names,
    );
    if heads.over() {
        return None;
    }
    let mut remote_reads = Reads::new();
    let mut remote = Vec::new();
    if let Some(remotes) = remote_reads.open(&common.join("refs/remotes")) {
        for entry in remotes.flatten().take(16) {
            loose_refs(
                &mut remote_reads,
                &entry.path(),
                &mut Vec::new(),
                4,
                &mut remote,
            );
        }
    }
    if remote_reads.over() {
        remote.clear();
    }
    if let Some(packed) = read_small(&common.join("packed-refs")) {
        for line in packed.split(|byte| *byte == b'\n') {
            if names.len() + remote.len() >= MAX_ENTRIES {
                break;
            }
            let Some(name) = line.splitn(2, |byte| *byte == b' ').nth(1) else {
                continue;
            };
            if let Some(head) = name.strip_prefix(b"refs/heads/") {
                names.push(head.to_vec());
            } else if let Some(tracked) = name.strip_prefix(b"refs/remotes/") {
                if let Some(slash) = tracked.iter().position(|byte| *byte == b'/') {
                    remote.push(tracked[slash + 1..].to_vec());
                }
            }
        }
    }
    names.extend(remote.into_iter().filter(|name| name != b"HEAD"));
    names.retain(|name| name.len() <= MAX_WORD);
    Some(names)
}

/// Where Homebrew keeps its downloaded name lists.
fn brew_cache(home: &Path) -> PathBuf {
    match std::env::var_os("HOMEBREW_CACHE") {
        Some(cache) => PathBuf::from(cache),
        None if cfg!(target_os = "macos") => home.join("Library/Caches/Homebrew"),
        None => home.join(".cache/Homebrew"),
    }
    .join("api")
}

/// The Homebrew formula that would install this program, from the lists brew
/// already keeps on disk.
pub fn brew_formula(home: &Path, program: &[u8]) -> Option<Vec<u8>> {
    brew_index(home)?
        .get(program)
        .map(|formula| formula.to_vec())
}

type BrewIndex = HashMap<Box<[u8]>, Box<[u8]>>;

struct BrewCache {
    file: PathBuf,
    modified: Option<SystemTime>,
    index: Arc<BrewIndex>,
}

/// The last index read. A command that misses the index would otherwise parse
/// the whole file again; the file's modification time says when to reread it.
static BREW: Mutex<Option<BrewCache>> = Mutex::new(None);

fn brew_index(home: &Path) -> Option<Arc<BrewIndex>> {
    let cache = brew_cache(home);
    let executables = cache.join("internal/executables.txt");
    let (file, from_executables) = if executables.is_file() {
        (executables, true)
    } else {
        (cache.join("formula_names.txt"), false)
    };
    let modified = std::fs::metadata(&file).ok()?.modified().ok();
    let mut slot = BREW.lock().ok()?;
    if let Some(known) = slot.as_ref() {
        if known.file == file && known.modified == modified {
            return Some(Arc::clone(&known.index));
        }
    }
    let index = Arc::new(parse_brew(&file, from_executables)?);
    *slot = Some(BrewCache {
        file,
        modified,
        index: Arc::clone(&index),
    });
    Some(index)
}

/// `executables.txt` has one line per formula, `name:program program ...`;
/// `formula_names.txt` has a formula name per line, which is also its program.
fn parse_brew(file: &Path, from_executables: bool) -> Option<BrewIndex> {
    let text = read_small(file)?;
    let mut index = BrewIndex::new();
    for line in text.split(|byte| *byte == b'\n') {
        if index.len() >= MAX_BREW_ENTRIES {
            break;
        }
        if !from_executables {
            if !line.is_empty() {
                index.entry(line.into()).or_insert_with(|| line.into());
            }
            continue;
        }
        let mut halves = line.splitn(2, |byte| *byte == b':');
        let (Some(formula), Some(programs)) = (halves.next(), halves.next()) else {
            continue;
        };
        let formula = formula
            .split(|byte| *byte == b'(')
            .next()
            .unwrap_or_default();
        for program in programs
            .split(|byte| *byte == b' ')
            .filter(|p| !p.is_empty())
        {
            index
                .entry(program.into())
                .or_insert_with(|| formula.into());
        }
    }
    Some(index)
}

/// The user's home directory from `HOME`, if set and non-empty.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// The `PATH` value, empty when unset.
pub fn search_path() -> OsString {
    std::env::var_os("PATH").unwrap_or_default()
}

/// A scratch directory for this crate's tests, under the repository's `.tmp`.
#[cfg(test)]
pub(crate) fn scratch(name: &str) -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../.tmp")
        .join(format!("hints-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory.canonicalize().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(path: &Path) -> Vec<u8> {
        path.as_os_str().as_bytes().to_vec()
    }

    #[test]
    fn path_index_finds_names_by_binary_search() {
        let root = scratch("path");
        for (name, mode) in [("git", 0o755), ("grep", 0o755), ("notes.txt", 0o644)] {
            std::fs::write(root.join(name), "").unwrap();
            std::fs::set_permissions(root.join(name), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
        let index = PathIndex::scan(root.as_os_str());
        assert_eq!(
            index.names().collect::<Vec<_>>(),
            [b"git".as_slice(), b"grep"]
        );
        assert!(index.contains(b"grep") && !index.contains(b"notes.txt") && !index.contains(b"gi"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_misspelt_path_part_is_repaired_from_one_directory_read() {
        let root = scratch("repair");
        std::fs::create_dir_all(root.join("src/components/ui")).unwrap();
        std::fs::write(root.join("README.md"), "").unwrap();
        let cwd = bytes(&root);
        assert_eq!(
            repair_path(&cwd, b"src/compnents"),
            [b"src/components".to_vec()]
        );
        assert_eq!(
            repair_path(&cwd, b"src/compnents/ui/"),
            [b"src/components/ui/".to_vec()]
        );
        assert_eq!(repair_path(&cwd, b"READEM.md"), [b"README.md".to_vec()]);
        assert!(repair_path(&cwd, b"src/components").is_empty());
        assert!(repair_path(&cwd, b"nothing/like/it").is_empty());
        let absolute = [cwd.as_slice(), b"/scr"].concat();
        assert_eq!(
            repair_path(b"/", &absolute),
            [[cwd.as_slice(), b"/src"].concat()]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn branches_come_from_loose_and_packed_refs_and_from_a_worktree() {
        let root = scratch("refs");
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("refs/heads/feat")).unwrap();
        std::fs::create_dir_all(git.join("refs/remotes/origin")).unwrap();
        std::fs::write(git.join("refs/heads/main"), "0\n").unwrap();
        std::fs::write(git.join("refs/heads/feat/login"), "0\n").unwrap();
        std::fs::write(git.join("refs/remotes/origin/HEAD"), "ref\n").unwrap();
        std::fs::write(git.join("refs/remotes/origin/release"), "0\n").unwrap();
        std::fs::write(
            git.join("packed-refs"),
            "# pack-refs with: peeled\n0 refs/heads/old\n0 refs/remotes/origin/staging\n0 refs/tags/v1\n",
        )
        .unwrap();
        let mut names = branches(&bytes(&root.join("deep"))).unwrap();
        names.sort();
        let expected = ["feat/login", "main", "old", "release", "staging"];
        assert_eq!(names, expected.map(|name| name.as_bytes().to_vec()));

        let tree = root.join("tree");
        std::fs::create_dir_all(git.join("worktrees/tree")).unwrap();
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(git.join("worktrees/tree/commondir"), "../..\n").unwrap();
        std::fs::write(tree.join(".git"), "gitdir: ../.git/worktrees/tree\n").unwrap();
        assert_eq!(branches(&bytes(&tree)).unwrap().len(), expected.len());
        assert!(branches(b"/").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_over_budget_remote_listing_is_dropped_whole() {
        let root = scratch("refs-budget");
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::write(git.join("refs/heads/main"), "0\n").unwrap();
        for at in 0..(MAX_DIRS + 40) {
            let dir = git.join(format!("refs/remotes/origin/b{at}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("x"), "0\n").unwrap();
        }
        assert_eq!(branches(&bytes(&root)).unwrap(), [b"main".to_vec()]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn brew_names_the_formula_that_ships_a_program() {
        let root = scratch("brew");
        let api = brew_cache(&root);
        std::fs::create_dir_all(api.join("internal")).unwrap();
        std::fs::write(api.join("formula_names.txt"), "jq\nripgrep\n").unwrap();
        if std::env::var_os("HOMEBREW_CACHE").is_none() {
            assert_eq!(brew_formula(&root, b"jq"), Some(b"jq".to_vec()));
            assert_eq!(brew_formula(&root, b"rg"), None);
            std::fs::write(
                api.join("internal/executables.txt"),
                "jq:jq\nripgrep(14.1):rg\n",
            )
            .unwrap();
            assert_eq!(brew_formula(&root, b"rg"), Some(b"ripgrep".to_vec()));
            assert_eq!(brew_formula(&root, b"nothing"), None);
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
