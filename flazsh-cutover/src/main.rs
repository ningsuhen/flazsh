//! `flazsh-cutover prepare OUTDIR` stages a startup-file switch to flazsh for
//! review. It reads the live files and writes only inside OUTDIR (which must sit
//! under a `.tmp` directory). Generated scripts are never executed here.

use anyhow::{bail, Result};
use flazsh_cutover::{prepare, Outcome, MANUAL_LINE};
use std::path::{Path, PathBuf};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [cmd, outdir] = args.as_slice() else {
        bail!("usage: flazsh-cutover prepare OUTDIR");
    };
    if cmd != "prepare" {
        bail!("usage: flazsh-cutover prepare OUTDIR");
    }
    let home = PathBuf::from(std::env::var("HOME")?);
    let zdotdir = std::env::var_os("ZDOTDIR").map(PathBuf::from);
    let repo = std::env::current_dir()?;
    match prepare(&home, zdotdir.as_deref(), &repo, Path::new(outdir))? {
        Outcome::Staged { diff, setup } => {
            println!("{}", setup.summary());
            println!(
                "staged in {outdir}; dry-run diff {} lines; nothing applied",
                diff.lines().count()
            );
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
