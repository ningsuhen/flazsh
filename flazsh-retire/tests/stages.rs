use flazsh_history::History;
use flazsh_retire::edit::retire;
use flazsh_retire::engine::{Engine, Layout, Stage};
use flazsh_retire::import::parse_histfile;
use flazsh_retire::probe::Probe;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

#[test]
fn retire_comments_lines_and_keeps_blocks_valid() {
    let text = "source ~/z/zsh-autosuggestions.zsh\nif [[ -r ~/h ]]; then\n  source ~/zsh-history-substring-search.zsh\nfi\nPROMPT=x";
    let edit = retire(text, true);
    assert_eq!(edit.changed, [1, 3]);
    assert!(edit
        .text
        .starts_with(": # flazsh-retired: source ~/z/zsh-autosuggestions.zsh\n"));
    assert!(
        edit.text.ends_with("fi\nPROMPT=x"),
        "no trailing newline invented"
    );
    let list = retire(
        "zsh-users/zsh-autosuggestions kind:defer\nzsh-users/zsh-syntax-highlighting\n",
        false,
    );
    assert_eq!(list.text, "# flazsh-retired: zsh-users/zsh-autosuggestions kind:defer\nzsh-users/zsh-syntax-highlighting\n");
}

#[test]
fn retire_edits_plugin_arrays_and_leaves_multiline_statements_to_the_user() {
    let omz = retire("plugins=(git zsh-autosuggestions docker)\n", true);
    assert_eq!(omz.text, "plugins=(git  docker)\n");
    let spread = retire("plugins=(\n  git\n  gitstatus\n  docker # keep\n)\n", true);
    assert_eq!(spread.text, "plugins=(\n  git\n  \n  docker # keep\n)\n");
    let zinit = retire("zinit wait lucid for \\\n  zsh-users/zsh-autosuggestions \\\n  zsh-users/zsh-syntax-highlighting\n", true);
    assert!(zinit.changed.is_empty() && zinit.manual == [2]);
    assert_eq!(
        retire("# zsh-autosuggestions is great\n", true).changed,
        Vec::<usize>::new()
    );
}

#[test]
fn histfile_parses_plain_extended_and_multiline_entries() {
    let entries = parse_histfile(b": 100:2;ls -l\n: 101:0;echo a \\\nb\nplain\n");
    let seen: Vec<(&[u8], i64, i64)> = entries
        .iter()
        .map(|e| (e.command.as_slice(), e.started, e.duration))
        .collect();
    assert_eq!(
        seen,
        [
            (&b"ls -l"[..], 100, 2),
            (&b"echo a \nb"[..], 101, 0),
            (&b"plain"[..], 0, 0)
        ]
    );
}

#[test]
fn histfile_undoes_zsh_metafied_bytes_so_non_ascii_commands_import_intact() {
    // The bytes zsh 5.9 wrote for these commands: it stores 0x83..=0xa2 as Meta (0x83) and the
    // byte XOR 32, which hits UTF-8 continuation bytes.
    let file = b": 7:0;echo a \xe2\x83\xa6\x83\xb2 b\n\
: 8:0;echo caf\xc3\xa9 \xe6\x83\xb7\xa5\xe6\x83\xbc\xac\xe8\xaa\x83\xbe\n\
: 9:0;echo \xf0\x83\xbf\x83\xba\x80 done \\\nnext\n";
    let commands: Vec<String> = parse_histfile(file)
        .into_iter()
        .map(|entry| String::from_utf8(entry.command).unwrap())
        .collect();
    assert_eq!(
        commands,
        ["echo a → b", "echo café 日本語", "echo 🚀 done \nnext"]
    );
    // A lone Meta at the end of a line is kept, not dropped.
    assert_eq!(parse_histfile(b"x\x83\n")[0].command, b"x\x83");
}

struct FakeProbe(bool);
impl Probe for FakeProbe {
    fn daemon_reachable(&self) -> bool {
        self.0
    }
}

struct Home {
    root: PathBuf,
    layout: Layout,
}

const HISTFILE: &str = ": 1700000000:0;git status\n: 1700000001:0;make test\n";

impl Home {
    /// A throwaway home holding `files` in the config directory (`zdot` selects $ZDOTDIR).
    fn new(name: &str, zdot: bool, files: &[(&str, &str)]) -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("retire-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let dir = if zdot {
            home.join(".config/zsh")
        } else {
            home.clone()
        };
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(home.join(".local/share/flazsh")).unwrap();
        for (file, text) in files {
            fs::write(dir.join(file), text).unwrap();
        }
        fs::write(dir.join(".zsh_history"), HISTFILE).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let home = root.join("home");
        let mut layout = Layout::for_home(home.clone());
        layout.zdotdir = zdot.then(|| home.join(".config/zsh"));
        // The daemon's database already exists and holds one command of its own.
        let db = History::open(home.join(".local/share/flazsh/history.db")).unwrap();
        db.connection().execute_batch("INSERT INTO commands(argv) VALUES ('existing'); INSERT INTO places(host,dir) VALUES ('h','/d'); INSERT INTO history(session,command_id,place_id,start_time) VALUES (1,1,1,5);").unwrap();
        Self { root, layout }
    }
    fn dir(&self) -> PathBuf {
        self.layout
            .zdotdir
            .clone()
            .unwrap_or_else(|| self.layout.home.clone())
    }
    fn engine(&self, daemon: bool, execute: bool) -> Engine {
        Engine::new(self.layout.clone(), Box::new(FakeProbe(daemon)), execute)
    }
    fn run(&self, stage: Stage) -> flazsh_retire::engine::Report {
        let report = self.engine(true, true).apply(stage).unwrap();
        assert!(!report.blocked, "{:?}", report.lines);
        report
    }
    /// Config files by bytes; the manifest/backups and the history database are compared separately.
    fn tree(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    walk(&path, out);
                } else if meta.is_symlink() {
                    out.insert(
                        path.clone(),
                        fs::read_link(&path)
                            .unwrap()
                            .into_os_string()
                            .into_encoded_bytes(),
                    );
                } else if path
                    .extension()
                    .is_none_or(|e| e != "db" && e != "shm" && e != "wal")
                {
                    out.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.layout.home, &mut out);
        out.retain(|p, _| !p.starts_with(self.layout.home.join(".local/state")));
        out
    }
    fn commands(&self) -> Vec<String> {
        let db = History::open_readonly(self.layout.home.join(".local/share/flazsh/history.db"))
            .unwrap();
        let mut statement = db
            .connection()
            .prepare("SELECT argv FROM commands ORDER BY id")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// backup, import, disable, then rollback: config bytes and history return exactly.
fn full_cycle(home: &Home, expect_edited: &str) {
    let before = home.tree();
    home.run(Stage::Backup);
    home.run(Stage::Import);
    assert_eq!(home.commands(), ["existing", "git status", "make test"]);
    home.run(Stage::Disable);
    let rc = fs::read_to_string(home.dir().join(".zshrc")).unwrap();
    assert!(rc.contains(expect_edited), "{rc}");
    assert!(Command::new("zsh")
        .arg("-n")
        .arg(home.dir().join(".zshrc"))
        .status()
        .unwrap()
        .success());
    assert_ne!(home.tree(), before);
    home.engine(true, true).rollback().unwrap();
    assert_eq!(home.tree(), before, "rollback must restore every byte");
    assert_eq!(home.commands(), ["existing"]);
    // Backups stay, and the stages are armed again.
    assert!(home
        .layout
        .home
        .join(".local/state/flazsh-retire/backups")
        .exists());
    home.run(Stage::Import);
    assert_eq!(home.commands().len(), 3);
}
use std::process::Command;

#[test]
fn vanilla_setup() {
    let home = Home::new(
        "vanilla",
        false,
        &[(
            ".zshrc",
            "source ~/.zsh/zsh-autosuggestions/zsh-autosuggestions.zsh\nPROMPT='%~ '\n",
        )],
    );
    full_cycle(&home, ": # flazsh-retired: source");
}

#[test]
fn oh_my_zsh_setup() {
    let home = Home::new("omz", false, &[(".zshrc", "export ZSH=$HOME/.oh-my-zsh\nplugins=(git zsh-autosuggestions)\nsource $ZSH/oh-my-zsh.sh\n"), (".zshenv", "export A=1")]);
    full_cycle(&home, "plugins=(git )");
}

#[test]
fn zinit_setup() {
    let home = Home::new("zinit", false, &[(".zshrc", "source ~/.local/share/zinit/zinit.git/zinit.zsh\nzinit light zsh-users/zsh-history-substring-search\nzinit light zsh-users/zsh-syntax-highlighting\n")]);
    full_cycle(
        &home,
        ": # flazsh-retired: zinit light zsh-users/zsh-history",
    );
}

#[test]
fn antidote_plugin_list_and_zdotdir() {
    let home = Home::new(
        "zdotdir",
        true,
        &[
            (
                ".zshrc",
                "source ${ZDOTDIR:-~}/.antidote/antidote.zsh\nantidote load\n",
            ),
            (
                ".zsh_plugins.txt",
                "zsh-users/zsh-autosuggestions\nzsh-users/zsh-syntax-highlighting\n",
            ),
        ],
    );
    fs::write(home.layout.home.join(".zshrc"), "decoy\n").unwrap();
    full_cycle(&home, "antidote load");
    assert_eq!(
        fs::read_to_string(home.layout.home.join(".zshrc")).unwrap(),
        "decoy\n"
    );
    assert!(fs::read_to_string(home.dir().join(".zsh_plugins.txt"))
        .unwrap()
        .contains("zsh-syntax-highlighting"));
}

#[test]
fn a_symlinked_zshrc_is_reported_and_never_edited_through() {
    let home = Home::new("symlink", false, &[]);
    let managed = home.root.join("dotfiles");
    fs::create_dir_all(&managed).unwrap();
    let target = managed.join("zshrc");
    fs::write(&target, "source ~/zsh-autosuggestions.zsh\n").unwrap();
    symlink(&target, home.layout.home.join(".zshrc")).unwrap();
    let before = home.tree();
    assert!(home
        .engine(true, false)
        .plan()
        .lines
        .join("\n")
        .contains("is a symlink"));
    home.run(Stage::Backup);
    let report = home.run(Stage::Disable);
    assert!(
        report.lines.join("\n").contains("is a symlink"),
        "{:?}",
        report.lines
    );
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "source ~/zsh-autosuggestions.zsh\n"
    );
    assert!(fs::symlink_metadata(home.layout.home.join(".zshrc"))
        .unwrap()
        .is_symlink());
    home.engine(true, true).rollback().unwrap();
    assert_eq!(home.tree(), before);
}

#[test]
fn histfile_location_comes_from_the_config_and_histdb_is_imported_without_duplicates() {
    let home = Home::new("histdb", false, &[(".zshrc", "HISTFILE=\"$HOME/.hist\"\n")]);
    fs::write(
        home.layout.home.join(".hist"),
        ": 1700000000:0;git status\n: 1700000009:0;only in file\n",
    )
    .unwrap();
    fs::write(home.layout.home.join(".zsh_history"), "ignored\n").unwrap();
    fs::create_dir_all(home.layout.home.join(".histdb")).unwrap();
    let db = rusqlite::Connection::open(home.layout.home.join(".histdb/zsh-history.db")).unwrap();
    db.execute_batch("CREATE TABLE commands(id INTEGER PRIMARY KEY, argv TEXT); CREATE TABLE places(id INTEGER PRIMARY KEY, host TEXT, dir TEXT); CREATE TABLE history(id INTEGER PRIMARY KEY, session INT, command_id INT, place_id INT, exit_status INT, start_time INT, duration INT); INSERT INTO commands VALUES (1,'git status'); INSERT INTO places VALUES (1,'laptop','/src'); INSERT INTO history VALUES (1,1,1,1,0,1700000000,3);").unwrap();
    drop(db);
    home.run(Stage::Backup);
    home.run(Stage::Import);
    assert_eq!(home.commands(), ["existing", "git status", "only in file"]);
    let db =
        History::open_readonly(home.layout.home.join(".local/share/flazsh/history.db")).unwrap();
    let place: String = db.connection().query_row("SELECT p.host FROM history h JOIN places p ON p.id=h.place_id JOIN commands c ON c.id=h.command_id WHERE c.argv='git status'", [], |r| r.get(0)).unwrap();
    assert_eq!(
        place, "laptop",
        "the histdb row wins over the file's duplicate"
    );
    // A one-time import: a second one is refused until rolled back.
    assert!(
        home.engine(true, true)
            .apply(Stage::Import)
            .unwrap()
            .blocked
    );
}

#[test]
fn a_histdb_that_is_flazshs_own_database_is_not_imported_into_itself() {
    let mut home = Home::new("samefile", false, &[(".zshrc", "PROMPT=x\n")]);
    // flazsh keeps the histdb schema, so `$HISTDB_FILE` and `$FLAZSH_HISTORY_DB` can be one
    // file; here the first reaches it through a symlink.
    let database = home.layout.home.join(".local/share/flazsh/history.db");
    fs::create_dir_all(home.layout.home.join(".histdb")).unwrap();
    symlink(&database, home.layout.home.join(".histdb/zsh-history.db")).unwrap();
    home.layout.database = Some(database.clone());
    home.run(Stage::Backup);
    home.run(Stage::Import);
    assert_eq!(home.commands(), ["existing", "git status", "make test"]);
    let rows: i64 = History::open_readonly(&database)
        .unwrap()
        .connection()
        .query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 3, "the database's own row was appended to itself");
}

#[test]
fn stages_are_gated_ordered_and_dry_by_default() {
    let home = Home::new(
        "gates",
        false,
        &[(".zshrc", "source ~/zsh-autosuggestions.zsh\n")],
    );
    // Nothing runs before a verified backup, even with --execute.
    assert!(
        home.engine(true, true)
            .apply(Stage::Import)
            .unwrap()
            .blocked
    );
    assert!(
        home.engine(true, true)
            .apply(Stage::Disable)
            .unwrap()
            .blocked
    );
    // Dry runs write nothing: not even the state directory.
    let before = home.tree();
    home.engine(true, false).apply(Stage::Backup).unwrap();
    assert!(home
        .engine(true, false)
        .plan()
        .lines
        .join("\n")
        .contains("not ready"));
    assert!(!home.layout.home.join(".local/state").exists());
    assert_eq!(home.tree(), before);
    home.run(Stage::Backup);
    // An unreachable daemon blocks disable; an edit since the backup does too.
    assert!(
        home.engine(false, true)
            .apply(Stage::Disable)
            .unwrap()
            .blocked
    );
    fs::write(
        home.dir().join(".zshrc"),
        "source ~/zsh-autosuggestions.zsh\n# edited\n",
    )
    .unwrap();
    assert!(
        home.engine(true, true)
            .apply(Stage::Disable)
            .unwrap()
            .blocked
    );
    // Rollback refuses to overwrite a file edited after disable.
    fs::write(
        home.dir().join(".zshrc"),
        "source ~/zsh-autosuggestions.zsh\n",
    )
    .unwrap();
    home.run(Stage::Backup);
    home.run(Stage::Disable);
    fs::write(home.dir().join(".zshrc"), "mine\n").unwrap();
    assert!(home.engine(true, true).rollback().unwrap().blocked);
    assert_eq!(
        fs::read_to_string(home.dir().join(".zshrc")).unwrap(),
        "mine\n"
    );
}

#[test]
fn help_exits_zero() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_flazsh-retire"))
        .arg("--help")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("usage: flazsh-retire"));
    let bin = env!("CARGO_BIN_EXE_flazsh-retire");
    let version = std::process::Command::new(bin)
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(version.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("flazsh-retire {}", env!("CARGO_PKG_VERSION"))
    );
    let bad = std::process::Command::new(bin)
        .arg("no-such-command")
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    let err = String::from_utf8_lossy(&bad.stderr);
    assert!(err.starts_with("usage: flazsh-retire"), "{err}");
}
