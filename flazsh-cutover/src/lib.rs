//! Staged, reversible switch of an existing zsh setup to flazsh.
//!
//! `prepare` reads the startup files in `$ZDOTDIR` (else `$HOME`) and writes
//! reviewable scripts inside a `.tmp` OUTDIR: backup, preflight, install-assets,
//! build-store, apply, rollback. Nothing is executed and nothing outside OUTDIR
//! is written. No dotfile manager is assumed: a symlinked or read-only `.zshrc`
//! is never edited; `prepare` prints the one line to add and stops.

pub mod detect;

use anyhow::{bail, Context, Result};
use detect::{config_dir, detect, read_config, Setup};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

const FILES: &[(&str, &str, bool)] = &[
    (
        "zshrc.candidate",
        include_str!("../templates/zshrc.candidate"),
        false,
    ),
    ("backup.sh", include_str!("../templates/backup.sh"), true),
    (
        "preflight.sh",
        include_str!("../templates/preflight.sh"),
        true,
    ),
    (
        "install-assets.sh",
        include_str!("../templates/install-assets.sh"),
        true,
    ),
    (
        "build-store.sh",
        include_str!("../templates/build-store.sh"),
        true,
    ),
    ("apply.sh", include_str!("../templates/apply.sh"), true),
    (
        "rollback.sh",
        include_str!("../templates/rollback.sh"),
        true,
    ),
];

/// The one line a user adds by hand when `.zshrc` cannot be edited. The guard
/// keeps the profile build (which sources the rc itself) from recursing.
pub const MANUAL_LINE: &str = r#"[[ -n $FLAZSH_PROFILE_RC ]] || { export FLAZSH_HISTORY_ENABLED=1 FLAZSH_DIRECTORIES_ENABLED=1 FLAZSH_CTL=${FLAZSH_HOME:-$HOME/.local/share/flazsh}/bin/flazsh-ctl; builtin source ${FLAZSH_HOME:-$HOME/.local/share/flazsh}/store/current/init.zsh; builtin source ${FLAZSH_HOME:-$HOME/.local/share/flazsh}/runtime/init.zsh; }"#;

/// The staged scripts in the order to run them, as shown after `prepare`.
pub fn next_steps(out: &Path) -> String {
    let out = out.display();
    format!(
        "run in this order (each script says what it does in its first lines):\n  \
         1. sh {out}/backup.sh\n  \
         2. sh {out}/install-assets.sh\n  \
         3. sh {out}/build-store.sh\n  \
         4. FLAZSH_CUTOVER_CONFIRM=yes sh {out}/apply.sh   (runs preflight.sh first; without the variable it is a dry run)\n  \
         undo: sh {out}/rollback.sh"
    )
}

#[derive(Debug)]
pub enum Outcome {
    /// Everything staged; `diff` is the dry-run diff of `.zshrc`. `edits` are the lines a
    /// live, already installed candidate carries that the new candidate lacks.
    Staged {
        diff: String,
        setup: Setup,
        edits: Vec<String>,
    },
    /// `.zshrc` must not be edited; add `line` to `file` by hand.
    Manual { file: PathBuf, reason: &'static str },
}

pub fn sha256(path: &Path) -> Result<String> {
    for (program, args) in [("shasum", &["-a", "256"][..]), ("sha256sum", &[][..])] {
        if let Ok(out) = Command::new(program).args(args).arg(path).output() {
            if out.status.success() {
                return Ok(String::from_utf8_lossy(&out.stdout)
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .into());
            }
        }
    }
    bail!("neither shasum nor sha256sum is available")
}

/// Why `.zshrc` cannot be edited in place, if it cannot.
fn uneditable(rc: &Path) -> Result<Option<&'static str>> {
    let meta = fs::symlink_metadata(rc).with_context(|| format!("missing {}", rc.display()))?;
    Ok(if meta.file_type().is_symlink() {
        Some("is a symlink")
    } else if meta.permissions().readonly() {
        Some("is read-only")
    } else {
        None
    })
}

/// Lines added by hand to an installed candidate: those of `live` the new `candidate` lacks.
/// Empty when `live` is not a candidate (it is then the previous config, kept whole).
fn hand_edits(live: &str, candidate: &str) -> Vec<String> {
    if !live.contains(detect::CANDIDATE_MARKER) {
        return Vec::new();
    }
    live.lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty() && !candidate.lines().any(|c| c.trim_end() == *line))
        .map(str::to_owned)
        .collect()
}

/// Stage everything into `out`.
pub fn prepare(home: &Path, zdotdir: Option<&Path>, repo: &Path, out: &Path) -> Result<Outcome> {
    if !out.components().any(|c| c.as_os_str() == ".tmp")
        || out
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!(
            "OUTDIR must be under a .tmp directory without `..`: {}",
            out.display()
        );
    }
    let zdot = config_dir(home, zdotdir).canonicalize()?;
    let live = zdot.join(".zshrc");
    if let Some(reason) = uneditable(&live)? {
        return Ok(Outcome::Manual { file: live, reason });
    }
    fs::create_dir_all(out)?;
    let out = out.canonicalize()?;
    let live_sha = sha256(&live)?;
    for (name, body, exec) in FILES {
        let text = body
            .replace("@OUT@", &out.display().to_string())
            .replace("@REPO@", &repo.display().to_string())
            .replace("@ZDOT@", &zdot.display().to_string())
            .replace("@LIVE_SHA@", &live_sha);
        let path = out.join(name);
        fs::write(&path, text)?;
        fs::set_permissions(
            &path,
            fs::Permissions::from_mode(if *exec { 0o755 } else { 0o644 }),
        )?;
    }
    let syntax = Command::new("zsh")
        .arg("-n")
        .arg(out.join("zshrc.candidate"))
        .status()?;
    if !syntax.success() {
        bail!("candidate failed zsh -n");
    }
    let diff = Command::new("diff")
        .args(["-u"])
        .arg(&live)
        .arg(out.join("zshrc.candidate"))
        .output()?;
    let text = String::from_utf8_lossy(&diff.stdout).into_owned();
    fs::write(out.join("dry-run.diff"), &text)?;
    let edits = hand_edits(
        &fs::read_to_string(&live).unwrap_or_default(),
        &fs::read_to_string(out.join("zshrc.candidate"))?,
    );
    Ok(Outcome::Staged {
        diff: text,
        setup: detect(&read_config(&zdot)),
        edits,
    })
}
