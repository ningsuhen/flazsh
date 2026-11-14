# Trusted owner profile; caller supplies a read-only-home sandbox, cwd=$HOME,
# scratch caches/ZDOTDIR.
[[ -z $CLAUDECODE ]] || return 1
(( ${+parameters[__flazsh_before]} )) || builtin typeset -gA __flazsh_before
builtin source "${FLAZSH_PROFILE_RC:-$HOME/.zshrc}" || return 1
__flazsh_profile_aliases=$options[aliases]
builtin unsetopt aliases
function __flazsh_profile_inventory {
  emulate -L zsh
  setopt noaliases extendedglob
  typeset -ga FLAZSH_BUILD_GLOBALS=() FLAZSH_BUILD_RUNTIME_GLOBALS=(_ZSH_HIGHLIGHT_PRIOR_BUFFER _ZSH_HIGHLIGHT_PRIOR_CURSOR _autocomplete__log HISTDB_RS_CLIENT REPLY reply)
  local __flazsh_name __flazsh_hook __flazsh_fn
  local -a __flazsh_retained
  for __flazsh_hook in precmd_functions preexec_functions chpwd_functions zshaddhistory_functions zshexit_functions periodic_functions; do
    __flazsh_retained=()
    for __flazsh_fn in ${(P)__flazsh_hook}; do
      case $__flazsh_fn in
        *histdb*|_zsh_prompt_rs_*|_zsh_autosuggest_*|_zshz*|_zsh_z*|_z|_direnv_hook) ;;
        *) __flazsh_retained+=( "$__flazsh_fn" ) ;;
      esac
    done
    builtin set -A "$__flazsh_hook" "${__flazsh_retained[@]}"
  done
  for __flazsh_name in ${(ok)parameters}; do
    [[ $__flazsh_name == __flazsh_* || $__flazsh_name == FLAZSH_BUILD_* ]] && continue
    [[ $parameters[$__flazsh_name] == *special* || $parameters[$__flazsh_name] == *local* ]] && continue
    (( ${FLAZSH_BUILD_RUNTIME_GLOBALS[(Ie)$__flazsh_name]} )) && continue
    [[ -n $__flazsh_before[$__flazsh_name] && $__flazsh_before[$__flazsh_name] == "$(builtin typeset -p "$__flazsh_name")" ]] && continue
    case $__flazsh_name in
      (#i)(*_|)(session|pid|fd)(_*|)|SECURITYSESSIONID|(#i)*socket*|(#i)*tty*|(#i)*epoch*|(#i)*start*time*|(#i)*pending*|HISTDB_RS_CLIENT|HISTDB_INODE|_ZSH_PROMPT_*|SSH_*|GPG_TTY|ZSH_AUTOSUGGEST_COMPLETIONS_PTY_NAME)
        FLAZSH_BUILD_RUNTIME_GLOBALS+=( "$__flazsh_name" ); continue ;;
    esac
    if [[ $parameters[$__flazsh_name] == *readonly* && $__flazsh_name == sysexits ]]; then
      FLAZSH_BUILD_RUNTIME_GLOBALS+=( "$__flazsh_name" )
    elif [[ -z $__flazsh_before[$__flazsh_name] || $__flazsh_before[$__flazsh_name] != "$(builtin typeset -p "$__flazsh_name")" ]]; then
      FLAZSH_BUILD_GLOBALS+=( "$__flazsh_name" )
    fi
  done
}
__flazsh_profile_inventory || return 1
unfunction __flazsh_profile_inventory
[[ $__flazsh_profile_aliases == on ]] && builtin setopt aliases
return 0
