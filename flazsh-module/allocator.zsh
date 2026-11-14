# Re-execute this interactive shell once with MallocSpaceEfficient=1: about 1.4 MB less
# physical memory per shell on the full profile, about 0.5 MB on a minimal one, with the
# same functions, aliases and widgets. macOS reads the variable once, when the allocator
# starts, so the only way to apply it to a shell some launcher already started is `exec`
# with it set. Source this FIRST in ~/.zshenv, so little work runs twice:
#   [[ -o interactive && -r $HOME/.local/share/flazsh/runtime/allocator.zsh ]] && builtin source $HOME/.local/share/flazsh/runtime/allocator.zsh
#
# Exactness over coverage: re-exec only when the original invocation is reproduced exactly
# (same pid, argv0, login status, option state, interpreter). Any doubt skips; a skipped
# shell only misses the saving. The variable is the loop guard, and it is removed from the
# shell's own environment at once, so children never inherit a slower allocator.
# FLAZSH_LEAN_TRIED is a second, independent loop guard: if anything strips the allocator
# variable between the exec and the next startup, shells must not exec forever.
if [[ -n $FLAZSH_LEAN_TRIED ]]; then
  builtin unset FLAZSH_LEAN_TRIED MallocSpaceEfficient
elif [[ -n $MallocSpaceEfficient ]]; then
  # Already lean (a launcher set it): keep it out of children.
  builtin unset MallocSpaceEfficient
elif [[ $OSTYPE == darwin* && -o interactive && -t 0 && -t 1 && -z $ZSH_EXECUTION_STRING && $# -eq 0 ]]; then
  () {
    # Options as invoked. Setting these three first lets one string compare cover every
    # option: `emulate -LR` turns them on itself.
    builtin setopt localoptions localtraps localpatterns
    local invoked=${(@kv)options}
    # The interpreter must be /bin/zsh, the one the runtime assets are built for (see
    # install-assets.sh): a Homebrew zsh has another module_path. ZSH_ARGZERO must also
    # BE the invocation name: it holds a script's name for `zsh script`, which replaying
    # as argv0 would lose.
    local name=${ZSH_ARGZERO#-}
    [[ $module_path[1] == /usr/lib/zsh/$ZSH_VERSION ]] || return 0
    if [[ $name == */* ]]; then [[ $name -ef /bin/zsh ]] || return 0
    else [[ $commands[zsh] -ef /bin/zsh ]] || return 0; fi
    # Default options, keeping what the invocation decides (interactive, login, monitor…).
    # Any -o/+o, -f, -d, -r or sh/ksh emulation shows up as a difference.
    builtin emulate -LR zsh
    [[ $invoked == ${(@kv)options} ]] || return 0
    local -a login
    # Login by argv0 (leading "-") is replayed by argv0 itself; login by -l needs the flag.
    [[ -o login && $ZSH_ARGZERO != -* ]] && login=(-l)
    # zsh exits when exec fails, so the target is the verified running interpreter and
    # nothing else.
    # Prefix assignments are temporary: they reach only the new image.
    MallocSpaceEfficient=1 FLAZSH_LEAN_TRIED=1 builtin exec -a $ZSH_ARGZERO /bin/zsh $login
  }
fi
