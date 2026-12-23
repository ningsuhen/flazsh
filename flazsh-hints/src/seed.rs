//! Words the machine already names, read without running a command: man page
//! names (`prog-sub.1`) and executables named `prog-sub` on PATH. A seed says a
//! word exists, not that the user means it, so it ranks below everything
//! personal: it vetoes a fix of itself and offers a target only when alone.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

/// Programs and words kept, in total. Bounds memory whatever the machine holds.
const MAX_PROGRAMS: usize = 256;
const MAX_WORDS: usize = 512;
/// Directory entries read per directory.
const MAX_ENTRIES: usize = 4096;
/// Longest subcommand name taken from a file name.
const MAX_WORD: usize = 32;

/// Words the machine itself names, such as subcommands from man pages and PATH plugins, per program; bounded.
#[derive(Debug, Default)]
pub struct Seed {
    words: HashMap<Box<[u8]>, Vec<Box<[u8]>>>,
}

fn word(text: &[u8]) -> bool {
    !text.is_empty()
        && text.len() <= MAX_WORD
        && text[0].is_ascii_alphanumeric()
        && text
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

impl Seed {
    /// The subcommands the machine names for this program.
    pub fn subcommands(&self, program: &[u8]) -> impl Iterator<Item = &[u8]> {
        self.words
            .get(program)
            .into_iter()
            .flatten()
            .map(|word| word.as_ref())
    }

    /// The seed lists words for this program: the machine knows it.
    pub fn lists(&self, program: &[u8]) -> bool {
        self.words.contains_key(program)
    }

    /// Whether the seed lists this word as a subcommand of the program.
    pub fn knows(&self, program: &[u8], word: &[u8]) -> bool {
        self.subcommands(program).any(|known| known == word)
    }

    /// Programs and words held.
    pub fn size(&self) -> (usize, usize) {
        (self.words.len(), self.words.values().map(Vec::len).sum())
    }

    /// Heap held, estimated from the bytes stored plus a pointer-sized header
    /// per box and per vector: an estimate, not an allocator measurement.
    pub fn heap_bytes(&self) -> usize {
        const BOX: usize = 16;
        self.words
            .iter()
            .map(|(program, words)| {
                program.len() + BOX + 24 + words.iter().map(|word| word.len() + BOX).sum::<usize>()
            })
            .sum()
    }

    fn add(&mut self, program: &[u8], word_text: &[u8]) {
        if !word(word_text) || program.is_empty() {
            return;
        }
        if !self.words.contains_key(program) && self.words.len() >= MAX_PROGRAMS {
            return;
        }
        let known = self.words.entry(program.into()).or_default();
        if known.len() >= MAX_WORDS || known.iter().any(|old| old.as_ref() == word_text) {
            return;
        }
        known.push(word_text.into());
    }

    /// A seed of the given words, under the same bounds.
    pub fn of(programs: &[(&str, &[&str])]) -> Seed {
        let mut seed = Seed::default();
        for (program, words) in programs {
            for word_text in *words {
                seed.add(program.as_bytes(), word_text.as_bytes());
            }
        }
        seed
    }

    /// Fold another seed in, under the same bounds.
    pub fn merge(&mut self, other: Seed) {
        for (program, words) in other.words {
            for word_text in words {
                self.add(&program, &word_text);
            }
        }
    }

    /// Man pages `prog-sub.1` (or `.1.gz`) in `man1` under each directory.
    pub fn from_man(dirs: &[PathBuf]) -> Seed {
        let mut seed = Seed::default();
        for dir in dirs {
            let Ok(entries) = std::fs::read_dir(dir.join("man1")) else {
                continue;
            };
            for entry in entries.flatten().take(MAX_ENTRIES) {
                let name = entry.file_name();
                let name = name.as_bytes();
                let stem = name.strip_suffix(b".gz").unwrap_or(name);
                let Some(stem) = stem.strip_suffix(b".1") else {
                    continue;
                };
                seed.add_hyphenated(stem);
            }
        }
        seed
    }

    /// Executables named `prog-sub` in the directories of PATH (git-style
    /// plugins: `git-lfs`, `cargo-nextest`).
    pub fn from_path(path: &OsStr) -> Seed {
        let mut seed = Seed::default();
        for dir in std::env::split_paths(path).filter(|dir| dir.is_absolute()) {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten().take(MAX_ENTRIES) {
                let name = entry.file_name();
                let runnable = entry.file_type().is_ok_and(|kind| {
                    kind.is_symlink()
                        || (kind.is_file()
                            && entry
                                .metadata()
                                .is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0))
                });
                if runnable {
                    seed.add_hyphenated(name.as_bytes());
                }
            }
        }
        seed
    }

    /// `prog-sub` adds `sub` to `prog`, split at the first hyphen.
    fn add_hyphenated(&mut self, name: &[u8]) {
        if let Some(at) = name.iter().position(|byte| *byte == b'-') {
            let (program, rest) = (&name[..at], &name[at + 1..]);
            self.add(program, rest);
        }
    }
}

/// Where the standard man pages live. Per-keg Homebrew directories are left out:
/// there are too many of them to read at start-up.
pub const MAN_DIRS: &[&str] = &[
    "/usr/share/man",
    "/usr/local/share/man",
    "/opt/homebrew/share/man",
];

/// The man page directories searched, as paths.
pub fn man_dirs() -> Vec<PathBuf> {
    MAN_DIRS.iter().map(PathBuf::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::scratch;
    use std::path::Path;

    fn executable(path: &Path) {
        std::fs::write(path, "").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn man_pages_name_subcommands_gzipped_or_not() {
        let root = scratch("seed-man");
        let man1 = root.join("man1");
        std::fs::create_dir_all(&man1).unwrap();
        for name in [
            "git-lfs.1.gz",
            "git-status.1",
            "cargo-nextest.1",
            "README.1",
            "git.1",
        ] {
            std::fs::write(man1.join(name), "").unwrap();
        }
        let seed = Seed::from_man(std::slice::from_ref(&root));
        assert!(seed.knows(b"git", b"lfs"));
        assert!(seed.knows(b"git", b"status"));
        assert!(seed.knows(b"cargo", b"nextest"));
        assert!(!seed.knows(b"git", b"git"));
        assert_eq!(seed.subcommands(b"git").count(), 2);
        assert_eq!(seed.size(), (2, 3));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn path_plugins_are_executables_named_prog_sub() {
        let root = scratch("seed-path");
        executable(&root.join("git-lfs"));
        executable(&root.join("cargo-nextest"));
        std::fs::write(root.join("notes-tmp"), "").unwrap();
        std::fs::write(root.join("nodash"), "").unwrap();
        let seed = Seed::from_path(root.as_os_str());
        assert!(seed.knows(b"git", b"lfs"));
        assert!(seed.knows(b"cargo", b"nextest"));
        assert!(!seed.knows(b"notes", b"tmp"), "not executable");
        assert_eq!(seed.size().0, 2);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn merging_keeps_both_and_stays_bounded() {
        let root = scratch("seed-bounds");
        let man1 = root.join("man1");
        std::fs::create_dir_all(&man1).unwrap();
        for at in 0..(MAX_PROGRAMS + 20) {
            std::fs::write(man1.join(format!("tool{at}-run.1")), "").unwrap();
        }
        for at in 0..(MAX_WORDS + 20) {
            std::fs::write(man1.join(format!("wide-w{at}.1")), "").unwrap();
        }
        let seed = Seed::from_man(std::slice::from_ref(&root));
        let (programs, words) = seed.size();
        assert!(programs <= MAX_PROGRAMS, "{programs}");
        assert_eq!(seed.subcommands(b"wide").count(), MAX_WORDS);
        assert!(words <= MAX_PROGRAMS + MAX_WORDS, "{words}");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn merging_keeps_both_and_a_full_table_takes_no_more() {
        let mut seed = Seed::default();
        seed.add(b"git", b"status");
        let mut other = Seed::default();
        other.add(b"git", b"lfs");
        other.add(b"cargo", b"nextest");
        seed.merge(other);
        assert!(seed.knows(b"git", b"status"));
        assert!(seed.knows(b"git", b"lfs"));
        assert!(seed.knows(b"cargo", b"nextest"));

        let mut full = Seed::default();
        for at in 0..MAX_PROGRAMS {
            full.add(format!("p{at}").as_bytes(), b"w");
        }
        full.add(b"extra", b"w");
        assert_eq!(full.size().0, MAX_PROGRAMS);
        assert!(!full.knows(b"extra", b"w"));
    }

    #[test]
    fn a_missing_directory_is_no_seed() {
        assert_eq!(
            Seed::from_man(&[PathBuf::from("/nonexistent/flazsh-seed")]).size(),
            (0, 0)
        );
    }
}
