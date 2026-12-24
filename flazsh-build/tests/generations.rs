use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.tmp");
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let token = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let serial = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!(
            "compiler-test-{}-{token}-{serial}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn build(&self) -> Output {
        self.build_with(&[])
    }
    fn build_with(&self, env: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_flazsh-build"))
            .envs(env.iter().copied())
            .env_remove("CLAUDECODE")
            .env("FLAZSH_PROFILE_RC", self.0.join("owner.zsh"))
            .env("FIXTURE_AUTOLOAD_DIR", self.0.join("functions"))
            .arg(self.0.join("input.zsh"))
            .arg(self.0.join("store"))
            .output()
            .unwrap()
    }
    fn shell(&self, code: &str) -> Output {
        self.shell_with(code, &[])
    }
    fn shell_with(&self, code: &str, env: &[(&str, &str)]) -> Output {
        Command::new("/bin/zsh")
            .envs(env.iter().copied())
            .args(["-dfi", "-c", code, "fixture"])
            .arg(self.0.join("store/current/init.zsh"))
            .output()
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // Make our immutable test generations removable, without touching any
        // published store outside this uniquely named fixture directory.
        let generations = self.0.join("store/generations");
        if let Ok(entries) = fs::read_dir(generations) {
            for entry in entries.flatten() {
                let _ = fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o700));
            }
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn ok(output: &Output) {
    assert!(
        output.status.success(),
        "status={} stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn roundtrip_shell_state_and_runtime_identity() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("functions")).unwrap();
    fs::write(
        fixture.0.join("functions/fixture_disk"),
        "print -r -- from-disk\n",
    )
    .unwrap();
    fs::write(
        fixture.0.join("input.zsh"),
        r#"
typeset -ga FLAZSH_BUILD_GLOBALS=(MY_CONFIG precmd_functions)
typeset -gA MY_CONFIG=(greeting 'hello world')
typeset -ga precmd_functions=(greet)
greet() { print -r -- "$MY_CONFIG[greeting]"; }
live_identity() { print -r -- "$$"; }
custom_widget() { LBUFFER+='x'; }
alias hi='greet'
alias -g EVERY='hello world'
alias -s txt=cat
unalias run-help
path=(/fixture/bin $path)
cdpath=(/fixture/cd)
PROMPT='fixture %~ %# '
RPROMPT='fixture-right'
WORDCHARS='*?'
setopt extendedglob noclobber
zstyle ':fixture:*' choice 'a b'
zle -N fixture-widget custom_widget
bindkey -N fixture
bindkey -M fixture '^X' fixture-widget
bindkey -A fixture main
bindkey -D command
alias bindkey='false'
hash -d 'fixture_named=/fixture/a "quoted" path'
named_directory() { print -r -- ~fixture_named; }
alias hash='false'
math_answer() { (( 42 )); }
builtin functions -M math_answer 0 0
autoload -Uz compinit
fpath=("$FIXTURE_AUTOLOAD_DIR" $fpath)
autoload -Uz fixture_disk
"#,
    )
    .unwrap();
    ok(&fixture.build());
    let result = fixture.shell(
        r#"
source "$1" || exit 1
[[ $(greet) == 'hello world' ]] || exit 2
[[ $precmd_functions == greet ]] || exit 3
[[ $options[extendedglob] == on && $options[clobber] == off ]] || exit 4
[[ $aliases[hi] == greet && $galiases[EVERY] == 'hello world' && $saliases[txt] == cat ]] || exit 5
zstyle -s ':fixture:thing' choice value
[[ $value == 'a b' ]] || exit 6
[[ $(builtin bindkey -M fixture '^X') == *fixture-widget ]] || exit 7
[[ $(builtin bindkey -M main '^X') == *fixture-widget ]] || exit 8
[[ $widgets[fixture-widget] == user:custom_widget ]] || exit 9
[[ $functions[compinit] == *'builtin autoload -XU'* ]] || exit 10
[[ $(live_identity) == $$ ]] || exit 11
[[ $fpath[1] == */functions && $fpath[1] != */functions.zwc ]] || exit 12
[[ $path[1] == /fixture/bin && $PATH == /fixture/bin:* ]] || exit 13
[[ $cdpath[1] == /fixture/cd && $CDPATH == /fixture/cd ]] || exit 14
[[ $PROMPT == 'fixture %~ %# ' && $RPROMPT == fixture-right && $WORDCHARS == '*?' ]] || exit 15
(( ! ${+aliases[run-help]} )) || exit 16
builtin bindkey -M command >/dev/null 2>&1 && exit 17
[[ $(fixture_disk) == from-disk ]] || exit 18
[[ $nameddirs[fixture_named] == '/fixture/a "quoted" path' ]] || exit 19
[[ $(named_directory) == '/fixture/a "quoted" path' ]] || exit 20
[[ $((math_answer())) == 42 ]] || exit 21
print success
"#,
    );
    ok(&result);
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "success");
}

#[test]
fn replay_keeps_path_entries_the_caller_added() {
    const BUILD_PATH: &str = "/usr/bin:/bin";
    let print_path = r#"source "$1" || exit 1; print -r -- "$PATH""#;
    let edited = Fixture::new();
    fs::write(
        edited.0.join("input.zsh"),
        "typeset -U path\npath=(/fixture/head $path /fixture/tail)\n",
    )
    .unwrap();
    ok(&edited.build_with(&[("PATH", BUILD_PATH)]));
    // An unchanged caller sees exactly the rc's result.
    let same = edited.shell_with(print_path, &[("PATH", BUILD_PATH)]);
    ok(&same);
    assert_eq!(
        String::from_utf8_lossy(&same.stdout).trim(),
        "/fixture/head:/usr/bin:/bin:/fixture/tail"
    );
    // A caller's own entry sits where the rc expanded $path, as in stock zsh.
    let caller = edited.shell_with(print_path, &[("PATH", "/caller/bin:/usr/bin:/bin")]);
    ok(&caller);
    assert_eq!(
        String::from_utf8_lossy(&caller.stdout).trim(),
        "/fixture/head:/caller/bin:/usr/bin:/bin:/fixture/tail"
    );
    // An rc that replaces the value outright still wins over the caller.
    let replaced = Fixture::new();
    fs::write(replaced.0.join("input.zsh"), "path=(/fixture/only)\n").unwrap();
    ok(&replaced.build_with(&[("PATH", BUILD_PATH)]));
    let result = replaced.shell_with(print_path, &[("PATH", "/caller/bin:/usr/bin:/bin")]);
    ok(&result);
    assert_eq!(
        String::from_utf8_lossy(&result.stdout).trim(),
        "/fixture/only"
    );
}

#[test]
fn partially_enabled_modules_replay_only_their_captured_features() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("input.zsh"),
        "zmodload -F zsh/files b:zf_mkdir\nzmodload -F zsh/stat b:zstat\nzmodload zsh/datetime\n",
    )
    .unwrap();
    ok(&fixture.build());
    let result = fixture.shell(
        r#"
source "$1" || exit 1
# Full load would turn these into builtins that shadow /bin/rm and /usr/bin/stat.
[[ $(builtin whence -w rm mv ln chmod stat) != *builtin* ]] || exit 2
[[ $(builtin whence -w zf_mkdir) == *builtin ]] || exit 3
[[ $(builtin whence -w zstat) == *builtin ]] || exit 4
[[ $(builtin whence -w strftime) == *builtin ]] || exit 5
print success
"#,
    );
    ok(&result);
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "success");
}

#[test]
fn captured_modules_load_on_first_use_except_load_time_state() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("input.zsh"),
        "zmodload zsh/zpty zsh/complist zsh/param/private\nzmodload -F zsh/files b:zf_mkdir\nprivate_user() { local -P hidden=ok; print -r -- $hidden; }\n",
    )
    .unwrap();
    ok(&fixture.build());
    let result = fixture.shell(
        r#"
source "$1" || exit 1
loaded() { builtin zmodload -e $1 }
# Profile modules wait for first use; capture's own parameter inspection loads none.
for m in zsh/zpty zsh/files zsh/watch zsh/terminfo zsh/sched; do loaded $m && exit 2; done
# complist has no features: its menuselect keymap exists only once it is loaded.
loaded zsh/complist || exit 3
# param/private adds `local -P` when loaded, which no feature stub provides.
[[ $(private_user) == ok ]] || exit 10
[[ ${(f)"$(builtin bindkey -l)"} == *menuselect* ]] || exit 4
[[ $(builtin whence -w zpty) == *builtin ]] || exit 5
builtin zpty -L >/dev/null || exit 6
loaded zsh/zpty || exit 7
zf_mkdir -p -- "${1:h:h:h}/zf-probe" || exit 8
[[ $(builtin whence -w rm mv) != *builtin* ]] || exit 9
print success
"#,
    );
    ok(&result);
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "success");
}

#[test]
fn a_function_whose_body_another_copies_is_loaded_eagerly() {
    // zsh-autocomplete installs wrappers as `functions[$1]="$functions[.impl:$1]"`.
    // A lazily loaded source is an autoload stub, and the copy then fails with
    // "function definition file not found"; that broke its completion list.
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("input.zsh"),
        ".plugin:impl:target() { print -r -- wrapped; }\n\
         .plugin:shadow() { functions[$1]=\"$functions[.plugin:impl:$1]\"; }\n\
         .plugin:literal() { print -r -- literal; }\n\
         .plugin:copy-literal() { functions[copied]=\"$functions[.plugin:literal]\"; }\n\
         .plugin:patch() { functions[old:$1]=\"$functions[$1]\"; }\n\
         untouched() { print -r -- lazy; }\n",
    )
    .unwrap();
    ok(&fixture.build());
    let result = fixture.shell(
        r#"
source "$1" || exit 1
stub() { [[ $functions[$1] == *'autoload -X'* ]] }
stub .plugin:impl:target && exit 2
stub .plugin:literal && exit 3
# Only names a copy can reach load early; a bare `$functions[$1]` names none.
stub untouched || exit 4
stub .plugin:shadow || exit 5
.plugin:shadow target
[[ $(target 2>&1) == wrapped ]] || exit 6
.plugin:copy-literal
[[ $(copied 2>&1) == literal ]] || exit 7
[[ $(untouched) == lazy ]] || exit 8
print success
"#,
    );
    ok(&result);
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "success");
}

#[test]
fn a_subscript_with_brackets_inside_still_names_its_functions() {
    // zinit reads `$functions[.zinit-formatter-$match[7]]`. Cut off at the first bracket it
    // was a bad pattern, which ended the capture without its state file.
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("input.zsh"),
        ".plugin:fmt-url() { print -r -- url; }\n\
         .plugin:format() { print -r -- \"$functions[.plugin:fmt-$match[1]]\"; }\n\
         untouched() { print -r -- lazy; }\n",
    )
    .unwrap();
    ok(&fixture.build());
    let result = fixture.shell(
        r#"
source "$1" || exit 1
[[ $functions[.plugin:fmt-url] == *'autoload -X'* ]] && exit 2
[[ $functions[untouched] == *'autoload -X'* ]] || exit 3
"#,
    );
    ok(&result);
}

#[test]
fn a_function_autoloaded_by_absolute_path_keeps_its_directory() {
    // znap autoloads its helpers by absolute path, from a directory not on fpath.
    // A replay by bare name searched fpath and failed at every prompt.
    let fixture = Fixture::new();
    let directory = fixture.0.join("off-fpath");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("..plugin.helper"), "print -r -- helper-ok\n").unwrap();
    fs::write(
        fixture.0.join("input.zsh"),
        format!(
            "autoload -Uz {}\n",
            directory.join("..plugin.helper").display()
        ),
    )
    .unwrap();
    ok(&fixture.build());
    let result = fixture.shell(
        r#"
source "$1" || exit 1
(( ${fpath[(I)*off-fpath*]} )) && exit 2
[[ $functions[..plugin.helper] == *'autoload -X'* ]] || exit 3
[[ $(..plugin.helper 2>&1) == helper-ok ]] || exit 4
print success
"#,
    );
    ok(&result);
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "success");
}

#[test]
fn content_address_reuse_and_previous_generation_survives() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("input.zsh"), "version() { print first; }\n").unwrap();
    let first = fixture.build();
    ok(&first);
    let repeated = fixture.build();
    ok(&repeated);
    assert_eq!(first.stdout, repeated.stdout);
    let old = fs::read_link(fixture.0.join("store/current")).unwrap();
    let old_digest = fs::read(fixture.0.join("store").join(&old).join("functions.zwc")).unwrap();
    fs::write(fixture.0.join("input.zsh"), "version() { print second; }\n").unwrap();
    ok(&fixture.build());
    assert_ne!(old, fs::read_link(fixture.0.join("store/current")).unwrap());
    assert_eq!(
        old_digest,
        fs::read(fixture.0.join("store").join(&old).join("functions.zwc")).unwrap()
    );
    assert_eq!(
        fs::metadata(fixture.0.join("store").join(&old).join("functions.zwc"))
            .unwrap()
            .permissions()
            .mode()
            & 0o222,
        0
    );
    let result = fixture.shell("source \"$1\"; version");
    ok(&result);
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "second");
    // A failed capture cannot disturb the selected generation.
    let current = fs::read_link(fixture.0.join("store/current")).unwrap();
    fs::write(fixture.0.join("input.zsh"), "return 7\n").unwrap();
    assert!(!fixture.build().status.success());
    assert_eq!(
        current,
        fs::read_link(fixture.0.join("store/current")).unwrap()
    );
}

#[test]
fn unknown_globals_and_declared_process_identity_fail_closed() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("input.zsh"), "MY_CONFIG=unlisted\n").unwrap();
    let result = fixture.build();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("uncaptured global: MY_CONFIG"));
    fs::write(
        fixture.0.join("input.zsh"),
        "typeset -ga FLAZSH_BUILD_GLOBALS=(PLUGIN_SESSION)\nPLUGIN_SESSION=$$\n",
    )
    .unwrap();
    let result = fixture.build();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("process identity cannot be captured"));
    fs::write(fixture.0.join("input.zsh"), "export SHELL=changed\n").unwrap();
    let result = fixture.build();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("uncaptured global: SHELL"));
    fs::write(
        fixture.0.join("input.zsh"),
        "readonly NEW_CONSTANT=unsupported\n",
    )
    .unwrap();
    assert!(!fixture.build().status.success());
}

#[test]
fn already_expanded_process_identity_is_rejected() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("input.zsh"), "PROMPT=\"$$\"\n").unwrap();
    let result = fixture.build();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("literal build-process PID"));
}

#[test]
fn concurrent_publish_never_replaces_an_existing_digest() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("input.zsh"),
        "test_function() { print stable; }\n",
    )
    .unwrap();
    let children: Vec<_> = (0..4)
        .map(|_| {
            Command::new(env!("CARGO_BIN_EXE_flazsh-build"))
                .arg(fixture.0.join("input.zsh"))
                .arg(fixture.0.join("store"))
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let results: Vec<_> = children
        .into_iter()
        .map(|child| child.wait_with_output().unwrap())
        .collect();
    for result in &results {
        ok(result);
        assert_eq!(result.stdout, results[0].stdout);
    }
    assert_eq!(
        fs::read_dir(fixture.0.join("store/generations"))
            .unwrap()
            .count(),
        1
    );
    let result = fixture.shell("source \"$1\"; test_function");
    ok(&result);
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "stable");
}

#[test]
fn owner_profile_preserves_editor_config_and_separates_runtime_hooks() {
    let fixture = Fixture::new();
    let profile = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("profile.zsh");
    fs::write(
        fixture.0.join("input.zsh"),
        format!("source '{}'\n", profile.display()),
    )
    .unwrap();
    fs::write(
        fixture.0.join("owner.zsh"),
        r#"
zmodload zsh/complist
zmodload zsh/datetime
zmodload zsh/param/private
typeset -gA EDITOR_CONFIG=(message preserved)
HISTDB_SESSION=$$
_zsh_prompt_rs_precmd() { :; }
_histdb_rs_update_outcome() { :; }
keep_prompt() { :; }
keep_widget() { print -r -- $EDITOR_CONFIG[message]; }
private_config() { private -i local_config=2; print -r -- $local_config; }
typeset -ga precmd_functions=(keep_prompt _zsh_prompt_rs_precmd _histdb_rs_update_outcome)
zle -N fixture-editor keep_widget
bindkey -M viins '^T' fixture-editor
zstyle ':fixture:*' config retained
alias fixture-alias='keep_widget'
"#,
    )
    .unwrap();
    ok(&fixture.build());
    let result = fixture.shell(
        r#"
source "$1" || exit 1
[[ $precmd_functions == keep_prompt ]] || exit 2
[[ $(keep_widget) == preserved ]] || exit 3
(( ! ${+HISTDB_SESSION} )) || exit 4
zmodload -e zsh/complist || exit 5
[[ $(builtin bindkey -M viins '^T') == *fixture-editor ]] || exit 6
[[ $widgets[fixture-editor] == user:keep_widget ]] || exit 7
(( ${+functions[_zsh_prompt_rs_precmd]} && ${+functions[_histdb_rs_update_outcome]} )) || exit 8
[[ $(private_config) == 2 ]] || exit 9
"#,
    );
    ok(&result);
    assert!(
        result.stderr.is_empty(),
        "unexpected protected-map/module restore error"
    );
    let runtime = fs::read_to_string(fixture.0.join("store/current/runtime-required.txt")).unwrap();
    assert!(runtime.lines().any(|name| name == "HISTDB_SESSION"));
    let globals = fs::read_to_string(fixture.0.join("store/current/globals.zsh")).unwrap();
    assert!(!globals.contains("HISTDB_SESSION="));
    fs::write(
        fixture.0.join("owner.zsh"),
        "readonly UNKNOWN_PLUGIN_CONSTANT=unsupported\n",
    )
    .unwrap();
    let result = fixture.build();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("readonly: UNKNOWN_PLUGIN_CONSTANT"));
}

#[test]
fn hidden_parameters_keep_their_values() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("input.zsh"),
        r#"
typeset -ga FLAZSH_BUILD_GLOBALS=(hidden_scalar hidden_list hidden_table)
typeset -gH hidden_scalar=kept
typeset -gHa hidden_list=(one two)
typeset -gHA hidden_table=(key value)
"#,
    )
    .unwrap();
    ok(&fixture.build());
    ok(&fixture.shell(
        r#"
source "$1" || exit 1
[[ $hidden_scalar == kept && $hidden_list[2] == two && $hidden_table[key] == value ]] || exit 2
[[ ${(t)hidden_scalar} == *hideval* && ${(t)hidden_table} == *hideval* ]] || exit 3
"#,
    ));
}

/// compinit declares its tables hidden; without them Tab only beeps.
#[test]
fn hidden_parameters_from_compinit_survive_the_owner_profile() {
    let fixture = Fixture::new();
    let profile = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("profile.zsh");
    fs::write(
        fixture.0.join("input.zsh"),
        format!("source '{}'\n", profile.display()),
    )
    .unwrap();
    fs::write(
        fixture.0.join("owner.zsh"),
        format!(
            "autoload -Uz compinit && compinit -u -d '{}'\n",
            fixture.0.join("zcompdump").display()
        ),
    )
    .unwrap();
    ok(&fixture.build());
    ok(&fixture.shell(
        r#"
source "$1" || exit 1
(( $#_comps > 100 && $#_comp_options )) || exit 2
[[ $_comp_setup == *localtraps* && $_comps[cd] == _cd ]] || exit 3
"#,
    ));
}

#[test]
fn powerlevel10k_is_a_replaced_prompt_provider_and_never_captured() {
    let fixture = Fixture::new();
    let profile = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("profile.zsh");
    fs::write(
        fixture.0.join("input.zsh"),
        format!("source '{}'\n", profile.display()),
    )
    .unwrap();
    let theme = fixture.0.join("p10k/internal");
    fs::create_dir_all(&theme).unwrap();
    fs::write(
        theme.join("p10k.zsh"),
        r#"
typeset -gr __p9k_colors=256 __p9k_dump_file=/nonexistent __p9k_zshrc_u=1
typeset -g _p9k__timer_start=1 P9K_TTY=old POWERLEVEL9K_MODE=nerdfont
typeset -ga precmd_functions=(keep_prompt _p9k_precmd)
_p9k_precmd() { :; }
_p9k_helper() { :; }
_p9k_line_init() { zle .reset-prompt; }
_p9k_accept_line() { zle .accept-line; }
p10k() { :; }
builtin functions -M _p9k_on_expand 0 0 _p9k_helper
prompt_powerlevel9k_teardown() { PROMPT='%m%# '; }
zle -N zle-line-init _p9k_line_init
zle -N accept-line _p9k_accept_line
zle -N p9k-key _p9k_helper
bindkey -M viins '^P' p9k-key
"#,
    )
    .unwrap();
    fs::write(
        fixture.0.join("owner.zsh"),
        format!(
            r#"
zmodload zsh/langinfo
keep_prompt() {{ :; }}
-dash-named() {{ print -r -- dash; }}
fpath=('{root}' $fpath)
source '{root}/internal/p10k.zsh'
"#,
            root = fixture.0.join("p10k").display()
        ),
    )
    .unwrap();
    ok(&fixture.build());
    let current = fixture.0.join("store/current");
    for entry in fs::read_dir(&current).unwrap().flatten() {
        if let Ok(text) = fs::read_to_string(entry.path()) {
            assert!(
                !text.contains("p9k") && !text.contains("P9K_") && !text.contains("POWERLEVEL9K"),
                "{} mentions p10k",
                entry.path().display()
            );
        }
    }
    let result = fixture.shell(
        r#"
source "$1" || exit 1
[[ $precmd_functions == keep_prompt ]] || exit 2
(( ! ${+functions[p10k]} && ! ${+functions[_p9k_precmd]} )) || exit 3
[[ $widgets[accept-line] == builtin ]] || exit 4
(( ! ${+widgets[zle-line-init]} && ! ${+widgets[p9k-key]} )) || exit 5
[[ $(builtin bindkey -M viins '^P' 2>/dev/null) != *p9k* ]] || exit 6
[[ $(-dash-named) == dash ]] || exit 7
"#,
    );
    ok(&result);
}

fn dependency_fixture(fixture: &Fixture) {
    let deps = fixture.0.join("inputs");
    fs::create_dir_all(deps.join("functions")).unwrap();
    fs::write(deps.join("nested.zsh"), "# trusted nested input\n").unwrap();
    fs::write(
        fixture.0.join("input.zsh"),
        format!(
            "fpath=('{}/earlier' '{}')\nbuiltin source '{}/nested.zsh' 2>/dev/null\nfixture_loaded() {{ print loaded; }}\nautoload -Uz fixture_deferred\n",
            deps.display(), deps.join("functions").display(), deps.display()
        ),
    ).unwrap();
    fs::write(
        fixture.0.join("input.zsh.dependencies"),
        format!("{}\n", deps.display()),
    )
    .unwrap();
}

#[test]
fn compinit_dumps_are_never_dependency_inputs() {
    let fixture = Fixture::new();
    let nested = fixture.0.join("nested.zsh");
    let dump = fixture.0.join("dumps/any-name");
    fs::create_dir_all(dump.parent().unwrap()).unwrap();
    fs::write(&nested, "# trusted nested input\n").unwrap();
    fs::write(&dump, "#files: 1\tversion: 5.9\n_comps=()\n").unwrap();
    let config = fixture.0.join("input.zsh");
    fs::write(
        &config,
        format!(
            "builtin source '{}'\nbuiltin source '{}'\n",
            nested.display(),
            dump.display()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_flazsh-build"))
        .arg("deps")
        .arg(&config)
        .output()
        .unwrap();
    ok(&out);
    let roots = String::from_utf8(out.stdout).unwrap();
    assert!(roots.lines().any(|l| Path::new(l) == nested), "{roots}");
    assert!(!roots.lines().any(|l| Path::new(l) == dump), "{roots}");
}

fn verify_dependencies(fixture: &Fixture) -> Output {
    Command::new(env!("CARGO_BIN_EXE_flazsh-build"))
        .args(["verify"])
        .arg(fixture.0.join("store/current"))
        .output()
        .unwrap()
}

#[test]
fn dependency_content_invalidates_even_when_captured_state_is_identical() {
    let fixture = Fixture::new();
    dependency_fixture(&fixture);
    ok(&fixture.build());
    let original = fs::read_link(fixture.0.join("store/current")).unwrap();
    ok(&verify_dependencies(&fixture));
    fs::write(
        fixture.0.join("inputs/nested.zsh"),
        "# changed; same shell state\n",
    )
    .unwrap();
    assert!(!verify_dependencies(&fixture).status.success());
    ok(&fixture.build());
    assert_ne!(
        original,
        fs::read_link(fixture.0.join("store/current")).unwrap()
    );
    ok(&verify_dependencies(&fixture));
    ok(&fixture.shell("source \"$1\" && fixture_loaded"));
    // The already published image remains loadable after its inputs change.
    fs::write(fixture.0.join("inputs/nested.zsh"), "# changed again\n").unwrap();
    ok(&fixture.shell("source \"$1\" && fixture_loaded"));
}

#[test]
fn dependency_autoload_candidates_and_symlink_targets_are_covered() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    dependency_fixture(&fixture);
    fs::create_dir(fixture.0.join("external-functions")).unwrap();
    fs::remove_dir(fixture.0.join("inputs/functions")).unwrap();
    symlink(
        fixture.0.join("external-functions"),
        fixture.0.join("inputs/functions"),
    )
    .unwrap();
    ok(&fixture.build());
    // A missing deferred winner appearing in a symlink target invalidates.
    fs::write(
        fixture.0.join("external-functions/fixture_deferred"),
        "print lazy\n",
    )
    .unwrap();
    assert!(!verify_dependencies(&fixture).status.success());
    ok(&fixture.build());
    let result = fixture.shell("source \"$1\" && fixture_deferred");
    ok(&result);
    assert_eq!(result.stdout, b"lazy\n");
    fs::create_dir(fixture.0.join("inputs/earlier")).unwrap();
    fs::write(
        fixture.0.join("inputs/earlier/fixture_deferred"),
        "print earlier\n",
    )
    .unwrap();
    assert!(!verify_dependencies(&fixture).status.success());
    ok(&fixture.build());
    let earlier = fixture.shell("source \"$1\" && fixture_deferred");
    ok(&earlier);
    assert_eq!(earlier.stdout, b"earlier\n");
    // An adjacent compiled candidate is covered even when previously missing.
    fs::write(fixture.0.join("inputs/functions.zwc"), "candidate").unwrap();
    assert!(!verify_dependencies(&fixture).status.success());
}

#[test]
fn dependency_contract_rejects_uncovered_relative_and_store_inputs() {
    let fixture = Fixture::new();
    dependency_fixture(&fixture);
    fs::write(fixture.0.join("input.zsh"), "fpath=(relative)\n").unwrap();
    assert!(!fixture.build().status.success());
    fs::write(
        fixture.0.join("input.zsh"),
        "fpath=(/uncovered/functions)\n",
    )
    .unwrap();
    assert!(!fixture.build().status.success());
    fs::write(
        fixture.0.join("input.zsh"),
        format!("fpath=('{}/inputs/../uncovered')\n", fixture.0.display()),
    )
    .unwrap();
    assert!(!fixture.build().status.success());
    fs::write(fixture.0.join("input.zsh"), "fpath=()\n").unwrap();
    fs::write(
        fixture.0.join("input.zsh.dependencies"),
        format!("{}\n", fixture.0.join("store").display()),
    )
    .unwrap();
    assert!(!fixture.build().status.success());
    assert!(!fixture.0.join("store/current").exists());
}

#[test]
fn dependency_changes_during_capture_do_not_replace_current() {
    let fixture = Fixture::new();
    dependency_fixture(&fixture);
    ok(&fixture.build());
    let original = fs::read_link(fixture.0.join("store/current")).unwrap();
    let config = fs::read_to_string(fixture.0.join("input.zsh")).unwrap();
    fs::write(
        fixture.0.join("input.zsh"),
        format!(
            "{}\nprint changed >> '{}/inputs/nested.zsh'\n",
            config,
            fixture.0.display()
        ),
    )
    .unwrap();
    assert!(!fixture.build().status.success());
    assert_eq!(
        original,
        fs::read_link(fixture.0.join("store/current")).unwrap()
    );
}

#[test]
fn dependency_missing_root_and_symlink_cycle_fail_closed() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    dependency_fixture(&fixture);
    let sidecar = fixture.0.join("input.zsh.dependencies");
    let contract = fs::read_to_string(&sidecar).unwrap();
    fs::write(
        &sidecar,
        format!("{}{}\n", contract, fixture.0.join("optional").display()),
    )
    .unwrap();
    ok(&fixture.build());
    fs::create_dir(fixture.0.join("optional")).unwrap();
    assert!(!verify_dependencies(&fixture).status.success());
    symlink(fixture.0.join("inputs"), fixture.0.join("inputs/cycle")).unwrap();
    assert!(!fixture.build().status.success());
}

#[test]
fn dev_null_is_a_valid_dependency_input() {
    let fixture = Fixture::new();
    dependency_fixture(&fixture);
    // zinit sources /dev/null, so it gets listed; a link to it inside an input is the same case.
    std::os::unix::fs::symlink("/dev/null", fixture.0.join("inputs/null")).unwrap();
    let sidecar = fixture.0.join("input.zsh.dependencies");
    let contract = fs::read_to_string(&sidecar).unwrap();
    fs::write(&sidecar, format!("{contract}/dev/null\n")).unwrap();
    ok(&fixture.build());
}

#[test]
fn dependency_budget_and_missing_manifest_fail_closed() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("input.zsh"), "fixture_loaded() { :; }\n").unwrap();
    let built = fixture.build();
    ok(&built);
    let warning = String::from_utf8_lossy(&built.stderr);
    assert!(
        warning.contains("no ") && warning.contains(".dependencies sidecar"),
        "{warning}"
    );
    let rejected = verify_dependencies(&fixture);
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        error.contains("built without a .dependencies sidecar"),
        "{error}"
    );
    let missing = Command::new(env!("CARGO_BIN_EXE_flazsh-build"))
        .arg("verify")
        .arg(fixture.0.join("no-such-generation"))
        .output()
        .unwrap();
    assert!(!missing.status.success());
    let error = String::from_utf8_lossy(&missing.stderr);
    assert!(error.contains("no generation at"), "{error}");
    let original = fs::read_link(fixture.0.join("store/current")).unwrap();
    dependency_fixture(&fixture);
    let oversized = fs::File::create(fixture.0.join("inputs/oversized")).unwrap();
    oversized.set_len(128 * 1024 * 1024 + 1).unwrap();
    assert!(!fixture.build().status.success());
    assert_eq!(
        original,
        fs::read_link(fixture.0.join("store/current")).unwrap()
    );
}

#[test]
fn captured_providers_do_not_shadow_explicit_disk_reloads() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("functions")).unwrap();
    fs::write(
        fixture.0.join("functions/reloadable"),
        "print disk-provider\n",
    )
    .unwrap();
    fs::write(
        fixture.0.join("input.zsh"),
        r#"
fpath=("$FIXTURE_AUTOLOAD_DIR")
reloadable() { print captured-provider; }
reload_from_captured() {
  builtin unfunction reloadable
  builtin autoload +X -Uz reloadable || return
  reloadable
}
reload_later_from_captured() {
  builtin unfunction reloadable
  builtin autoload -Uz reloadable
  reloadable
}
function 'quoted name\with"quote' { print quoted-name; }
"#,
    )
    .unwrap();
    ok(&fixture.build());
    let result = fixture.shell(
        r#"
source "$1" || exit 1
[[ $fpath[1] == */functions && $#fpath == 1 ]] || exit 2
[[ $functions[reloadable] == *'builtin autoload -XU'* ]] || exit 3
[[ $(reloadable) == captured-provider ]] || exit 4
[[ $('quoted name\with"quote') == quoted-name ]] || exit 5
# Reload inside another digest-bound function must reach the original provider.
[[ $(reload_from_captured) == disk-provider ]] || exit 6
[[ $(reload_later_from_captured) == disk-provider ]] || exit 10
# Native +X resolves without executing; unfunction discards the remembered binding.
builtin unfunction reloadable
builtin autoload +X -Uz reloadable || exit 7
[[ $(reloadable) == disk-provider ]] || exit 8
[[ $#fpath == 1 && $fpath[1] == */functions ]] || exit 9
print success
"#,
    );
    ok(&result);
    assert_eq!(result.stdout, b"success\n");
}

#[test]
fn captured_path_function_names_fail_closed_instead_of_changing_basename() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("input.zsh"),
        "function 'folder/member' { print unsafe; }\n",
    )
    .unwrap();
    let result = fixture.build();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr)
        .contains("captured function name cannot identify a digest member"));
    assert!(!fixture.0.join("store/current").exists());
}

#[test]
fn restored_keymap_aliases_share_later_widget_mutations() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("input.zsh"),
        r#"
bindkey -v
bindkey -A viins 'insert alias'
bindkey -M viins '^X' forward-char
bindkey -M emacs '^X' backward-char
"#,
    )
    .unwrap();
    ok(&fixture.build());
    let output = fixture.shell(
        r#"
source "$1" || exit 1
[[ $(builtin bindkey -M main '^X') == *forward-char ]] || exit 2
[[ $(builtin bindkey -M emacs '^X') == *backward-char ]] || exit 3
builtin bindkey -M viins '^R' history-incremental-search-backward
[[ $(builtin bindkey -M main '^R') == *history-incremental-search-backward ]] || exit 4
[[ $(builtin bindkey -M 'insert alias' '^R') == *history-incremental-search-backward ]] || exit 5
builtin bindkey -M main '^T' forward-word
[[ $(builtin bindkey -M viins '^T') == *forward-word ]] || exit 6
builtin bindkey -M 'insert alias' '^F' backward-word
[[ $(builtin bindkey -M main '^F') == *backward-word ]] || exit 7
builtin bindkey -e
builtin bindkey -M emacs '^X' beginning-of-line
[[ $(builtin bindkey -M main '^X') == *beginning-of-line ]] || exit 8
[[ $(builtin bindkey -M viins '^X') == *forward-char ]] || exit 9
"#,
    );
    ok(&output);
}

fn promotion_fixture(fixture: &Fixture, sidecar: bool) {
    let functions = fixture.0.join("inputs/functions");
    fs::create_dir_all(&functions).unwrap();
    fs::write(functions.join("promo_one"), "print promoted-one\n").unwrap();
    fs::write(functions.join("promo_ksh"), "print ksh-flag-stays-lazy\n").unwrap();
    fs::write(
        fixture.0.join("input.zsh"),
        format!(
            "typeset -g FLAZSH_BUILD_PROMOTE_AUTOLOADS=1\nfpath=('{}')\nautoload -Uz promo_one promo_missing\nautoload -k promo_ksh\n",
            functions.display()
        ),
    )
    .unwrap();
    if sidecar {
        fs::write(
            fixture.0.join("input.zsh.dependencies"),
            format!("{}\n", fixture.0.join("inputs").display()),
        )
        .unwrap();
    }
}

#[test]
fn promoted_autoloads_are_frozen_in_the_generation_and_rebuild_on_change() {
    let fixture = Fixture::new();
    promotion_fixture(&fixture, true);
    ok(&fixture.build());
    let first = fs::read_link(fixture.0.join("store/current")).unwrap();
    let generation = fixture.0.join("store").join(&first);
    assert!(generation.join("promoted.zwc").is_file());
    assert!(
        !generation.join("promoted").exists(),
        "sources are not published"
    );
    let run = "source \"$1\" && promo_one && builtin functions promo_ksh | /usr/bin/grep -c 'autoload -Xk'";
    let frozen = fixture.shell(run);
    ok(&frozen);
    assert_eq!(frozen.stdout, b"promoted-one\n1\n");
    // Missing providers and non-zsh-style flags keep lazy disk lookup.
    let lazy = fixture.shell("source \"$1\" && [[ $functions[promo_missing] == *'autoload -X'* && ${functions_source[promo_one]-} == */promoted.zwc/promo_one ]]");
    ok(&lazy);
    // Disk edits cannot change the sealed image; verify reports the drift.
    fs::write(
        fixture.0.join("inputs/functions/promo_one"),
        "print edited\n",
    )
    .unwrap();
    ok(&fixture.shell("source \"$1\" && [[ $(promo_one) == promoted-one ]]"));
    assert!(!verify_dependencies(&fixture).status.success());
    ok(&fixture.build());
    let second = fs::read_link(fixture.0.join("store/current")).unwrap();
    assert_ne!(first, second, "new immutable generation");
    ok(&fixture.shell("source \"$1\" && [[ $(promo_one) == edited ]]"));
    // The previous generation still loads for live shells.
    let old = Command::new("/bin/zsh")
        .args([
            "-dfi",
            "-c",
            "source \"$1\" && [[ $(promo_one) == promoted-one ]]",
            "fixture",
        ])
        .arg(fixture.0.join("store").join(first).join("init.zsh"))
        .output()
        .unwrap();
    ok(&old);
}

#[test]
fn autoload_promotion_requires_a_dependency_contract_and_skips_adjacent_digests() {
    let fixture = Fixture::new();
    promotion_fixture(&fixture, false);
    let refused = fixture.build();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("dependency contract"));
    assert!(!fixture.0.join("store/current").exists());
    promotion_fixture(&fixture, true);
    fs::write(
        fixture.0.join("inputs/functions.zwc"),
        "adjacent digest candidate",
    )
    .unwrap();
    ok(&fixture.build());
    let generation = fixture
        .0
        .join("store")
        .join(fs::read_link(fixture.0.join("store/current")).unwrap());
    assert!(
        !generation.join("promoted.zwc").exists(),
        "ambiguous provider stays lazy"
    );
}

fn flazsh_build(fixture: &Fixture, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_flazsh-build"))
        .env_remove("CLAUDECODE")
        .env("TERM", "xterm-256color")
        .args(args)
        .arg(fixture.0.join("input.zsh"))
        .arg(fixture.0.join("store"))
        .output()
        .unwrap()
}

#[test]
fn refresh_rebuilds_only_after_a_dependency_change_and_switches_atomically() {
    let fixture = Fixture::new();
    dependency_fixture(&fixture);
    let first = flazsh_build(&fixture, &["refresh"]);
    ok(&first);
    assert!(String::from_utf8_lossy(&first.stdout).starts_with("promoted "));
    let before = fs::read_link(fixture.0.join("store/current")).unwrap();
    let again = flazsh_build(&fixture, &["refresh"]);
    ok(&again);
    assert!(String::from_utf8_lossy(&again.stdout).starts_with("unchanged "));
    assert_eq!(
        before,
        fs::read_link(fixture.0.join("store/current")).unwrap()
    );
    // The prior generation must stay on disk for shells already using it.
    fs::write(fixture.0.join("inputs/nested.zsh"), "# changed\n").unwrap();
    let changed = flazsh_build(&fixture, &["refresh"]);
    ok(&changed);
    assert!(String::from_utf8_lossy(&changed.stdout).starts_with("promoted "));
    let after = fs::read_link(fixture.0.join("store/current")).unwrap();
    assert_ne!(before, after);
    assert!(fixture
        .0
        .join("store")
        .join(&before)
        .join("init.zsh")
        .is_file());
    ok(&verify_dependencies(&fixture));
    ok(&fixture.shell("source \"$1\" && fixture_loaded"));
}

#[test]
fn refresh_requires_a_contract_and_yields_to_a_concurrent_refresh() {
    let fixture = Fixture::new();
    dependency_fixture(&fixture);
    fs::remove_file(fixture.0.join("input.zsh.dependencies")).unwrap();
    assert!(!flazsh_build(&fixture, &["refresh"]).status.success());
    dependency_fixture(&fixture);
    fs::create_dir_all(fixture.0.join("store")).unwrap();
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(fixture.0.join("store/.refresh.lock"))
        .unwrap();
    lock.lock().unwrap();
    let busy = flazsh_build(&fixture, &["refresh"]);
    assert_eq!(busy.status.code(), Some(75));
    assert!(
        !fixture.0.join("store/current").exists(),
        "loser builds nothing"
    );
    // Unlock rather than drop: a child another test is spawning can hold the open file until exec.
    lock.unlock().unwrap();
    ok(&flazsh_build(&fixture, &["refresh"]));
}

#[test]
fn agent_plist_lists_every_contract_root_and_installs_nothing() {
    let fixture = Fixture::new();
    dependency_fixture(&fixture);
    let plist = flazsh_build(&fixture, &["agent-plist"]);
    ok(&plist);
    let text = String::from_utf8(plist.stdout).unwrap();
    for needle in [
        "<string>refresh</string>",
        "<key>WatchPaths</key>",
        "<key>StartInterval</key>",
        "input.zsh.dependencies</string>",
        &format!("{}/inputs</string>", fixture.0.display()),
        // The wrapper's input and a log survive launchd's bare environment.
        "<key>TERM</key><string>xterm-256color</string>",
        "Library/Logs/flazsh-build.log</string>",
    ] {
        assert!(text.contains(needle), "missing {needle}");
    }
    assert!(!fixture.0.join("store/current").exists());
}

#[test]
fn history_and_other_special_config_round_trips_and_unknown_specials_fail() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("input.zsh"),
        "HISTFILE=/fixture/history HISTSIZE=50000 SAVEHIST=40000 KEYTIMEOUT=7 REPORTTIME=3 DIRSTACKSIZE=9\n",
    )
    .unwrap();
    ok(&fixture.build());
    let shell = fixture.shell(
        "source $1 || exit 1; print -r -- $HISTFILE $HISTSIZE $SAVEHIST $KEYTIMEOUT $REPORTTIME $DIRSTACKSIZE",
    );
    ok(&shell);
    assert_eq!(
        String::from_utf8_lossy(&shell.stdout).trim(),
        "/fixture/history 50000 40000 7 3 9"
    );
    // A changed special that is neither captured nor declared volatile never drops silently.
    fs::write(fixture.0.join("input.zsh"), "KEYBOARD_HACK=x\n").unwrap();
    let result = fixture.build();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr)
        .contains("uncaptured special parameter: KEYBOARD_HACK"));
}

#[test]
fn pinned_history_settings_survive_a_system_rc_that_resets_them() {
    let fixture = Fixture::new();
    // The build inherits the final values, so before == after; a changed-only
    // capture would skip them and /etc/zshrc would win at runtime.
    fs::write(
        fixture.0.join("input.zsh"),
        "typeset -ga FLAZSH_BUILD_GLOBALS=(HISTFILE)\nHISTFILE=/fixture/history HISTSIZE=50000 SAVEHIST=50000\n",
    )
    .unwrap();
    ok(&fixture.build_with(&[
        ("HISTFILE", "/fixture/history"),
        ("HISTSIZE", "50000"),
        ("SAVEHIST", "50000"),
    ]));
    let generation = fs::read_dir(fixture.0.join("store/generations"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let globals = fs::read_to_string(generation.join("globals.zsh")).unwrap();
    assert_eq!(globals.matches("HISTFILE=").count(), 1, "{globals}");
    let shell = fixture.shell(
        "HISTFILE=/apple/zsh_history HISTSIZE=2000 SAVEHIST=1000; source $1 || exit 1; print -r -- $HISTFILE $HISTSIZE $SAVEHIST",
    );
    ok(&shell);
    assert_eq!(
        String::from_utf8_lossy(&shell.stdout).trim(),
        "/fixture/history 50000 50000"
    );
}

fn stage_dir(store: &Path, name: &str, age: Duration) -> PathBuf {
    let dir = store.join(name);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("capture.zsh"), "partial").unwrap();
    fs::File::open(&dir)
        .unwrap()
        .set_modified(SystemTime::now() - age)
        .unwrap();
    dir
}

fn dead_pid() -> u32 {
    let mut child = Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

#[test]
fn stale_stage_of_a_dead_build_is_swept_and_nothing_else_in_the_store() {
    let fixture = Fixture::new();
    let store = fixture.0.join("store");
    fs::create_dir(&store).unwrap();
    let old = Duration::from_secs(3600);
    let dead = dead_pid();
    let killed = stage_dir(&store, &format!(".stage-{dead}-1"), old);
    let live = stage_dir(&store, &format!(".stage-{}-2", std::process::id()), old);
    let fresh = stage_dir(&store, &format!(".stage-{dead}-3"), Duration::ZERO);
    let notes = stage_dir(&store, ".stage-notes", old);
    let outside = fixture.0.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), "x").unwrap();
    let link = store.join(format!(".stage-{dead}-4"));
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    ok(&Command::new(env!("CARGO_BIN_EXE_flazsh-build"))
        .env_remove("CLAUDECODE")
        .arg("gc")
        .arg(&fixture.0)
        .output()
        .unwrap());

    assert!(!killed.exists(), "stale stage of a dead pid must be swept");
    assert!(live.exists(), "a live pid's stage must be kept");
    assert!(
        fresh.exists(),
        "a stage newer than ten minutes must be kept"
    );
    assert!(notes.exists(), "a non-matching name must be kept");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "a symlink named like a stage must be kept"
    );
    assert!(
        outside.join("keep").exists(),
        "symlink targets must not be followed"
    );
}

#[test]
fn help_exits_zero_and_bad_usage_is_plain_text() {
    let bin = env!("CARGO_BIN_EXE_flazsh-build");
    let help = std::process::Command::new(bin)
        .arg("--help")
        .output()
        .unwrap();
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).starts_with("usage: flazsh-build"));
    let bad = std::process::Command::new(bin).output().unwrap();
    assert_eq!(bad.status.code(), Some(2));
    let err = String::from_utf8_lossy(&bad.stderr);
    assert!(err.starts_with("usage: flazsh-build "), "{err}");
    assert!(!err.contains("Error: \""), "{err}");
    let version = std::process::Command::new(bin)
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(version.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("flazsh-build {}", env!("CARGO_PKG_VERSION"))
    );
    let missing = std::process::Command::new(bin)
        .args(["deps", "/nonexistent-flazsh-profile"])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    let err = String::from_utf8_lossy(&missing.stderr);
    assert!(err.contains("/nonexistent-flazsh-profile: "), "{err}");
}

#[test]
fn secrets_and_inherited_values_never_reach_the_store() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("input.zsh"),
        r#"
typeset -ga FLAZSH_BUILD_GLOBALS=(MY_CONFIG API_TOKEN db_password AWS_SECRET_ACCESS_KEY CACHE_URL SSH_KEY_PATH INHERITED)
typeset -g MY_CONFIG=kept
export API_TOKEN=fixture-from-rc
typeset -g db_password=fixture-unexported
export CACHE_URL=fixture-address
export SSH_KEY_PATH=/fixture/identity
"#,
    )
    .unwrap();
    let built = fixture.build_with(&[
        ("AWS_SECRET_ACCESS_KEY", "fixture-from-environment"),
        ("INHERITED", "fixture-inherited"),
    ]);
    ok(&built);
    let warning = String::from_utf8_lossy(&built.stderr);
    assert!(warning.contains("looks like a secret"), "{warning}");
    assert!(warning.contains("API_TOKEN"), "{warning}");

    let store = fixture.0.join("store");
    for dir in [store.clone(), store.join("generations")] {
        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
    }
    let mut written = Vec::new();
    for entry in fs::read_dir(store.join("current")).unwrap() {
        written.extend(fs::read(entry.unwrap().path()).unwrap());
    }
    let written = String::from_utf8_lossy(&written);
    for value in [
        "fixture-from-rc",
        "fixture-unexported",
        "fixture-address",
        "fixture-from-environment",
        "fixture-inherited",
    ] {
        assert!(!written.contains(value), "{value} reached the store");
    }

    // A newer value in the shell's environment is left alone.
    let shell = fixture.shell_with(
        r#"builtin source "$1"; print -r -- "$API_TOKEN $MY_CONFIG $SSH_KEY_PATH""#,
        &[("API_TOKEN", "newer")],
    );
    ok(&shell);
    assert_eq!(
        String::from_utf8_lossy(&shell.stdout),
        "newer kept /fixture/identity\n"
    );
}
