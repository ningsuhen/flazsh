use flazsh_cutover::detect::{detect, Setup};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

/// A throwaway `$HOME` (and optional `$ZDOTDIR`) holding the given startup files.
struct Fixture {
    root: PathBuf,
    home: PathBuf,
    zdotdir: Option<PathBuf>,
}

type Files<'a> = &'a [(&'a str, &'a str)];

fn fixture(name: &str, zdot: bool, files: Files) -> Fixture {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../.tmp")
        .join(name);
    let _ = Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(&root)
        .stderr(std::process::Stdio::null())
        .status();
    let _ = fs::remove_dir_all(&root);
    let home = root.join("home");
    let zdotdir = zdot.then(|| home.join(".config/zsh"));
    fs::create_dir_all(zdotdir.as_ref().unwrap_or(&home)).unwrap();
    let dir = zdotdir.clone().unwrap_or_else(|| home.clone());
    for (file, text) in files {
        fs::write(dir.join(file), text).unwrap();
    }
    Fixture {
        root: root.canonicalize().unwrap(),
        home: home.canonicalize().unwrap(),
        zdotdir: zdotdir.map(|d| d.canonicalize().unwrap()),
    }
}

impl Fixture {
    fn dir(&self) -> &Path {
        self.zdotdir.as_deref().unwrap_or(&self.home)
    }
    fn prepare(&self, out: &Path) -> std::process::Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_flazsh-cutover"));
        c.arg("prepare")
            .arg(out)
            .env("HOME", &self.home)
            .env_remove("ZDOTDIR");
        if let Some(z) = &self.zdotdir {
            c.env("ZDOTDIR", z);
        }
        c.output().unwrap()
    }
    fn sh(&self, script: &Path, confirm: bool) -> std::process::Output {
        let mut c = Command::new("sh");
        c.arg(script)
            .env("HOME", &self.home)
            .env_remove("ZDOTDIR")
            .env_remove("FLAZSH_HOME");
        if confirm {
            c.env("FLAZSH_CUTOVER_CONFIRM", "yes");
        }
        c.output().unwrap()
    }
    /// Every file under home, by bytes, ignoring the backup state the scripts keep.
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
                } else {
                    out.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.home, &mut out);
        out.retain(|p, _| !p.starts_with(self.home.join(".local/state")));
        out
    }
}

const VANILLA: Files = &[(
    ".zshrc",
    "source ~/.zsh/zsh-autosuggestions/zsh-autosuggestions.zsh\nsource ~/.zsh/zsh-syntax-highlighting/zsh-syntax-highlighting.zsh\nPROMPT='%~ %# '\n",
)];
const OH_MY_ZSH: Files = &[
    (".zshrc", "export ZSH=$HOME/.oh-my-zsh\nplugins=(git zsh-autosuggestions)\nsource $ZSH/oh-my-zsh.sh\n[[ -f ~/.p10k.zsh ]] && source ~/.p10k.zsh\n# powerlevel10k\n"),
    (".zshenv", "export EDITOR=vi"),
    (".zprofile", "export PATH=\"$HOME/bin:$PATH\"\n"),
];
const ZINIT: Files = &[(
    ".zshrc",
    "source ~/.local/share/zinit/zinit.git/zinit.zsh\nzinit light zsh-users/zsh-history-substring-search\neval \"$(starship init zsh)\"\n",
)];

fn prepared(f: &Fixture) -> PathBuf {
    let out = f.root.join("stage");
    let r = f.prepare(&out);
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    out
}

/// preflight needs real assets, so the e2e tests run a copy of apply.sh with the
/// preflight line removed; everything else (backup, staging, renames) is real.
fn apply_copy(out: &Path) -> PathBuf {
    let body = fs::read_to_string(out.join("apply.sh")).unwrap();
    let body: String = body
        .lines()
        .filter(|l| !l.starts_with("sh \"$O/preflight.sh\""))
        .map(|l| format!("{l}\n"))
        .collect();
    let p = out.join("apply-nopreflight.sh");
    fs::write(&p, body).unwrap();
    p
}

fn leftovers(f: &Fixture) -> Vec<PathBuf> {
    f.tree()
        .into_keys()
        .filter(|p| p.to_string_lossy().contains(".new."))
        .collect()
}

#[test]
fn detects_the_common_setups() {
    let seen =
        |files: Files| -> Setup { detect(&files.iter().map(|(_, t)| *t).collect::<String>()) };
    let vanilla = seen(VANILLA);
    assert!(vanilla.managers.is_empty() && vanilla.prompt == "default");
    assert_eq!(
        vanilla.plugins,
        ["zsh-autosuggestions", "zsh-syntax-highlighting"]
    );
    let omz = seen(OH_MY_ZSH);
    assert_eq!(
        (omz.managers.as_slice(), omz.prompt),
        (["oh-my-zsh"].as_slice(), "powerlevel10k")
    );
    let zinit = seen(ZINIT);
    assert_eq!(
        (zinit.managers.as_slice(), zinit.prompt),
        (["zinit"].as_slice(), "starship")
    );
    assert_eq!(
        zinit.replaceable,
        ["zsh-history-substring-search", "history-substring-search"]
    );
    assert_eq!(
        seen(&[("a", "antidote load\nzplug \"x\"\nprompt pure")]).managers,
        ["antidote", "zplug"]
    );
}

#[test]
fn prepare_stages_files_and_changes_nothing_in_home() {
    let f = fixture("cutover-stage", false, VANILLA);
    let before = f.tree();
    let out = f.root.join("stage");
    let r = f.prepare(&out);
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let said = String::from_utf8_lossy(&r.stdout);
    assert!(
        said.contains("plain zshrc") && said.contains("zsh-autosuggestions"),
        "{said}"
    );
    for name in [
        "zshrc.candidate",
        "backup.sh",
        "apply.sh",
        "rollback.sh",
        "preflight.sh",
        "install-assets.sh",
        "build-store.sh",
        "dry-run.diff",
    ] {
        assert!(out.join(name).is_file(), "{name}");
    }
    let diff = fs::read_to_string(out.join("dry-run.diff")).unwrap();
    assert!(
        diff.contains("-PROMPT=")
            && diff.contains(
                "+builtin source ${FLAZSH_HOME:-$HOME/.local/share/flazsh}/store/current/init.zsh"
            )
    );
    assert_eq!(f.tree(), before, "home must be untouched");
    // Dry-run apply writes nothing.
    assert!(
        String::from_utf8_lossy(&f.sh(&out.join("apply.sh"), false).stdout).contains("dry run")
    );
    assert_eq!(f.tree(), before);
    for name in [
        "backup.sh",
        "apply.sh",
        "rollback.sh",
        "preflight.sh",
        "install-assets.sh",
        "build-store.sh",
    ] {
        assert!(
            Command::new("sh")
                .arg("-n")
                .arg(out.join(name))
                .status()
                .unwrap()
                .success(),
            "{name}"
        );
    }
}

#[test]
fn refuses_output_outside_a_tmp_directory() {
    let f = fixture("cutover-refuse", false, VANILLA);
    let bad = PathBuf::from("cutover-not-tmp");
    assert!(!f.prepare(&bad).status.success());
    assert!(!bad.exists());
    let up = f.root.join("..").join("..").join("cutover-escape");
    assert!(!f.prepare(&up).status.success());
    assert!(!up.exists());
}

/// Apply, then roll back: every byte of home returns, and the candidate was live in between.
fn round_trip(f: &Fixture) {
    let before = f.tree();
    let out = prepared(f);
    let apply = apply_copy(&out);
    let cand = fs::read_to_string(out.join("zshrc.candidate")).unwrap();
    let rc = f.dir().join(".zshrc");
    let original = fs::read(&rc).unwrap();
    let r = f.sh(&apply, true);
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(fs::read_to_string(&rc).unwrap(), cand);
    assert_eq!(
        fs::read(f.dir().join(".zshrc.pre-flazsh")).unwrap(),
        original
    );
    assert!(leftovers(f).is_empty(), "{:?}", leftovers(f));
    // Re-applying must not replace the saved previous config with the installed candidate.
    assert!(f.sh(&apply, true).status.success());
    assert_eq!(
        fs::read(f.dir().join(".zshrc.pre-flazsh")).unwrap(),
        original
    );
    let r = f.sh(&out.join("rollback.sh"), false);
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(f.tree(), before, "rollback must restore every byte");
    assert!(leftovers(f).is_empty());
}

#[test]
fn hand_edited_candidate_is_named_by_prepare_and_saved_by_apply() {
    let f = fixture("cutover-hand-edited", false, OH_MY_ZSH);
    let out = prepared(&f);
    let apply = apply_copy(&out);
    assert!(f.sh(&apply, true).status.success());
    let rc = f.dir().join(".zshrc");
    let edited = format!(
        "[[ -n $AGENT_SHELL ]] && return\n{}export FAYE_EDIT=1\nfpath+=(~/.zfunc)\n",
        fs::read_to_string(&rc).unwrap()
    );
    fs::write(&rc, &edited).unwrap();

    // prepare names each added line and still reports the real setup, not the candidate.
    let r = f.prepare(&out);
    let text = String::from_utf8_lossy(&r.stdout).into_owned();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    assert!(text.contains("3 hand-edited line(s)"), "{text}");
    for line in [
        "[[ -n $AGENT_SHELL ]] && return",
        "export FAYE_EDIT=1",
        "fpath+=(~/.zfunc)",
    ] {
        assert!(text.contains(&format!("  {line}\n")), "{text}");
    }
    assert!(text.contains("setup: oh-my-zsh"), "{text}");

    // apply replaces the file, but only after saving the edited one byte for byte.
    let r = f.sh(&apply_copy(&out), true);
    let said = String::from_utf8_lossy(&r.stdout).into_owned();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    assert!(
        said.contains("candidate with later edits; saved to"),
        "{said}"
    );
    let state = f.home.join(".local/state/flazsh-cutover");
    let saved: Vec<PathBuf> = fs::read_dir(&state)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("edited-")
        })
        .collect();
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!(fs::read_to_string(saved[0].join(".zshrc")).unwrap(), edited);
    assert_eq!(
        fs::read_to_string(&rc).unwrap(),
        fs::read_to_string(out.join("zshrc.candidate")).unwrap()
    );
    // The rollback target and the build input are still the previous config.
    assert_eq!(
        fs::read_to_string(state.join("latest/.zshrc")).unwrap(),
        OH_MY_ZSH[0].1
    );
    assert_eq!(
        fs::read_to_string(f.dir().join(".zshrc.pre-flazsh")).unwrap(),
        OH_MY_ZSH[0].1
    );
    // An unedited candidate is not saved again.
    let r = f.prepare(&out);
    assert!(!String::from_utf8_lossy(&r.stdout).contains("hand-edited line"));
    assert!(f.sh(&apply_copy(&out), true).status.success());
    assert_eq!(
        fs::read_dir(&state).unwrap().count(),
        3,
        "backup, latest, one edited copy"
    );
}

#[test]
fn prepare_and_the_scripts_say_what_to_run_next() {
    let f = fixture("cutover-next-steps", false, VANILLA);
    let out = f.root.join("stage");
    let r = f.prepare(&out);
    let text = String::from_utf8_lossy(&r.stdout).into_owned();
    let at = |name: &str| text.find(name).unwrap_or_else(|| panic!("{name}: {text}"));
    let order = [
        "backup.sh",
        "install-assets.sh",
        "build-store.sh",
        "apply.sh",
        "rollback.sh",
    ];
    assert!(
        order.windows(2).all(|pair| at(pair[0]) < at(pair[1])),
        "{text}"
    );

    // Nothing installed yet: build-store names the script that provides its tool.
    let r = f.sh(&out.join("build-store.sh"), false);
    let said = String::from_utf8_lossy(&r.stderr).into_owned();
    assert!(!r.status.success());
    assert!(said.contains("install-assets.sh first"), "{said}");
    assert!(
        !f.home.join(".local/share/flazsh").exists(),
        "nothing written before the check"
    );

    // preflight pairs every failed check with its fix.
    let r = f.sh(&out.join("preflight.sh"), false);
    let said = String::from_utf8_lossy(&r.stdout).into_owned();
    assert!(!r.status.success());
    let fails = said.lines().filter(|line| line.starts_with("FAIL")).count();
    let fixes = said
        .lines()
        .filter(|line| line.starts_with("      fix: "))
        .count();
    assert!(fails >= 5 && fails == fixes, "{said}");
    assert!(
        said.contains("fix: run sh ") && said.contains("/install-assets.sh"),
        "{said}"
    );
    assert!(said.contains("/build-store.sh"), "{said}");
    assert!(
        said.contains("ok    live .zshrc unchanged since review"),
        "{said}"
    );
    assert!(said.ends_with("then run apply.sh again\n"), "{said}");
}

#[test]
fn vanilla_apply_then_rollback_restores_bytes() {
    round_trip(&fixture("cutover-vanilla", false, VANILLA));
}

#[test]
fn oh_my_zsh_apply_then_rollback_restores_bytes() {
    round_trip(&fixture("cutover-omz", false, OH_MY_ZSH));
}

#[test]
fn zinit_apply_then_rollback_restores_bytes() {
    round_trip(&fixture("cutover-zinit", false, ZINIT));
}

#[test]
fn zdotdir_is_honoured_and_home_is_left_alone() {
    let f = fixture("cutover-zdotdir", true, OH_MY_ZSH);
    fs::write(f.home.join(".zshrc"), "echo decoy\n").unwrap();
    let out = prepared(&f);
    assert!(fs::read_to_string(out.join("apply.sh"))
        .unwrap()
        .contains(&format!("Z=\"{}\"", f.dir().display())));
    round_trip(&f);
    assert_eq!(
        fs::read_to_string(f.home.join(".zshrc")).unwrap(),
        "echo decoy\n"
    );
}

#[test]
fn a_symlinked_or_read_only_zshrc_gets_one_line_and_nothing_else() {
    let f = fixture("cutover-symlink", false, &[]);
    let managed = f.root.join("dotfiles");
    fs::create_dir_all(&managed).unwrap();
    fs::write(managed.join("zshrc"), "echo managed\n").unwrap();
    symlink(managed.join("zshrc"), f.home.join(".zshrc")).unwrap();
    let before = f.tree();
    let out = f.root.join("stage");
    let r = f.prepare(&out);
    let said = String::from_utf8_lossy(&r.stdout);
    assert!(
        r.status.success() && said.contains("is a symlink") && said.contains("builtin source"),
        "{said}"
    );
    assert!(!out.exists(), "nothing is staged");
    assert_eq!(
        (f.tree(), fs::read_to_string(managed.join("zshrc")).unwrap()),
        (before, "echo managed\n".into())
    );

    let g = fixture("cutover-readonly", false, VANILLA);
    fs::set_permissions(g.home.join(".zshrc"), fs::Permissions::from_mode(0o444)).unwrap();
    let r = g.prepare(&g.root.join("stage"));
    assert!(String::from_utf8_lossy(&r.stdout).contains("is read-only"));
    assert!(!g.root.join("stage").exists());
    fs::set_permissions(g.home.join(".zshrc"), fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn rollback_restores_zshenv_and_zprofile_too() {
    let f = fixture("cutover-env", false, OH_MY_ZSH);
    let out = prepared(&f);
    assert!(f.sh(&out.join("backup.sh"), false).status.success());
    for name in [".zshrc", ".zshenv", ".zprofile"] {
        fs::write(f.home.join(name), "echo changed\n").unwrap();
    }
    let before = fs::read(f.home.join(".zshenv")).unwrap();
    assert_eq!(before, b"echo changed\n");
    assert!(f.sh(&out.join("rollback.sh"), false).status.success());
    assert_eq!(
        fs::read(f.home.join(".zshenv")).unwrap(),
        b"export EDITOR=vi"
    );
    assert!(fs::read_to_string(f.home.join(".zprofile"))
        .unwrap()
        .contains("$HOME/bin"));
}

#[test]
fn apply_failure_leaves_old_files_intact() {
    let f = fixture("cutover-failure", false, VANILLA);
    let before = f.tree();
    let out = prepared(&f);
    let apply = apply_copy(&out);
    // A directory that cannot be written makes the staging copy fail.
    let chmod = |m: &str| {
        Command::new("chmod").arg(m).arg(&f.home).status().unwrap();
    };
    chmod("555");
    let r = f.sh(&apply, true);
    chmod("755");
    assert!(!r.status.success());
    assert_eq!(f.tree(), before);
}

#[test]
fn candidate_loads_flazsh_unconditionally() {
    let f = fixture("cutover-candidate", false, VANILLA);
    let out = prepared(&f);
    fs::write(f.home.join(".zshrc.pre-flazsh"), "print previous-ran\n").unwrap();
    let fh = f.home.join(".local/share/flazsh");
    fs::create_dir_all(fh.join("store/current")).unwrap();
    fs::create_dir_all(fh.join("runtime")).unwrap();
    fs::write(fh.join("store/current/init.zsh"), "print gen-ran\n").unwrap();
    fs::write(
        fh.join("runtime/init.zsh"),
        "print adapter-ran $FLAZSH_HISTORY_ENABLED $FLAZSH_DIRECTORIES_ENABLED\n",
    )
    .unwrap();
    let run = || {
        let o = Command::new("zsh")
            .args(["-f", "-c"])
            .arg(format!("source {}/zshrc.candidate", out.display()))
            .env("HOME", &f.home)
            .env_remove("FLAZSH_HOME")
            .output()
            .unwrap();
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };
    let s = run();
    assert!(
        s.contains("gen-ran") && s.contains("adapter-ran 1 1") && !s.contains("previous-ran"),
        "{s}"
    );
    // No kill switch, no fallback: a failing runtime never runs the previous rc.
    fs::write(fh.join("disable"), "").unwrap();
    fs::write(fh.join("runtime/init.zsh"), "return 1\n").unwrap();
    let s = run();
    assert!(s.contains("gen-ran") && !s.contains("previous-ran"), "{s}");
}

/// Run `zsh -f -c script` with a 20 s ceiling so a hang fails instead of blocking.
fn zsh_bounded(home: &Path, script: &str, extra: &[(&str, &str)]) -> String {
    let mut c = Command::new("zsh");
    c.args(["-f", "-c", script])
        .env("HOME", home)
        .env_remove("CLAUDECODE")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    for (k, v) in extra {
        c.env(k, v);
    }
    let mut child = c.spawn().unwrap();
    let t0 = std::time::Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if t0.elapsed().as_secs() > 20 {
            child.kill().unwrap();
            panic!("zsh did not terminate");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mut s = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut s).unwrap();
    s
}

#[test]
fn install_assets_compiles_zwc_and_installs_ctl_atomically() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture("cutover-assets", false, VANILLA);
    let (root, home) = (f.root.clone(), f.home.clone());
    // Fake repo: the binary stages with repo = current dir.
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("flazsh-module")).unwrap();
    fs::create_dir_all(repo.join("target/release")).unwrap();
    fs::write(repo.join("flazsh-module/a.zsh"), "_a() { print a; }\n").unwrap();
    fs::write(repo.join("flazsh-module/b.zsh"), "_b() { print b; }\n").unwrap();
    // The real allocator guard must ride along with the runtime assets.
    fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../flazsh-module/allocator.zsh"
        ),
        repo.join("flazsh-module/allocator.zsh"),
    )
    .unwrap();
    fs::write(repo.join("flazsh-module/flazsh.zig"), "").unwrap();
    // A signable Mach-O stands in for the module.
    fs::copy("/usr/bin/true", repo.join("flazsh-module/flazsh.so")).unwrap();
    fs::copy("/usr/bin/true", repo.join("target/release/flazsh-ctl")).unwrap();
    fs::copy("/usr/bin/true", repo.join("target/release/flazsh-build")).unwrap();
    Command::new("touch")
        .args(["-t", "203001010000"])
        .arg(repo.join("flazsh-module/flazsh.so"))
        .status()
        .unwrap();
    let out = root.join("stage");
    let r = Command::new(env!("CARGO_BIN_EXE_flazsh-cutover"))
        .arg("prepare")
        .arg(&out)
        .env("HOME", &home)
        .env_remove("ZDOTDIR")
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let fh = home.join("fh");
    for _ in 0..2 {
        let r = Command::new("sh")
            .arg(out.join("install-assets.sh"))
            .env("HOME", &home)
            .env("FLAZSH_HOME", &fh)
            .output()
            .unwrap();
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    }
    let rt = fh.join("runtime");
    assert_eq!(fs::metadata(&rt).unwrap().permissions().mode() & 0o222, 0);
    for f in [
        "a.zsh",
        "a.zsh.zwc",
        "b.zsh.zwc",
        "allocator.zsh",
        "allocator.zsh.zwc",
        "flazsh.so",
        "flazsh.bundle",
    ] {
        assert!(rt.join(f).is_file(), "{f}");
        assert_eq!(
            fs::metadata(rt.join(f)).unwrap().permissions().mode() & 0o222,
            0,
            "published asset must be read-only: {f}"
        );
    }
    // The compiled file loads and works from the immutable dir.
    let s = zsh_bounded(&home, &format!("source {}/a.zsh; _a", rt.display()), &[]);
    assert_eq!(s.trim(), "a");
    // Checksum covers sources + module only: assets dir name is stable across runs.
    assert_eq!(fs::read_dir(fh.join("assets")).unwrap().count(), 1);
    for tool in ["flazsh-ctl", "flazsh-build"] {
        let installed = fh.join("bin").join(tool);
        assert!(
            installed.is_file() && fs::metadata(&installed).unwrap().len() > 0,
            "{tool}"
        );
    }
    let stray: Vec<_> = fs::read_dir(fh.join("bin"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(stray.is_empty());
    // Cleanup so the next fixture run can delete read-only assets.
    let _ = Command::new("chmod").args(["-R", "u+w"]).arg(&fh).status();
}

#[test]
fn help_exits_zero() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_flazsh-cutover"))
        .arg("--help")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("usage: flazsh-cutover"));
    let bin = env!("CARGO_BIN_EXE_flazsh-cutover");
    let version = std::process::Command::new(bin)
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(version.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("flazsh-cutover {}", env!("CARGO_PKG_VERSION"))
    );
    let bad = std::process::Command::new(bin)
        .arg("no-such-command")
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    let err = String::from_utf8_lossy(&bad.stderr);
    assert!(err.starts_with("usage: flazsh-cutover"), "{err}");
}
