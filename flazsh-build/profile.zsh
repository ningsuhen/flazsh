# Trusted owner profile; caller supplies a read-only-home sandbox, cwd=$HOME,
# scratch caches/ZDOTDIR.
[[ -z $CLAUDECODE ]] || return 1
(( ${+parameters[__flazsh_before]} )) || builtin typeset -gA __flazsh_before
builtin source "${FLAZSH_PROFILE_RC:-$HOME/.zshrc}" || return 1
# powerlevel10k is a prompt provider flazsh replaces: the daemon renders the prompt and the
# adapter owns PROMPT. Run its own teardown, then drop everything it defined so none of it is
# captured or validated. Readonly parameters cannot be unset; they are listed in
# __flazsh_excluded_params (and math functions in __flazsh_excluded_mathfuncs), which both this inventory and capture.zsh skip.
typeset -ga __flazsh_excluded_params=() __flazsh_excluded_mathfuncs=()
function __flazsh_profile_drop_p10k {
  emulate -L zsh
  setopt noaliases extendedglob
  (( $+functions[prompt_powerlevel9k_teardown] || $+functions[_p9k_setup] || $+functions[p10k] )) || return 0
  local __flazsh_name __flazsh_src __flazsh_root __flazsh_dir __flazsh_hook __flazsh_line __flazsh_widget __flazsh_map
  local -a __flazsh_words __flazsh_dropped __flazsh_keep
  local -A __flazsh_gone
  (( $+functions[prompt_powerlevel9k_teardown] )) && __flazsh_src=$functions_source[prompt_powerlevel9k_teardown]
  [[ -n $__flazsh_src ]] && __flazsh_root=${${__flazsh_src:A}:h:h}
  { (( $+functions[prompt_powerlevel9k_teardown] )) && prompt_powerlevel9k_teardown } >/dev/null 2>&1 </dev/null
  { (( $+functions[powerlevel10k_plugin_unload] )) && powerlevel10k_plugin_unload } >/dev/null 2>&1 </dev/null
  # Functions: by name, or defined by a file under the p10k install (gitstatus lives there too).
  for __flazsh_name in ${(k)functions}; do
    __flazsh_src=$functions_source[$__flazsh_name]
    if [[ $__flazsh_name == (p10k|_p9k_*|prompt_powerlevel*|powerlevel*) ||
          $__flazsh_src == (*/|)p10k.zsh || $__flazsh_src == (*/|).p10k.zsh ||
          ( -n $__flazsh_root && $__flazsh_src == $__flazsh_root/* ) ]]; then
      __flazsh_dropped+=( $__flazsh_name )
    fi
  done
  (( $#__flazsh_dropped )) && builtin unfunction -- $__flazsh_dropped 2>/dev/null
  for __flazsh_name in $__flazsh_dropped; do __flazsh_gone[$__flazsh_name]=1; done
  for __flazsh_name in ${(f)"$(builtin functions -M)"}; do
    __flazsh_words=( ${(z)__flazsh_name} )
    # Math functions cannot be removed in zsh 5.9; capture.zsh skips the recorded names.
    [[ ${(Q)__flazsh_words[3]} == _p9k_* ]] && __flazsh_excluded_mathfuncs+=( "${(Q)__flazsh_words[3]}" )
  done
  # Hooks.
  for __flazsh_hook in precmd_functions preexec_functions chpwd_functions zshaddhistory_functions zshexit_functions periodic_functions; do
    __flazsh_keep=( ${(P)__flazsh_hook:#(_p9k_*|powerlevel9k_*|prompt_powerlevel*)} )
    __flazsh_keep=( ${__flazsh_keep:|__flazsh_dropped} )
    builtin set -A "$__flazsh_hook" "${__flazsh_keep[@]}"
  done
  # Widgets bound to a dropped function: restore the builtin of the same name, else delete,
  # and unbind keys that pointed at a deleted widget.
  local -a __flazsh_deleted
  for __flazsh_name in ${(k)widgets}; do
    [[ $widgets[$__flazsh_name] == (user|completion:*):* ]] || continue
    __flazsh_widget=${widgets[$__flazsh_name]##*:}
    (( ${+__flazsh_gone[$__flazsh_widget]} )) || continue
    if (( ${+widgets[.$__flazsh_name]} )); then
      builtin zle -A ".$__flazsh_name" "$__flazsh_name" 2>/dev/null
    else
      __flazsh_deleted+=( $__flazsh_name )
    fi
  done
  if (( $#__flazsh_deleted )); then
    for __flazsh_map in ${(f)"$(builtin bindkey -l)"}; do
      for __flazsh_line in ${(f)"$(builtin bindkey -M "$__flazsh_map" -L 2>/dev/null)"}; do
        __flazsh_words=( ${(z)__flazsh_line} )
        (( ${__flazsh_deleted[(Ie)${(Q)__flazsh_words[-1]}]} )) &&
          builtin bindkey -M "$__flazsh_map" -r -- "${(Q)__flazsh_words[-2]}" 2>/dev/null
      done
    done
    builtin zle -D -- $__flazsh_deleted 2>/dev/null
  fi
  # Parameters: unset what can be; readonly ones are skipped by name.
  for __flazsh_name in ${(k)parameters}; do
    [[ $__flazsh_name == ((#i)(_#(p9k|powerlevel9k|gitstatus)_*|*_p9k_)) ]] || continue
    [[ $parameters[$__flazsh_name] == *special* ]] && continue
    __flazsh_excluded_params+=( $__flazsh_name )
    [[ $parameters[$__flazsh_name] == *readonly* ]] || builtin unset -- "$__flazsh_name" 2>/dev/null
  done
  # The install dir's autoload/completion entries leave fpath with it.
  [[ -n $__flazsh_root ]] && fpath=( ${fpath:#$__flazsh_root(|/*)} )
  return 0
}
__flazsh_profile_drop_p10k || return 1
unfunction __flazsh_profile_drop_p10k
# fast-syntax-highlighting's debug helper is named `/fshdbg`; a path-like function name cannot be
# a digest member (the build rejects those), and it is a developer aid with no runtime role.
(( $+functions[/fshdbg] )) && builtin unfunction -- /fshdbg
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
        *histdb*|_p9k_*|powerlevel9k_*|prompt_powerlevel*|_zsh_prompt_rs_*|_zsh_autosuggest_*|_zshz*|_zsh_z*|_z|_direnv_hook) ;;
        *) __flazsh_retained+=( "$__flazsh_fn" ) ;;
      esac
    done
    builtin set -A "$__flazsh_hook" "${__flazsh_retained[@]}"
  done
  for __flazsh_name in ${(ok)parameters}; do
    [[ $__flazsh_name == __flazsh_* || $__flazsh_name == FLAZSH_BUILD_* ]] && continue
    [[ $parameters[$__flazsh_name] == *special* || $parameters[$__flazsh_name] == *local* ]] && continue
    (( ${FLAZSH_BUILD_RUNTIME_GLOBALS[(Ie)$__flazsh_name]} || ${__flazsh_excluded_params[(Ie)$__flazsh_name]} )) && continue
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
