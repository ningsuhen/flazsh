# Runtime half of a compiled profile. Source AFTER generated init, before first
# precmd/ZLE. No captured descriptors, sessions, clocks or prompt text are reused.
# ENV mode FLAZSH_ENV_ENABLED: unset/auto uses native ENV when the legacy direnv
# hook exists as chpwd backstop and degrades to it if the daemon cannot serve ENV;
# 1 is strict native (fails closed); 0 keeps only the legacy provider.
[[ -o interactive ]] || return 0
builtin export VIRTUAL_ENV_DISABLE_PROMPT=1
builtin typeset -g _FLAZSH_INIT_ALIASES=$options[aliases]
builtin unsetopt aliases
() {
  emulate -L zsh
  setopt no_aliases
  zmodload zsh/system || return 1
  zmodload zsh/datetime || return 1
  zmodload zsh/parameter || return 1
  zmodload zsh/zle || return 1
  local runtime_pid=${sysparams[pid]}
  [[ ${_FLAZSH_RUNTIME_PID:-0} == $runtime_pid && $+builtins[flazsh] == 1 ]] && return 0
  local adapter_dir=${${(%):-%x}:A:h}
  # ${(%):-%x} is empty (or names a dir without the module) when this file runs
  # from an anonymous/eval context. Fall back to the canonical install dir so the
  # module and every sibling adapter below always resolve, not just when sourced
  # by name.
  [[ -r $adapter_dir/flazsh.so ]] || adapter_dir=${XDG_DATA_HOME:-$HOME/.local/share}/flazsh/runtime

  # A captured number is never evidence that a descriptor/session still exists.
  # Unset names only: never close an arbitrary descriptor from a saved value.
  unset HISTDB_FD HISTDB_INODE HISTDB_SESSION _HISTDB_RS_PENDING _HISTDB_RS_START_TIME
  unset ZSH_AUTOSUGGEST_COMPLETIONS_PTY_NAME _ZSH_PROMPT_CMD_START _ZSH_PROMPT_RS
  [[ ${HISTDB_RS_CLIENT:-} == /usr/bin/true ]] && unset HISTDB_RS_CLIENT
  export GPG_TTY=$TTY
  typeset -g _ZSH_HIGHLIGHT_PRIOR_BUFFER=''
  typeset -gi _ZSH_HIGHLIGHT_PRIOR_CURSOR=0
  # Autocomplete's log target is runtime state, resolved from this process's
  # current state directory/date rather than the compiler's capture environment.
  if (( $+parameters[_autocomplete__log] || $+functions[.autocomplete__main:precmd] )); then
    zmodload -F zsh/files b:mkdir || return 1
    local log_dir=${XDG_STATE_HOME:-$HOME/.local/state}/zsh-autocomplete/log
    builtin mkdir -p -- "$log_dir" || return 1
    typeset -g _autocomplete__log=$log_dir/${(%):-%D{%F}}.log
    hash -d autocomplete-log=$log_dir
  fi
  typeset -gF _FLAZSH_COMMAND_STARTED=0
  typeset -gi _FLAZSH_DURATION_MS=0 _FLAZSH_JOBS=0 _FLAZSH_EXIT_STATUS=0
  typeset -g _FLAZSH_PROMPT='' _FLAZSH_RPROMPT=''
  typeset -gi _FLAZSH_PROMPT_ACTIVE=1
  typeset -g _FLAZSH_RUNTIME_ENV_PROVIDER=unavailable

  if ! zmodload -e flazsh; then
    unset _FLAZSH_SESSION _FLAZSH_CONNECTED _FLAZSH_HISTORY_SEQUENCE _FLAZSH_HISTORY_DURABLE
    unset _FLAZSH_HISTORY_PENDING _FLAZSH_HISTORY_BYTES _FLAZSH_HISTORY_GAP_START _FLAZSH_HISTORY_GAP_END
    (( ${module_path[(Ie)$adapter_dir]} )) || module_path=("$adapter_dir" "${module_path[@]}")
    zmodload flazsh || return 1
  fi
  [[ -n ${FLAZSH_CTL:-} ]] || typeset -g FLAZSH_CTL=${commands[flazsh-ctl]:-}

  _flazsh_runtime_preexec() {
    emulate -L zsh
    flazsh prompt-cancel
    typeset -gF _FLAZSH_COMMAND_STARTED=$EPOCHREALTIME
    return 0
  }
  _flazsh_runtime_precmd() {
    local previous_status=$?
    emulate -L zsh
    typeset -gi _FLAZSH_EXIT_STATUS=$previous_status
    flazsh prompt-cancel
    if (( ${_FLAZSH_HISTORY_ACTIVE:-0} )); then
      flazsh history-end "$previous_status"
      (( $+functions[_flazsh_history_notice] )) && _flazsh_history_notice
    fi
    if (( _FLAZSH_COMMAND_STARTED > 0 )); then
      (( _FLAZSH_DURATION_MS = (EPOCHREALTIME - _FLAZSH_COMMAND_STARTED) * 1000 ))
      (( _FLAZSH_DURATION_MS >= 0 )) || _FLAZSH_DURATION_MS=0
    else
      _FLAZSH_DURATION_MS=0
    fi
    _FLAZSH_COMMAND_STARTED=0
    _FLAZSH_JOBS=${#jobstates}
    # The retained provider must update VIRTUAL_ENV/context before prompt input.
    if [[ $_FLAZSH_RUNTIME_ENV_PROVIDER == legacy-direnv ]]; then
      _direnv_hook
    fi
    flazsh prompt "$previous_status"
    # prompt advances the C generation; snapshotting before it is immediately stale.
    if [[ $_FLAZSH_RUNTIME_ENV_PROVIDER == native-opt-in ]]; then
      _flazsh_env_unserved || _flazsh_env_precmd
    fi
    return 0
  }
  _flazsh_runtime_chpwd() {
    emulate -L zsh
    (( ${_FLAZSH_DIRECTORIES_ACTIVE:-0} )) && flazsh visit
    # Directory widgets run inside ZLE without another precmd. Advance native
    # identity now so replies for the previous directory cannot paint here.
    flazsh prompt "${_FLAZSH_EXIT_STATUS:-0}"
    # A directory widget renders once, synchronously, before it resumes editing.
    [[ -z ${WIDGET:-} ]] || zle reset-prompt
    if [[ $_FLAZSH_RUNTIME_ENV_PROVIDER == native-opt-in ]]; then
      _flazsh_env_chpwd
    fi
    return 0
  }

  autoload -Uz add-zsh-hook
  # Before the adapters add their zle hooks: unwrap highlighter-wrapped hook dispatchers.
  source "$adapter_dir/hook-repair.zsh" || return 1
  source "$adapter_dir/suggestions.zsh" || return 1
  source "$adapter_dir/resume.zsh" || return 1
  source "$adapter_dir/history.zsh" || return 1
  source "$adapter_dir/directories.zsh" || return 1
  source "$adapter_dir/completion.zsh" || return 1
  [[ ! -r $adapter_dir/updown.zsh ]] || source "$adapter_dir/updown.zsh" || return 1
  typeset -gi _FLAZSH_HISTORY_ACTIVE=0
  # Validate the complete writer/ledger pair before enabling either provider.
  [[ -r $adapter_dir/history-events.zsh && -r $adapter_dir/utility.zsh ]] || return 1
  source "$adapter_dir/history-events.zsh" || return 1
  source "$adapter_dir/utility.zsh" || return 1

  if (( $+functions[_direnv_hook] )); then
    # Keep the proven synchronous chpwd backstop even with native ENV opt-in:
    # an accept-line barrier cannot suspend `cd; command` inside one shell list.
    typeset -g _FLAZSH_RUNTIME_ENV_PROVIDER=legacy-direnv
    add-zsh-hook precmd _direnv_hook
    add-zsh-hook chpwd _direnv_hook
  fi
  if [[ ${FLAZSH_ENV_ENABLED:-auto} == 1 ]]; then
    # Strict opt-in fails closed if this deployment has no native ENV helper.
    # The legacy hooks above remain usable if installation returns an error.
    [[ -r $adapter_dir/environment.zsh ]] || return 1
    source "$adapter_dir/environment.zsh" || return 1
    (( $+functions[_flazsh_env_precmd] )) || return 1
    typeset -g _FLAZSH_RUNTIME_ENV_PROVIDER=native-opt-in
  elif [[ ${FLAZSH_ENV_ENABLED:-auto} == auto ]] && (( $+functions[_direnv_hook] )); then
    # Auto never removes the legacy hook, so any helper problem keeps legacy ENV.
    if [[ -r $adapter_dir/environment.zsh ]] && source "$adapter_dir/environment.zsh" \
      && (( $+functions[_flazsh_env_precmd] )); then
      typeset -g _FLAZSH_RUNTIME_ENV_PROVIDER=native-opt-in
    fi
  fi
  # The direnv backstop forks `direnv export` (~15 ms) on every cd. With nothing
  # loaded and no .envrc from here up to /, it has nothing to do; a stat walk
  # costs microseconds. A loaded env (DIRENV_DIR) always runs, so leaving unloads.
  _flazsh_direnv_chpwd() {
    emulate -L zsh
    if [[ -z ${DIRENV_DIR-} ]]; then
      local dir=$PWD
      until [[ -e $dir/.envrc ]]; do
        [[ $dir == / ]] && return 0
        dir=${dir:h}
      done
    fi
    _direnv_hook
  }
  _flazsh_runtime_prompt_cancel() { flazsh prompt-cancel; return 0 }
  # End the request before another blank Enter or command can pump old work.
  # Register after the utility ledger has captured its final editor state.
  add-zle-hook-widget line-finish _flazsh_runtime_prompt_cancel

  # Only duplicate owned/provider precmd entries are replaced. Unknown callbacks
  # keep their relative order; preexec/completion/highlighting/other maps survive.
  precmd_functions=( _flazsh_runtime_precmd ${precmd_functions:#(_flazsh_runtime_precmd|_flazsh_history_precmd|_flazsh_env_precmd|_direnv_hook)} )
  preexec_functions=( _flazsh_runtime_preexec ${preexec_functions:#_flazsh_runtime_preexec} )
  # Retained providers and unknown hooks keep their order before native context.
  # Fold only our ENV directory helper in after prompt advances its generation.
  chpwd_functions=( ${${chpwd_functions:#_flazsh_runtime_chpwd}:/_direnv_hook/_flazsh_direnv_chpwd} )
  if [[ $_FLAZSH_RUNTIME_ENV_PROVIDER == native-opt-in ]]; then
    chpwd_functions=( ${chpwd_functions:#_flazsh_env_chpwd} )
  fi
  chpwd_functions+=( _flazsh_runtime_chpwd )
  typeset -g PROMPT='${_FLAZSH_PROMPT:-%~ %# }'
  typeset -g RPROMPT='${_FLAZSH_RPROMPT-}'
  typeset -gi _FLAZSH_RUNTIME_PID=$runtime_pid
  return 0
}
builtin typeset -gi _FLAZSH_INIT_RESULT=$?
[[ $_FLAZSH_INIT_ALIASES != on ]] || builtin setopt aliases
builtin unset _FLAZSH_INIT_ALIASES
# The compiled init turned these off; restore on EVERY path so a failed step cannot leave
# '$(fn)' prompt text unexpanded.
builtin setopt promptsubst promptpercent
if (( _FLAZSH_INIT_RESULT )); then
  builtin unset _FLAZSH_INIT_RESULT
  return 1
fi
builtin unset _FLAZSH_INIT_RESULT
builtin setopt promptsubst promptpercent
