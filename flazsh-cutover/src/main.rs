//! `flazsh-cutover prepare OUTDIR` stages a startup-file switch to flazsh for
//! review. It reads the live files and writes only inside OUTDIR (which must sit
//! under a `.tmp` directory). Generated scripts are never executed here.

use anyhow::Result;
use flazsh_cutover::{next_steps, prepare, Outcome, MANUAL_LINE};
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: flazsh-cutover prepare OUTDIR";

/// A usage error: the form every flazsh binary uses, on stderr, exit 2.
fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("flazsh-cutover {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if matches!(
        args.first().map(String::as_str),
        Some("--help" | "-h" | "help")
    ) {
        println!("{USAGE}");
        return Ok(());
    }
    let [cmd, outdir] = args.as_slice() else {
        usage();
    };
    if cmd != "prepare" {
        usage();
    }
    let home = PathBuf::from(std::env::var("HOME")?);
    let zdotdir = std::env::var_os("ZDOTDIR").map(PathBuf::from);
    let repo = std::env::current_dir()?;
    match prepare(&home, zdotdir.as_deref(), &repo, Path::new(outdir))? {
        Outcome::Staged { diff, setup, edits } => {
            println!("{}", setup.summary());
            if !edits.is_empty() {
                println!(
                    "the live .zshrc is an installed candidate with {} hand-edited line(s) the new one lacks:",
                    edits.len()
                );
                for line in &edits {
                    println!("  {line}");
                }
                println!(
                    "apply.sh saves that file under ~/.local/state/flazsh-cutover/edited-* before replacing it; re-add what you still need"
                );
            }
            println!(
                "staged in {outdir}; dry-run diff {} lines; nothing applied",
                diff.lines().count()
            );
            println!("{}", next_steps(Path::new(outdir)));
        }
        Outcome::Manual { file, reason } => {
            println!(
                "{} {reason}; it was not touched and nothing was staged.",
                file.display()
            );
            println!(
                "Add this line to the end of it (or of the file it links to):\n\n{MANUAL_LINE}"
            );
        }
    }
    Ok(())
}
