//! `forget [query]`: pick recorded commands in fzf and erase every run of them,
//! so bad commands (typos like `exitr`) stop coming back as suggestions. The
//! daemon notices the deleted rows on its next refresh and reloads in full.
use anyhow::{bail, Context, Result};
use flazsh_history::{CommandRuns, History};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const RED: &str = "\x1b[31m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";

/// Exit status: 0 forgot something, 1 nothing chosen or cancelled.
pub fn run(args: &[String]) -> Result<i32> {
    let path = database()?;
    let history =
        History::open_readonly(&path).with_context(|| format!("open {}", path.display()))?;
    let chosen = pick(history, &args.join(" "))?;
    if chosen.is_empty() {
        return Ok(1);
    }
    let runs: u64 = chosen.iter().map(|command| command.runs).sum();
    for command in &chosen {
        eprintln!("  {}", line(command, now()));
    }
    if !confirm(&format!(
        "Forget {} command{} ({runs} run{}) from {}? [y/N] ",
        chosen.len(),
        plural(chosen.len() as u64),
        plural(runs),
        path.display()
    ))? {
        return Ok(1);
    }
    let mut history = History::open(&path)?;
    history.connection().busy_timeout(Duration::from_secs(5))?;
    let ids: Vec<i64> = chosen.iter().map(|command| command.id).collect();
    let forgotten = history.forget(&ids)?;
    if let Some(log) = std::env::var_os("FLAZSH_HINTS_LOG").filter(|path| !path.is_empty()) {
        let texts: Vec<Vec<u8>> = chosen.iter().map(|command| command.text.clone()).collect();
        flazsh_hints::log::scrub(std::path::Path::new(&log), &texts)
            .with_context(|| format!("scrub {}", std::path::Path::new(&log).display()))?;
    }
    eprintln!(
        "Forgot {} command{} ({} run{}).",
        forgotten.commands,
        plural(forgotten.commands),
        forgotten.runs,
        plural(forgotten.runs)
    );
    if forgotten.kept > 0 {
        eprintln!(
            "{} run{} still being recorded stayed; forget again once those commands finish.",
            forgotten.kept,
            plural(forgotten.kept)
        );
    }
    Ok(0)
}

/// The daemon's database is configured in its service environment, which
/// shells do not see: honor an explicit path, else the first default present.
pub(crate) fn database() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("FLAZSH_HISTORY_DB").filter(|path| !path.is_empty()) {
        return Ok(path.into());
    }
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?);
    [".local/share/flazsh/history.db", ".histdb/zsh-history.db"]
        .into_iter()
        .map(|relative| home.join(relative))
        .find(|path| path.is_file())
        .context("no history database; set FLAZSH_HISTORY_DB")
}

const HINTS: &str = "Tab mark | Enter review | Esc cancel";
const LEGEND: &str = "runs, last used, ✗ never found";

/// fzf's `major.minor`, or 0.0 when it cannot be read (the plainest options then).
fn fzf_version() -> (u32, u32) {
    let output = Command::new("fzf").arg("--version").output();
    let text = output.map_or(String::new(), |output| {
        String::from_utf8_lossy(&output.stdout).into_owned()
    });
    let mut parts = text
        .split(|character: char| !character.is_ascii_digit())
        .map(|part| part.parse().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

/// The picker follows docs/tui-style.md: 40% high, `> ` prompt, a rounded box
/// labelled Forget, hints in the footer. The row never scrolls sideways, so the
/// runs column stays in view on a long command. fzf before 0.63 has no footer
/// (and older ones no border label): there the hints stay in the header.
fn options(version: (u32, u32), query: &str) -> Vec<String> {
    let mut options: Vec<String> = [
        "--multi",
        "--read0",
        "--print0",
        "--ansi",
        "--delimiter=\t",
        "--with-nth=2..",
        "--nth=2..", // fields of the --with-nth view: skip the columns
        "--scheme=history",
        "--no-multi-line",
        "--no-hscroll",
        "--tabstop=1",
        "--layout=reverse",
        "--height=40%",
        "--min-height=6",
        "--prompt=> ",
        "--pointer=>",
        "--marker=*",
    ]
    .map(String::from)
    .into();
    if version >= (0, 63) {
        options.extend(
            [
                "--border=rounded",
                "--border-label= Forget ",
                "--border-label-pos=2",
                "--info=inline-right",
                "--no-separator",
                "--no-scrollbar",
                "--footer-border=none",
                "--color=16,fg:-1,bg:-1,fg+:-1:bold,bg+:-1,gutter:-1,hl:magenta:bold,hl+:magenta:bold",
                "--color=query:-1,prompt:blue:bold,pointer:blue:bold,marker:blue,spinner:blue,info:-1:dim",
                "--color=border:-1:dim,label:blue:bold,header:-1:dim,footer:-1:dim",
            ]
            .map(String::from),
        );
        options.push(format!("--header={LEGEND}"));
        options.push(format!("--footer={HINTS}"));
    } else {
        options.push(format!("--header={HINTS}   {LEGEND}"));
    }
    options.extend(["--query".into(), query.into()]);
    options
}

/// fzf opens first and takes typing while the runs load (a scan of every run).
fn pick(history: History, query: &str) -> Result<Vec<CommandRuns>> {
    let mut fzf = Command::new("fzf")
        .args(options(fzf_version(), query))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("forget needs fzf on PATH")?;
    let mut input = fzf.stdin.take().unwrap();
    let mut output = fzf.stdout.take().unwrap();
    let pid = fzf.id() as libc::pid_t;
    let loader = std::thread::spawn(move || -> Result<Vec<CommandRuns>> {
        let commands = history.command_runs().inspect_err(|_| {
            // Nothing to pick from: close the picker rather than leave it empty.
            // SAFETY: `pid` is the live fzf child's id (not yet reaped); SIGTERM has no memory-safety preconditions.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        })?;
        let now = now();
        let mut input = std::io::BufWriter::new(&mut input);
        // fzf can exit (ESC, or an early ENTER) while this thread is still writing the
        // candidate list. main.rs restores SIGPIPE to SIG_DFL, so a write to the now-closed
        // pipe would kill the process before the BrokenPipe arm below can swallow it.
        // Ignore SIGPIPE for the write and the BufWriter's drop-flush; restore after.
        // SAFETY: signal() has no memory-safety preconditions; SIG_IGN is a valid handler.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
        let written = commands.iter().try_for_each(|command| {
            write!(
                input,
                "{}\t{}\t{}\0",
                command.id,
                columns(command, now),
                shown(&command.text)
            )
        });
        let result = written.and_then(|()| input.flush());
        // Drop the BufWriter while SIGPIPE is still ignored: its Drop flushes any residual
        // buffer, which would otherwise hit the restored SIG_DFL and kill the process.
        drop(input);
        // SAFETY: signal() has no memory-safety preconditions; restore the default disposition.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
        match result {
            // fzf exits without reading everything on ESC or an early ENTER.
            Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => Err(error.into()),
            _ => Ok(commands),
        }
    });
    let mut selected = Vec::new();
    output.read_to_end(&mut selected)?;
    let status = fzf.wait()?;
    if matches!(status.code(), Some(1 | 130)) {
        return Ok(Vec::new()); // cancelled: never wait for the load
    }
    let commands = loader.join().unwrap()?;
    if !status.success() {
        bail!("fzf failed ({status})");
    }
    let ids: std::collections::HashSet<i64> = selected
        .split(|&byte| byte == 0)
        .filter_map(|item| {
            let id = item.split(|&byte| byte == b'\t').next()?;
            std::str::from_utf8(id).ok()?.parse().ok()
        })
        .collect();
    Ok(commands
        .into_iter()
        .filter(|command| ids.contains(&command.id))
        .collect())
}

/// `   12×   3d ✗` — runs, age of the last run, and a mark when no run ever
/// found the command (exit 127), the usual signature of a typo.
fn columns(command: &CommandRuns, now: i64) -> String {
    let mark = if command.runs > 0 && command.not_found == command.runs {
        format!("{RED}✗{RESET}")
    } else {
        " ".into()
    };
    format!(
        "{DIM}{:>6}× {:>4}{RESET} {mark}",
        command.runs,
        age(now - command.last_seen)
    )
}

/// A recorded command as the fzf list shows it: one line, `␊` for each line
/// break, and placeholders for control bytes. fzf runs with `--ansi`, and the
/// review lines go straight to the terminal, so no recorded escape may get through.
fn shown(text: &[u8]) -> String {
    text.split(|&byte| byte == b'\n')
        .map(crate::history_picker::safe_line)
        .collect::<Vec<_>>()
        .join("␊")
}

fn line(command: &CommandRuns, now: i64) -> String {
    let first = command.text.split(|&byte| byte == b'\n').next();
    let more = if command.text.contains(&b'\n') {
        " …"
    } else {
        ""
    };
    format!(
        "{} {}{more}",
        columns(command, now),
        crate::history_picker::safe_line(first.unwrap_or_default())
    )
}

fn age(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (value, unit) = [
        (31_536_000, "y"),
        (2_592_000, "mo"),
        (86400, "d"),
        (3600, "h"),
    ]
    .into_iter()
    .find(|&(size, _)| seconds >= size)
    .map_or((seconds / 60, "m"), |(size, unit)| (seconds / size, unit));
    format!("{value}{unit}")
}

fn plural(count: u64) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// Ask on the terminal itself: stdin may be a pipe.
fn confirm(prompt: &str) -> Result<bool> {
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .context("forget needs a terminal")?;
    (&tty).write_all(prompt.as_bytes())?;
    let mut answer = String::new();
    BufReader::new(&tty).read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(runs: u64, not_found: u64) -> CommandRuns {
        CommandRuns {
            id: 7,
            text: b"exitr".to_vec(),
            runs,
            not_found,
            last_seen: 1000,
        }
    }

    #[test]
    fn marks_only_commands_never_found() {
        assert!(columns(&runs(3, 3), 1000).contains('✗'));
        assert!(!columns(&runs(3, 2), 1000).contains('✗'));
    }

    #[test]
    fn picker_options_follow_the_style_guide() {
        let new = options((0, 74), "typo");
        for wanted in [
            "--height=40%",
            "--min-height=6",
            "--prompt=> ",
            "--border=rounded",
            "--border-label= Forget ",
            "--footer=Tab mark | Enter review | Esc cancel",
            "--no-hscroll",
        ] {
            assert!(new.iter().any(|option| option == wanted), "{wanted}");
        }
        assert_eq!(new[new.len() - 2..], ["--query", "typo"]);
        // An fzf without a footer keeps the hints in the header and gets no option it rejects.
        let old = options((0, 44), "");
        assert!(old
            .iter()
            .any(|option| option.starts_with("--header=Tab mark | Enter review | Esc cancel")));
        assert!(!old
            .iter()
            .any(|option| option.starts_with("--footer") || option.starts_with("--border")));
    }

    #[test]
    #[ignore = "requires fzf on PATH; checks the installed fzf accepts every option"]
    fn installed_fzf_accepts_the_picker_options() {
        let mut arguments = options(fzf_version(), "");
        arguments.truncate(arguments.len() - 2);
        let status = Command::new("fzf")
            .args(arguments)
            .args(["--filter", "x"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .unwrap();
        // 1 is "no match"; 2 would be a rejected option.
        assert!(matches!(status.code(), Some(0 | 1)), "{status}");
    }

    #[test]
    fn forget_never_prints_a_recorded_escape() {
        let command = CommandRuns {
            text: b"echo \x1b[31mRED\x1b[0m \x1b]0;pwned\x07 \x1b[2J\nsecond \x1b[2J".to_vec(),
            ..runs(20, 0)
        };
        let listed = shown(&command.text);
        assert_eq!(listed, "echo �[31mRED�[0m �]0;pwned� �[2J␊second �[2J");
        // The review line: only forget's own colours, none of the command's bytes.
        let review = line(&command, 1000);
        let own = columns(&command, 1000);
        let rest = review.strip_prefix(&own).unwrap();
        assert_eq!(rest, " echo �[31mRED�[0m �]0;pwned� �[2J …");
        for text in [listed.as_str(), rest] {
            assert!(!text.contains(['\x1b', '\x07', '\n', '\r']), "{text:?}");
        }
    }

    #[test]
    fn ages_pick_the_largest_whole_unit() {
        assert_eq!(age(-5), "0m");
        assert_eq!(age(7200), "2h");
        assert_eq!(age(3 * 86400), "3d");
        assert_eq!(age(400 * 86400), "1y");
    }
}
