# History completion from the daemon is explicit opt-in (FLAZSH_COMPLETION_ENABLED=1, default
# off). It runs on a key press, never on the prompt or keystroke path, so the hot path forks nothing.
emulate -L zsh
setopt no_aliases
[[ ${FLAZSH_COMPLETION_ENABLED:-0} == 1 && -x ${FLAZSH_CTL:-} ]] || return 0
# Ctrl-X h: replace the line with the best history command that extends it; press again for the
# next candidate. The first press fixes the prefix, so cycling never restarts from a longer line.
typeset -ga _flazsh_completions=()
typeset -g _flazsh_completion_prefix='' _flazsh_completion_line=''
typeset -gi _flazsh_completion_index=0
flazsh-history-complete() {
  emulate -L zsh
  setopt no_aliases
  if [[ -z $_flazsh_completion_prefix || $BUFFER != $_flazsh_completion_line ]]; then
    _flazsh_completion_prefix=$BUFFER
    _flazsh_completion_index=0
    _flazsh_completions=()
    [[ -n $BUFFER ]] || return 0
    local response=$("$FLAZSH_CTL" complete "$BUFFER" 2>/dev/null; print -rn -- "$?")
    [[ ${response[-1]} == 0 ]] || { _flazsh_completion_prefix=''; zle -M 'no history completion'; return 0; }
    _flazsh_completions=("${(@0)${response[1,-2]}}")
    # The trailing NUL leaves one empty element.
    _flazsh_completions=("${(@)_flazsh_completions:#}")
  fi
  (( $#_flazsh_completions )) || return 0
  _flazsh_completion_index=$(( _flazsh_completion_index % $#_flazsh_completions + 1 ))
  BUFFER=${_flazsh_completions[_flazsh_completion_index]}
  CURSOR=$#BUFFER
  _flazsh_completion_line=$BUFFER
}
zle -N flazsh-history-complete
_flazsh_bind '' '^Xh' flazsh-history-complete
return 0
