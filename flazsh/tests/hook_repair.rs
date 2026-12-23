//! A profile that loads fast-syntax-highlighting twice stacks two wrappers on zle-line-init above
//! add-zle-hook-widget's dispatcher. flazsh's own add-zle-hook-widget call then made the outer
//! wrapper a hook of that dispatcher, and every prompt recursed until FUNCNEST (seen on the
//! servers after the v0.2.0 rollout). hook-repair.zsh must unwrap the chain first.

use std::path::PathBuf;
use std::process::Command;

/// The servers' widget state, built the way the highlighter builds it, then flazsh's hook added.
const FIXTURE: &str = r#"
zmodload zsh/zle zsh/zleparameter || exit 2
autoload -Uz add-zle-hook-widget
vim-mode-line-init() { }
flazsh-line-init() { }
add-zle-hook-widget line-init vim-mode-line-init
# One highlighter bind pass: alias each plain user widget to orig-<pass>-<name> and wrap it.
highlight_bind() {
  local w
  for w in ${(k)widgets}; do
    [[ $widgets[$w] == user:* && $widgets[$w] != user:_zsh_highlight_widget_* ]] || continue
    zle -N orig-$1-$w ${widgets[$w]#user:}
    eval "_zsh_highlight_widget_orig-$1-$w() { zle orig-$1-$w -- \"\$@\" }"
    zle -N $w _zsh_highlight_widget_orig-$1-$w
  done
}
highlight_bind s000-r192
highlight_bind s000-r756
(( REPAIR )) && { source $HOOK_REPAIR || exit 3 }
add-zle-hook-widget line-init flazsh-line-init
zstyle -a zle-line-init widgets hooks
for w in ${hooks#*:}; do
  for (( i = 0; i < 16; i++ )); do
    [[ $widgets[$w] == user:azhw:zle-line-init ]] && { print -r -- "LOOP $w"; break }
    [[ $widgets[$w] == user:_zsh_highlight_widget_* ]] || break
    w=${widgets[$w]#user:_zsh_highlight_widget_}
  done
done
print -r -- "init=$widgets[zle-line-init] hooks=${(j:,:)${(@)hooks#*:}}"
"#;

fn run(repair: bool) -> String {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("flazsh-module/hook-repair.zsh");
    let out = Command::new("zsh")
        .args(["-f", "-c", FIXTURE])
        .env("HOOK_REPAIR", script)
        .env("REPAIR", if repair { "1" } else { "0" })
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn fixture_reproduces_the_dispatcher_recursion() {
    assert!(run(false).contains("LOOP "), "fixture no longer loops");
}

#[test]
fn stacked_highlight_wrappers_never_become_hooks_of_their_dispatcher() {
    let out = run(true);
    assert!(!out.contains("LOOP "), "{out}");
    assert!(
        out.contains("init=user:azhw:zle-line-init hooks=vim-mode-line-init,flazsh-line-init"),
        "{out}"
    );
}
