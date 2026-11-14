# Explicit opt-in only. Load the native module and a fixture RW daemon first.
[[ ${FLAZSH_HISTORY_ENABLED:-0} == 1 ]] || return 0
(( $+builtins[flazsh] )) || return 1
typeset -gi _FLAZSH_HISTORY_ACTIVE=1
# Preserve the existing writer's filtering contract and user overrides.
if (( ! ${+parameters[_HISTDB_RS_BORING]} )); then
  typeset -ga _HISTDB_RS_BORING=('^ls$' '^cd$' '^ ' '^histdb' '^top$' '^htop$')
fi
_flazsh_history_notice() {
  if (( ${_FLAZSH_HISTORY_GAP_START:-0} && ! ${_FLAZSH_HISTORY_GAP_WARNED:-0} )); then
    print -u2 -- 'flazsh: history recording gap; retained capacity exhausted, events are not acknowledged'
    typeset -gi _FLAZSH_HISTORY_GAP_WARNED=1
  fi
}
_flazsh_history_addhistory() {
  local command=${1%$'\n'}
  if [[ -z $command || ( -o histignorespace && $command == ' '* ) ]]; then
    flazsh history-skip
    return 0
  fi
  local pattern
  for pattern in "${_HISTDB_RS_BORING[@]}"; do
    if [[ $command =~ $pattern ]]; then
      flazsh history-skip
      return 0
    fi
  done
  flazsh history-begin "$command"
  _flazsh_history_notice
  return 0
}
_flazsh_history_preexec() { flazsh history-exec }
_flazsh_history_zshexit() {
  local exit_status=$?
  # `(exit N)` / `$(exit N)` run zshexit hooks in a forked subshell. Only the
  # interactive shell owns the history session: $$ stays the parent's pid.
  [[ ${sysparams[pid]:-$$} == $$ ]] || return 0
  flazsh history-end "$exit_status"
  if ! flazsh history-flush exit; then
    print -ru2 -- "flazsh: exit flush incomplete; retained history=${_FLAZSH_HISTORY_PENDING:-0}, unresolved gap=${_FLAZSH_HISTORY_GAP_START:-0}, retained utility=${_FLAZSH_UTILITY_PENDING:-0}, dropped utility=${_FLAZSH_UTILITY_DROPPED:-0}; unacknowledged events may be lost"
  fi
  return 0
}
_flazsh_history_precmd() {
  local previous=$?
  flazsh history-end "$previous"
  _flazsh_history_notice
  return 0
}
autoload -Uz add-zsh-hook
add-zsh-hook zshaddhistory _flazsh_history_addhistory
add-zsh-hook preexec _flazsh_history_preexec
add-zsh-hook precmd _flazsh_history_precmd
add-zsh-hook zshexit _flazsh_history_zshexit
# Outcome must be sampled before prompt/other hooks overwrite the status.
precmd_functions=(_flazsh_history_precmd ${precmd_functions:#_flazsh_history_precmd})

# Capture the actual shell outcome before other exit hooks overwrite `$?`.
zshexit_functions=(_flazsh_history_zshexit ${zshexit_functions:#_flazsh_history_zshexit})
