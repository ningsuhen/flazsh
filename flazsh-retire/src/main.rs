//! Staged, reversible removal of the plugins flazsh replaces, plus a one-time
//! history import.
//!
//! Every command is a dry run unless `--execute` is given. Stages run in order
//! (`backup`, `import`, `disable`); each refuses to run until its gates pass.
//! `rollback` undoes the import and restores edited files byte for byte.
//! Startup files that are symlinks or read-only are never edited.
use anyhow::Result;
use flazsh_retire::engine::{Engine, Layout, Stage};
use flazsh_retire::probe::SystemProbe;
use std::process::ExitCode;

const USAGE: &str = "usage: flazsh-retire [--execute] plan|backup|import|disable|rollback";

/// A usage error: the form every flazsh binary uses, on stderr, exit 2.
fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}

fn main() -> Result<ExitCode> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("flazsh-retire {}", env!("CARGO_PKG_VERSION"));
        return Ok(ExitCode::SUCCESS);
    }
    let execute = args.first().is_some_and(|arg| arg == "--execute");
    if execute {
        args.remove(0);
    }
    if matches!(
        args.first().map(String::as_str),
        Some("--help" | "-h" | "help")
    ) {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    let [command] = args.as_slice() else {
        usage();
    };
    let engine = Engine::new(Layout::from_env()?, Box::new(SystemProbe), execute);
    let report = match command.as_str() {
        "plan" => engine.plan(),
        "backup" => engine.apply(Stage::Backup)?,
        "import" => engine.apply(Stage::Import)?,
        "disable" => engine.apply(Stage::Disable)?,
        "rollback" => engine.rollback()?,
        _ => usage(),
    };
    for line in &report.lines {
        println!("{line}");
    }
    Ok(if report.blocked {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}
