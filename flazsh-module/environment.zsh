# Mode FLAZSH_ENV_ENABLED: unset/auto (native, degrades to the legacy provider
# when the daemon cannot serve ENV), 1 (strict native, fails closed: only a
# plain cd, direnv or exit runs while the environment is unavailable), 0 (legacy).
# No provider text is evaluated and no typing hook does I/O.
# Runtime adapters must call _flazsh_env_precmd AFTER `flazsh prompt`.
# Existing chpwd providers remain installed: asynchronous Enter protection does
# not suspend an already-running `cd; command` compound list or shell function.
[[ ${FLAZSH_ENV_ENABLED:-auto} == (1|auto) ]] || return 0
(( ${_FLAZSH_ENV_ACTIVE:-0} )) && return 0
typeset -gi _FLAZSH_ENV_ACTIVE=1 _FLAZSH_ENV_EPOCH=0 _FLAZSH_ENV_HELD=0
typeset -g _FLAZSH_ENV_STATUS=stale _FLAZSH_ENV_ERROR=

_flazsh_env_precmd() { flazsh env-prepare; return 0 }
_flazsh_env_chpwd() { (( ++_FLAZSH_ENV_EPOCH )); flazsh env-cancel; flazsh env-prepare; return 0 }
_flazsh_env_message() {
  local text=$_FLAZSH_ENV_ERROR
  (( ${_FLAZSH_CONNECTED:-0} )) || text='daemon not running; commands are held until it is back (cd, direnv, exit still run)'
  zle -M "flazsh environment: ${text:-waiting; Enter is held, Ctrl-C cancels}"
}
# Strict mode's way out of a directory whose environment cannot be built: one
# plain cd, direnv or exit command. Nothing compound and no expansion, so no
# other command can ride along without the environment it was held for.
_flazsh_env_escape() {
  local unsafe=$'\n;&|`$()<>{}=!'
  [[ $BUFFER != *[$unsafe]* ]] || return 1
  local -a words=( ${(z)BUFFER} )
  [[ $words[1] == (cd|pushd|popd|direnv|exit) ]]
}
# Auto mode only. The legacy provider was never removed from chpwd; restoring it
# here returns precmd and Enter handling to the proven synchronous behaviour.
_flazsh_env_degrade() {
  [[ ${FLAZSH_ENV_ENABLED:-auto} == auto ]] || return 1
  (( _FLAZSH_ENV_ACTIVE )) || return 1
  flazsh env-cancel
  _FLAZSH_ENV_ACTIVE=0 _FLAZSH_ENV_HELD=0
  typeset -g _FLAZSH_ENV_DEGRADED=${1:-unavailable}
  zle -A _flazsh_env_original_accept accept-line
  zle -A _flazsh_env_original_break send-break
  add-zsh-hook -d chpwd _flazsh_env_chpwd
  add-zsh-hook -d precmd _flazsh_env_precmd
  if [[ ${_FLAZSH_RUNTIME_ENV_PROVIDER:-} == native-opt-in ]]; then
    typeset -g _FLAZSH_RUNTIME_ENV_PROVIDER=legacy-direnv
  fi
  (( $+functions[_direnv_hook] )) && _direnv_hook
  return 0
}
# Cheap in-memory check; true (after degrading) when auto mode must not rely on
# the daemon. "accept" also treats a not-yet-connected daemon as unserved.
_flazsh_env_unserved() {
  [[ ${FLAZSH_ENV_ENABLED:-auto} == auto ]] || return 1
  if [[ $1 == accept ]] && (( ! ${_FLAZSH_CONNECTED:-0} )); then
    _flazsh_env_degrade disconnected; return 0
  fi
  [[ -z ${_FLAZSH_CAPS-} || ,${_FLAZSH_CAPS}, == *,env,* ]] || { _flazsh_env_degrade no-capability; return 0 }
  return 1
}
_flazsh_env_accept() {
  if _flazsh_env_unserved accept; then zle accept-line; return; fi
  if [[ $_FLAZSH_ENV_STATUS != applied ]]; then
    zle -M 'flazsh environment: waiting before execution; any input cancels'
    zle -R
  fi
  if flazsh env-accept; then
    zle _flazsh_env_original_accept
  elif [[ $_FLAZSH_ENV_STATUS == failed ]] && _flazsh_env_degrade failed; then
    zle accept-line
  elif { [[ $_FLAZSH_ENV_STATUS == failed ]] || (( ! ${_FLAZSH_CONNECTED:-0} )) } && _flazsh_env_escape; then
    flazsh env-cancel
    zle _flazsh_env_original_accept
  else
    _flazsh_env_message
  fi
}
_flazsh_env_ready() {
  # An FD event is not permission to execute a subsequently edited command.
  if (( _FLAZSH_ENV_HELD )); then
    # Never inject Enter from an FD callback. Physical Enter waits at its own
    # execution barrier if needed, cancelling on any new terminal input.
    if flazsh env-apply; then zle -M 'flazsh environment ready; press Enter again to execute'
    elif [[ $_FLAZSH_ENV_STATUS == (failed|stale) ]]; then _flazsh_env_message
    fi
  elif [[ $_FLAZSH_ENV_STATUS == ready ]]; then
    flazsh env-apply || _flazsh_env_message
  fi
}
_flazsh_env_cancel() { flazsh env-cancel; zle _flazsh_env_original_break }
_flazsh_env_line_finish() { flazsh env-cancel }
# Any user edit/cursor movement cancels held intent; this hook only compares
# bytes in memory. flazsh env-resume also checks queued terminal input.
_flazsh_env_redraw() { flazsh env-intent-check }
autoload -Uz add-zsh-hook add-zle-hook-widget
add-zsh-hook precmd _flazsh_env_precmd
add-zsh-hook chpwd _flazsh_env_chpwd
zle -A accept-line _flazsh_env_original_accept
zle -A send-break _flazsh_env_original_break
zle -N accept-line _flazsh_env_accept
zle -N send-break _flazsh_env_cancel
add-zle-hook-widget line-pre-redraw _flazsh_env_redraw
add-zle-hook-widget line-finish _flazsh_env_line_finish
