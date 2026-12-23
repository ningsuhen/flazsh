use crate::edit::{retire, Edit};
use crate::import::{self, Added, Entry};
use crate::probe::Probe;
use anyhow::{bail, Context, Result};
use flazsh_cutover::detect::config_dir;
use flazsh_cutover::sha256;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Where everything lives. Only `home` is required; the rest default from it.
#[derive(Debug, Clone)]
pub struct Layout {
    pub home: PathBuf,
    /// `$ZDOTDIR`; startup files are read from here, else from `home`.
    pub zdotdir: Option<PathBuf>,
    /// `$HISTFILE`, else the assignment in the startup files, else `.zsh_history`.
    pub histfile: Option<PathBuf>,
    /// A zsh-histdb database, else `~/.histdb/zsh-history.db` if present.
    pub histdb: Option<PathBuf>,
    /// flazsh's history database, else `~/.local/share/flazsh/history.db`.
    pub database: Option<PathBuf>,
}

const SHELL_FILES: &[&str] = &[".zshenv", ".zprofile", ".zshrc"];
const PLUGIN_LIST: &str = ".zsh_plugins.txt";

impl Layout {
    pub fn for_home(home: PathBuf) -> Self {
        Self {
            home,
            zdotdir: None,
            histfile: None,
            histdb: None,
            database: None,
        }
    }
    pub fn from_env() -> Result<Self> {
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        Ok(Self {
            home: var("HOME").context("HOME is not set")?,
            zdotdir: var("ZDOTDIR"),
            histfile: var("HISTFILE"),
            histdb: var("HISTDB_FILE"),
            database: var("FLAZSH_HISTORY_DB"),
        })
    }
    fn zdot(&self) -> PathBuf {
        config_dir(&self.home, self.zdotdir.as_deref())
    }
    fn histfile(&self) -> PathBuf {
        self.histfile
            .clone()
            .or_else(|| self.histfile_from_config())
            .unwrap_or_else(|| self.zdot().join(".zsh_history"))
    }
    /// A plain `HISTFILE=<path>` assignment; `$HOME`, `~` and `$ZDOTDIR` are expanded.
    fn histfile_from_config(&self) -> Option<PathBuf> {
        let zdot = self.zdot();
        let text = SHELL_FILES
            .iter()
            .filter_map(|n| fs::read_to_string(zdot.join(n)).ok())
            .collect::<String>();
        let value = text
            .lines()
            .rev()
            .find_map(|l| l.trim().strip_prefix("HISTFILE="))?;
        let value = value.trim_matches(['"', '\'']);
        let (home, zdot) = (self.home.to_str()?, zdot.to_str()?);
        let expanded = value
            .replace("${ZDOTDIR:-$HOME}", zdot)
            .replace("${ZDOTDIR}", zdot)
            .replace("$ZDOTDIR", zdot)
            .replace("${HOME}", home)
            .replace("$HOME", home);
        let expanded = match expanded.strip_prefix("~/") {
            Some(rest) => format!("{home}/{rest}"),
            None => expanded,
        };
        (!expanded.contains('$')).then(|| PathBuf::from(expanded))
    }
    fn histdb(&self) -> PathBuf {
        self.histdb
            .clone()
            .unwrap_or_else(|| self.home.join(".histdb/zsh-history.db"))
    }
    fn database(&self) -> PathBuf {
        self.database
            .clone()
            .unwrap_or_else(|| self.home.join(".local/share/flazsh/history.db"))
    }
    fn state(&self) -> PathBuf {
        self.home.join(".local/state/flazsh-retire")
    }
    fn manifest(&self) -> PathBuf {
        self.state().join("manifest.tsv")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Backup,
    Import,
    Disable,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Backup => "backup",
            Self::Import => "import",
            Self::Disable => "disable",
        }
    }
}

#[derive(Debug, Default)]
pub struct Report {
    pub lines: Vec<String>,
    pub blocked: bool,
}

impl Report {
    fn say(&mut self, line: impl Into<String>) {
        self.lines.push(line.into());
    }
    fn block(&mut self, line: impl Into<String>) {
        self.blocked = true;
        self.lines.push(format!("blocked: {}", line.into()));
    }
}

/// One append-only manifest line. Tabs and newlines in paths are rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Record {
    Backup {
        source: PathBuf,
        copy: PathBuf,
        sha256: String,
    },
    Stage(String),
    Undone(String),
    Edited {
        file: PathBuf,
        copy: PathBuf,
        before: String,
        after: String,
    },
    Restored {
        file: PathBuf,
    },
    Imported {
        database: PathBuf,
        added: Added,
    },
    Unimported {
        first: i64,
    },
}

fn field(path: &Path) -> Result<&str> {
    let text = path.to_str().context("paths must be UTF-8")?;
    if text.contains(['\t', '\n']) {
        bail!("paths cannot contain tabs or newlines");
    }
    Ok(text)
}

impl Record {
    fn encode(&self) -> Result<String> {
        Ok(match self {
            Self::Backup {
                source,
                copy,
                sha256,
            } => {
                format!("backup\t{}\t{}\t{sha256}", field(source)?, field(copy)?)
            }
            Self::Stage(name) => format!("stage\t{name}"),
            Self::Undone(name) => format!("undone\t{name}"),
            Self::Edited {
                file,
                copy,
                before,
                after,
            } => {
                format!(
                    "edited\t{}\t{}\t{before}\t{after}",
                    field(file)?,
                    field(copy)?
                )
            }
            Self::Restored { file } => format!("restored\t{}", field(file)?),
            Self::Imported { database, added } => format!(
                "imported\t{}\t{}\t{}\t{}\t{}\t{}",
                field(database)?,
                added.first_history,
                added.last_history,
                added.command_floor,
                added.place_floor,
                added.count
            ),
            Self::Unimported { first } => format!("unimported\t{first}"),
        })
    }
    fn decode(line: &str) -> Option<Self> {
        let parts: Vec<&str> = line.split('\t').collect();
        Some(match parts.as_slice() {
            ["backup", source, copy, sha] => Self::Backup {
                source: source.into(),
                copy: copy.into(),
                sha256: (*sha).to_owned(),
            },
            ["stage", name] => Self::Stage((*name).to_owned()),
            ["undone", name] => Self::Undone((*name).to_owned()),
            ["edited", file, copy, before, after] => Self::Edited {
                file: file.into(),
                copy: copy.into(),
                before: (*before).to_owned(),
                after: (*after).to_owned(),
            },
            ["restored", file] => Self::Restored { file: file.into() },
            ["imported", database, first, last, commands, places, count] => Self::Imported {
                database: database.into(),
                added: Added {
                    first_history: first.parse().ok()?,
                    last_history: last.parse().ok()?,
                    command_floor: commands.parse().ok()?,
                    place_floor: places.parse().ok()?,
                    count: count.parse().ok()?,
                },
            },
            ["unimported", first] => Self::Unimported {
                first: first.parse().ok()?,
            },
            _ => return None,
        })
    }
}

/// A startup file and what disabling the replaced plugins would do to it.
struct FilePlan {
    path: PathBuf,
    edit: Edit,
    /// Set when the file must not be edited in place.
    uneditable: Option<&'static str>,
}

pub struct Engine {
    layout: Layout,
    probe: Box<dyn Probe>,
    execute: bool,
}

/// Whether two paths name one file, through symlinks and hard links alike.
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

fn write_beside(target: &Path, bytes: &[u8], like: &Path) -> Result<()> {
    let mut name = target.file_name().context("file name")?.to_owned();
    name.push(format!(".new.{}", std::process::id()));
    let staged = target.with_file_name(name);
    fs::write(&staged, bytes)?;
    fs::set_permissions(&staged, fs::metadata(like)?.permissions())?;
    fs::rename(&staged, target).inspect_err(|_| {
        let _ = fs::remove_file(&staged);
    })?;
    Ok(())
}

impl Engine {
    pub fn new(layout: Layout, probe: Box<dyn Probe>, execute: bool) -> Self {
        Self {
            layout,
            probe,
            execute,
        }
    }

    fn records(&self) -> Vec<Record> {
        fs::read_to_string(self.layout.manifest())
            .unwrap_or_default()
            .lines()
            .filter_map(Record::decode)
            .collect()
    }

    fn append(&self, record: &Record) -> Result<()> {
        fs::create_dir_all(self.layout.state())?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.layout.manifest())?;
        writeln!(file, "{}", record.encode()?)?;
        file.sync_all()?;
        Ok(())
    }

    /// Done once, and not undone since. A rollback re-arms import and disable.
    fn stage_done(&self, stage: Stage) -> bool {
        let mut done = false;
        for record in self.records() {
            match record {
                Record::Stage(name) if name == stage.name() => done = true,
                Record::Undone(name) if name == stage.name() => done = false,
                _ => {}
            }
        }
        done
    }

    /// The newest backup of each source whose copy still matches its digest.
    fn latest_backups(&self) -> Vec<(PathBuf, PathBuf, String)> {
        let mut latest: Vec<(PathBuf, PathBuf, String)> = Vec::new();
        for record in self.records() {
            if let Record::Backup {
                source,
                copy,
                sha256,
            } = record
            {
                latest.retain(|(s, _, _)| *s != source);
                latest.push((source, copy, sha256));
            }
        }
        latest
    }

    fn backups_intact(&self) -> bool {
        self.latest_backups()
            .iter()
            .all(|(_, copy, sha)| sha256(copy).is_ok_and(|now| &now == sha))
    }

    fn file_plans(&self) -> Vec<FilePlan> {
        let zdot = self.layout.zdot();
        let names = SHELL_FILES
            .iter()
            .map(|n| (*n, true))
            .chain([(PLUGIN_LIST, false)]);
        names
            .filter_map(|(name, shell)| {
                let path = zdot.join(name);
                let text = fs::read_to_string(&path).ok()?;
                let edit = retire(&text, shell);
                if edit.changed.is_empty() && edit.manual.is_empty() {
                    return None;
                }
                let meta = fs::symlink_metadata(&path).ok()?;
                let uneditable = if meta.file_type().is_symlink() {
                    Some("is a symlink")
                } else if meta.permissions().readonly() {
                    Some("is read-only")
                } else {
                    None
                };
                Some(FilePlan {
                    path,
                    edit,
                    uneditable,
                })
            })
            .collect()
    }

    /// Everything the backup stage copies: the files to edit and the history sources.
    fn sources(&self) -> Vec<PathBuf> {
        let mut all: Vec<PathBuf> = self.file_plans().into_iter().map(|p| p.path).collect();
        all.extend(
            [self.layout.histfile(), self.layout.histdb()]
                .into_iter()
                .filter(|p| p.is_file()),
        );
        all
    }

    fn history_entries(&self) -> Result<Vec<Entry>> {
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        let db = self.layout.histdb();
        // flazsh keeps the histdb schema, so the two can be one file: its rows are already there.
        if db.is_file() && !same_file(&db, &self.layout.database()) {
            for entry in import::read_histdb(&db)? {
                seen.insert((entry.command.clone(), entry.started));
                entries.push(entry);
            }
        }
        let file = self.layout.histfile();
        if file.is_file() {
            let bytes = fs::read(&file)?;
            entries.extend(
                import::parse_histfile(&bytes)
                    .into_iter()
                    .filter(|e| !seen.contains(&(e.command.clone(), e.started))),
            );
        }
        Ok(entries)
    }

    fn backup_gate(&self, report: &mut Report) {
        if !self.stage_done(Stage::Backup) || !self.backups_intact() {
            report.block("a verified backup is missing (run backup first)");
        }
    }

    fn disable_gates(&self, report: &mut Report) {
        self.backup_gate(report);
        if !self.probe.daemon_reachable() {
            report.block("flazsh daemon is not accepting connections");
        }
        let backups = self.latest_backups();
        for plan in self.file_plans() {
            match backups.iter().find(|(source, _, _)| *source == plan.path) {
                Some((_, _, sha)) if sha256(&plan.path).is_ok_and(|now| &now == sha) => {}
                _ => report.block(format!(
                    "{} changed since its backup (run backup again)",
                    plan.path.display()
                )),
            }
        }
    }

    fn describe_edits(&self, report: &mut Report, verb: &str) {
        for plan in self.file_plans() {
            let name = plan.path.display();
            match plan.uneditable {
                Some(why) => report.say(format!(
                    "disable: {name} {why}; edit it yourself, lines {:?}",
                    [plan.edit.changed.as_slice(), plan.edit.manual.as_slice()].concat()
                )),
                None => {
                    if !plan.edit.changed.is_empty() {
                        report.say(format!(
                            "disable: {verb} {name} lines {:?}",
                            plan.edit.changed
                        ));
                    }
                    if !plan.edit.manual.is_empty() {
                        report.say(format!(
                            "disable: {name} lines {:?} sit in a multi-line statement; edit them yourself",
                            plan.edit.manual
                        ));
                    }
                }
            }
        }
    }

    pub fn plan(&self) -> Report {
        let mut report = Report::default();
        report.say("dry run; nothing is changed (stages: backup, import, disable)");
        for source in self.sources() {
            report.say(format!("backup: would copy {}", source.display()));
        }
        match self.history_entries() {
            Ok(entries) if !entries.is_empty() => report.say(format!(
                "import: would add {} history entries to {}",
                entries.len(),
                self.layout.database().display()
            )),
            Ok(_) => report.say("import: no history found"),
            Err(error) => report.say(format!("import: cannot read history: {error:#}")),
        }
        self.describe_edits(&mut report, "would disable replaced plugins in");
        self.disable_gates(&mut report);
        report.say(if report.blocked {
            "disable: not ready"
        } else {
            "disable: ready"
        });
        report.blocked = false;
        report
    }

    pub fn apply(&self, stage: Stage) -> Result<Report> {
        let mut report = Report::default();
        match stage {
            Stage::Backup => {}
            Stage::Import => {
                self.backup_gate(&mut report);
                if self.stage_done(Stage::Import) {
                    report.block("history was already imported (rollback re-arms it)");
                }
            }
            Stage::Disable => self.disable_gates(&mut report),
        }
        if report.blocked {
            return Ok(report);
        }
        if !self.execute {
            report.say(format!(
                "dry run: {} gates pass; rerun with --execute to apply",
                stage.name()
            ));
            return Ok(report);
        }
        match stage {
            Stage::Backup => self.backup(&mut report)?,
            Stage::Import => self.import(&mut report)?,
            Stage::Disable => self.disable(&mut report)?,
        }
        if !report.blocked {
            self.append(&Record::Stage(stage.name().to_owned()))?;
        }
        Ok(report)
    }

    fn backup(&self, report: &mut Report) -> Result<()> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let directory = self.layout.state().join("backups").join(stamp.to_string());
        for (index, source) in self.sources().into_iter().enumerate() {
            fs::create_dir_all(&directory)?;
            let name = source
                .file_name()
                .and_then(|n| n.to_str())
                .context("file name")?;
            let copy = directory.join(format!("{index}-{name}"));
            let is_db = source == self.layout.histdb();
            if is_db {
                let live = rusqlite::Connection::open_with_flags(
                    &source,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                let _ = fs::remove_file(&copy);
                live.execute("VACUUM INTO ?1", [field(&copy)?])?;
                let check = rusqlite::Connection::open_with_flags(
                    &copy,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?;
                let verdict: String =
                    check.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
                if verdict != "ok" {
                    bail!("backup integrity check failed for {}", source.display());
                }
            } else {
                fs::copy(&source, &copy)?;
            }
            // Files are verified against the digest of the original; the database copy is a rewrite.
            let digest = sha256(&copy)?;
            if !is_db && digest != sha256(&source)? {
                bail!("backup of {} does not match the original", source.display());
            }
            self.append(&Record::Backup {
                source: source.clone(),
                copy: copy.clone(),
                sha256: digest,
            })?;
            report.say(format!(
                "backed up {} to {}",
                source.display(),
                copy.display()
            ));
        }
        if report.lines.is_empty() {
            report.say("nothing to back up");
        }
        Ok(())
    }

    fn import(&self, report: &mut Report) -> Result<()> {
        let entries = self.history_entries()?;
        if entries.is_empty() {
            report.say("no history found to import");
            return Ok(());
        }
        let database = self.layout.database();
        let added = import::add(&database, &entries)?;
        self.append(&Record::Imported {
            database: database.clone(),
            added,
        })?;
        report.say(format!(
            "imported {} entries into {}",
            added.count,
            database.display()
        ));
        Ok(())
    }

    fn disable(&self, report: &mut Report) -> Result<()> {
        let backups = self.latest_backups();
        for plan in self.file_plans() {
            if let Some(why) = plan.uneditable {
                report.say(format!(
                    "{} {why}; not edited, edit lines {:?} yourself",
                    plan.path.display(),
                    plan.edit.changed
                ));
                continue;
            }
            if plan.edit.changed.is_empty() {
                report.say(format!(
                    "{} needs a manual edit at lines {:?}",
                    plan.path.display(),
                    plan.edit.manual
                ));
                continue;
            }
            let (_, copy, before) = backups
                .iter()
                .find(|(s, _, _)| *s == plan.path)
                .context("backup missing")?;
            write_beside(&plan.path, plan.edit.text.as_bytes(), &plan.path)?;
            let after = sha256(&plan.path)?;
            self.append(&Record::Edited {
                file: plan.path.clone(),
                copy: copy.clone(),
                before: before.clone(),
                after,
            })?;
            report.say(format!(
                "edited {} lines {:?}",
                plan.path.display(),
                plan.edit.changed
            ));
            if !plan.edit.manual.is_empty() {
                report.say(format!(
                    "{} also needs a manual edit at lines {:?}",
                    plan.path.display(),
                    plan.edit.manual
                ));
            }
        }
        Ok(())
    }

    /// Undo imports, then edits, newest first. Edited files are restored byte for
    /// byte from their backup, and only if unchanged since the edit.
    pub fn rollback(&self) -> Result<Report> {
        let mut report = Report::default();
        let (mut edits, mut imports) = (Vec::new(), Vec::new());
        for record in self.records() {
            match record {
                Record::Edited {
                    file,
                    copy,
                    before,
                    after,
                } => edits.push((file, copy, before, after)),
                Record::Restored { file } => edits.retain(|(f, ..)| *f != file),
                Record::Imported { database, added } => imports.push((database, added)),
                Record::Unimported { first } => imports.retain(|(_, a)| a.first_history != first),
                _ => {}
            }
        }
        let verb = if self.execute {
            ""
        } else {
            "dry run: would restore "
        };
        for (database, added) in imports.into_iter().rev() {
            if self.execute {
                import::remove(&database, &added)?;
                self.append(&Record::Unimported {
                    first: added.first_history,
                })?;
            }
            report.say(format!(
                "{}removed {} imported entries from {}",
                if self.execute {
                    ""
                } else {
                    "dry run: would remove "
                },
                added.count,
                database.display()
            ));
        }
        for (file, copy, before, after) in edits.into_iter().rev() {
            if sha256(&file).ok().as_deref() != Some(after.as_str()) {
                report.block(format!(
                    "{} changed since it was edited; not overwriting",
                    file.display()
                ));
                continue;
            }
            if sha256(&copy).ok().as_deref() != Some(before.as_str()) {
                report.block(format!("backup {} is corrupt", copy.display()));
                continue;
            }
            if self.execute {
                write_beside(&file, &fs::read(&copy)?, &copy)?;
                self.append(&Record::Restored { file: file.clone() })?;
            }
            report.say(format!("{verb}{}", file.display()));
        }
        if self.execute && !report.blocked {
            for stage in [Stage::Import, Stage::Disable] {
                if self.stage_done(stage) {
                    self.append(&Record::Undone(stage.name().to_owned()))?;
                }
            }
        }
        report.say("backups are kept");
        if !self.execute {
            report.say("dry run; rerun with --execute to apply");
        }
        Ok(report)
    }
}
