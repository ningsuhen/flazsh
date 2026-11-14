# Ephemeral character attribution. Only final counts cross the native transport.
# Source after history-events.zsh so its preexec BEGIN linkage is already set.
(( ${_FLAZSH_UL_INSTALLED:-0} )) && return 0
zmodload zsh/datetime || return 1
typeset -gi _FLAZSH_UL_INSTALLED=1 _FLAZSH_UL_COUNT=0 _FLAZSH_UL_CURRENT=0
typeset -gi _FLAZSH_UL_NEXT=0 _FLAZSH_UL_PENDING=0 _FLAZSH_UL_DROPPED=0
typeset -g _FLAZSH_UL_LAST=
typeset -ga _FLAZSH_UL_IDS _FLAZSH_UL_CANDIDATE _FLAZSH_UL_POLICY _FLAZSH_UL_CATALOG _FLAZSH_UL_CONTEXT
typeset -ga _FLAZSH_UL_PREFIX _FLAZSH_UL_SIZE _FLAZSH_UL_SHOWN _FLAZSH_UL_TARGET
typeset -ga _FLAZSH_UL_ACCEPTED _FLAZSH_UL_ACTIONS _FLAZSH_UL_CORRECTIONS _FLAZSH_UL_INVALID
typeset -ga _FLAZSH_UL_SPAN_EP _FLAZSH_UL_SPAN_START _FLAZSH_UL_SPAN_END

_flazsh_utility_enabled() {
  [[ ${FLAZSH_HISTORY_ENABLED:-0} == 1 && ${_FLAZSH_HISTORY_ACTIVE:-0} == 1 &&
     ${_FLAZSH_UTILITY_SUPPORTED:-0} == 1 && ,${_FLAZSH_CAPS-}, == *,hist,* ]]
}
_flazsh_utility_private() {
  local command=$1 pattern
  [[ -z $command || ( -o histignorespace && $command == ' '* ) ]] && return 0
  for pattern in "${_HISTDB_RS_BORING[@]}"; do [[ $command =~ $pattern ]] && return 0; done
  return 1
}
_flazsh_utility_reset() {
  _FLAZSH_UL_COUNT=0 _FLAZSH_UL_CURRENT=0 _FLAZSH_UL_PENDING=0 _FLAZSH_UL_LAST=
  _FLAZSH_UL_IDS=() _FLAZSH_UL_CANDIDATE=() _FLAZSH_UL_POLICY=() _FLAZSH_UL_CATALOG=() _FLAZSH_UL_CONTEXT=()
  _FLAZSH_UL_PREFIX=() _FLAZSH_UL_SIZE=() _FLAZSH_UL_SHOWN=() _FLAZSH_UL_TARGET=()
  _FLAZSH_UL_ACCEPTED=() _FLAZSH_UL_ACTIONS=() _FLAZSH_UL_CORRECTIONS=() _FLAZSH_UL_INVALID=()
  _FLAZSH_UL_SPAN_EP=() _FLAZSH_UL_SPAN_START=() _FLAZSH_UL_SPAN_END=()
}
_flazsh_utility_unknown() {
  local -i ep
  for (( ep=1; ep<=_FLAZSH_UL_COUNT; ep++ )); do _FLAZSH_UL_INVALID[ep]=1; done
  _FLAZSH_UL_SPAN_EP=() _FLAZSH_UL_SPAN_START=() _FLAZSH_UL_SPAN_END=()
  _FLAZSH_UL_CURRENT=0 _FLAZSH_UL_LAST=
  (( ++_FLAZSH_UL_DROPPED ))
  return 0
}
# Find one changed interval via common prefix/suffix only after accepted spans
# exist and BUFFER changed. Surviving pieces keep their character coordinates.
_flazsh_utility_edit() {
  _flazsh_utility_enabled || { (( _FLAZSH_UL_COUNT )) && _flazsh_utility_reset; return 0; }
  emulate -L zsh
  _flazsh_utility_diff
}
# Caller has verified _flazsh_utility_enabled and set `emulate -L zsh`.
_flazsh_utility_diff() {
  [[ $BUFFER == "$_FLAZSH_UL_LAST" ]] && return 0
  _FLAZSH_UL_CURRENT=0
  (( ${#BUFFER} <= 512 )) || { (( _FLAZSH_UL_COUNT )) && _flazsh_utility_unknown; return 0; }
  if (( ! ${#_FLAZSH_UL_SPAN_EP} )); then _FLAZSH_UL_LAST=$BUFFER; return 0; fi
  local old=$_FLAZSH_UL_LAST
  local -i p=0 suffix=0 oldlen=${#old} newlen=${#BUFFER} q r delta i ep start end left right
  while (( p<oldlen && p<newlen )) && [[ ${old[p+1]} == "${BUFFER[p+1]}" ]]; do (( p++ )); done
  while (( suffix<oldlen-p && suffix<newlen-p )) && [[ ${old[oldlen-suffix]} == "${BUFFER[newlen-suffix]}" ]]; do (( suffix++ )); done
  (( q=oldlen-suffix, r=newlen-suffix, delta=newlen-oldlen ))
  local -a eps starts ends touched
  for (( i=1; i<=${#_FLAZSH_UL_SPAN_EP}; i++ )); do
    (( ep=_FLAZSH_UL_SPAN_EP[i], start=_FLAZSH_UL_SPAN_START[i], end=_FLAZSH_UL_SPAN_END[i] ))
    if (( (q>p && start<q && end>p) || (q==p && start<p && end>p) )); then
      if (( ! ${touched[ep]:-0} )); then (( ++_FLAZSH_UL_CORRECTIONS[ep] )); touched[ep]=1; fi
    fi
    if (( end<=p )); then eps+=($ep);starts+=($start);ends+=($end)
    elif (( start>=q )); then eps+=($ep);starts+=($((start+delta)));ends+=($((end+delta)))
    else
      (( left=end<p ? end : p, right=start>q ? start : q ))
      if (( start<left )); then eps+=($ep);starts+=($start);ends+=($left); fi
      if (( right<end )); then eps+=($ep);starts+=($((right+delta)));ends+=($((end+delta))); fi
    fi
    if (( ${#eps}>128 )); then _flazsh_utility_unknown; return 0; fi
  done
  _FLAZSH_UL_SPAN_EP=("${eps[@]}") _FLAZSH_UL_SPAN_START=("${starts[@]}") _FLAZSH_UL_SPAN_END=("${ends[@]}")
  _FLAZSH_UL_LAST=$BUFFER
  return 0
}
_flazsh_utility_paint() {
  _flazsh_utility_enabled || { (( _FLAZSH_UL_COUNT )) && _flazsh_utility_reset; return 0; }
  emulate -L zsh
  _flazsh_utility_diff
  _FLAZSH_UL_CURRENT=0
  [[ -n $POSTDISPLAY && $POSTDISPLAY == "${_FLAZSH_SUGGESTION-}" &&
     ${KEYMAP:-main} == (main|emacs|viins) && $_FLAZSH_CANDIDATE_ID == <1-> ]] || return 0
  (( CURSOR == ${#BUFFER} && ${#BUFFER}+${#POSTDISPLAY} <= 512 )) || return 0
  local target=$BUFFER$POSTDISPLAY
  local -i ep
  # An existing episode was admitted when it was created; skip the privacy
  # regexes on every repeated repaint of the same suggestion.
  for (( ep=1; ep<=_FLAZSH_UL_COUNT; ep++ )); do
    if [[ $_FLAZSH_UL_CANDIDATE[ep] == "$_FLAZSH_CANDIDATE_ID" && $_FLAZSH_UL_TARGET[ep] == "$target" ]]; then
      (( _FLAZSH_UL_INVALID[ep] )) || _FLAZSH_UL_CURRENT=$ep
      return 0
    fi
  done
  _flazsh_utility_private "$target" && return 0
  if (( _FLAZSH_UL_COUNT==8 || _FLAZSH_UL_NEXT==9223372036854775807 )); then (( ++_FLAZSH_UL_DROPPED )); return 0; fi
  (( ep=++_FLAZSH_UL_COUNT, ++_FLAZSH_UL_NEXT ))
  _FLAZSH_UL_IDS[ep]=$_FLAZSH_UL_NEXT _FLAZSH_UL_CANDIDATE[ep]=$_FLAZSH_CANDIDATE_ID
  _FLAZSH_UL_POLICY[ep]=${_FLAZSH_POLICY_VERSION:-0} _FLAZSH_UL_CATALOG[ep]=${_FLAZSH_CATALOG_GENERATION:-0}
  _FLAZSH_UL_CONTEXT[ep]=${_FLAZSH_CONTEXT_GENERATION:-0} _FLAZSH_UL_PREFIX[ep]=${#BUFFER} _FLAZSH_UL_SIZE[ep]=${#target}
  local -i shown=$(( EPOCHREALTIME * 1000 ))
  _FLAZSH_UL_SHOWN[ep]=$shown _FLAZSH_UL_TARGET[ep]=$target
  _FLAZSH_UL_ACCEPTED[ep]=0 _FLAZSH_UL_ACTIONS[ep]=0 _FLAZSH_UL_CORRECTIONS[ep]=0 _FLAZSH_UL_INVALID[ep]=0
  _FLAZSH_UL_CURRENT=$ep _FLAZSH_UL_LAST=$BUFFER
  return 0
}
# Called after insertion with zero-based [start,end) CHARACTER coordinates.
_flazsh_utility_accept() {
  emulate -L zsh
  _flazsh_utility_enabled || return 0
  local -i ep=$_FLAZSH_UL_CURRENT start=$1 end=$2 amount cap
  (( ep>0 && ! _FLAZSH_UL_INVALID[ep] && start>=0 && end>start && end<=${#BUFFER} && ${#BUFFER}<=512 )) || return 0
  (( amount=end-start, cap=_FLAZSH_UL_SIZE[ep]-_FLAZSH_UL_PREFIX[ep] ))
  (( _FLAZSH_UL_ACCEPTED[ep]+=amount, _FLAZSH_UL_ACCEPTED[ep]=_FLAZSH_UL_ACCEPTED[ep]<cap ? _FLAZSH_UL_ACCEPTED[ep] : cap, ++_FLAZSH_UL_ACTIONS[ep] ))
  if (( ${#_FLAZSH_UL_SPAN_EP}==128 )); then _flazsh_utility_unknown; return 0; fi
  _FLAZSH_UL_SPAN_EP+=($ep) _FLAZSH_UL_SPAN_START+=($start) _FLAZSH_UL_SPAN_END+=($end)
  _FLAZSH_UL_LAST=$BUFFER
  return 0
}
_flazsh_utility_finish() {
  emulate -L zsh
  local sequence=$1 command=$2
  local -i ep i p=0 position start end kept
  local -a owner retained
  if [[ -n $sequence ]]; then
    while (( p<${#command} && p<${#_FLAZSH_UL_LAST} )) && [[ ${command[p+1]} == "${_FLAZSH_UL_LAST[p+1]}" ]]; do (( p++ )); done
    for (( i=1; i<=${#_FLAZSH_UL_SPAN_EP}; i++ )); do
      (( ep=_FLAZSH_UL_SPAN_EP[i], start=_FLAZSH_UL_SPAN_START[i], end=_FLAZSH_UL_SPAN_END[i] ))
      (( _FLAZSH_UL_INVALID[ep] )) && continue
      for (( position=start; position<end && position<p; position++ )); do
        if (( ! ${owner[position+1]:-0} )); then owner[position+1]=$ep;(( ++retained[ep] )); fi
      done
    done
  fi
  for (( ep=1; ep<=_FLAZSH_UL_COUNT; ep++ )); do
    (( _FLAZSH_UL_INVALID[ep] )) && continue
    (( kept=${retained[ep]:-0}, kept=kept<_FLAZSH_UL_ACCEPTED[ep] ? kept : _FLAZSH_UL_ACCEPTED[ep] ))
    flazsh utility-episode "$_FLAZSH_UL_IDS[ep]" "$_FLAZSH_UL_CANDIDATE[ep]" "$_FLAZSH_UL_POLICY[ep]" "$_FLAZSH_UL_CATALOG[ep]" "$_FLAZSH_UL_CONTEXT[ep]" \
      "$_FLAZSH_UL_PREFIX[ep]" "$_FLAZSH_UL_SIZE[ep]" "$_FLAZSH_UL_SHOWN[ep]" "$_FLAZSH_UL_ACCEPTED[ep]" "$kept" "$_FLAZSH_UL_ACTIONS[ep]" "$_FLAZSH_UL_CORRECTIONS[ep]" "$sequence"
  done
  _flazsh_utility_reset
  return 0
}
_flazsh_utility_preexec() {
  if _flazsh_utility_enabled && [[ ${_FLAZSH_HISTORY_EXECUTING:-0} == <1-> ]] && ! _flazsh_utility_private "$1"; then
    flazsh utility-eligible
    _flazsh_utility_finish "$_FLAZSH_HISTORY_EXECUTING" "$1"
  else _flazsh_utility_reset
  fi
  return 0
}
_flazsh_utility_line_finish() {
  # send-break may clear BUFFER before this hook. Keep the last visible line
  # for deferred cancellation; an executed nonempty command is checked below.
  [[ -z $BUFFER ]] || _flazsh_utility_edit
  _FLAZSH_UL_PENDING=1
  return 0
}
_flazsh_utility_cancel() {
  (( _FLAZSH_UL_PENDING )) || return 0
  if _flazsh_utility_enabled && ! _flazsh_utility_private "${1-$_FLAZSH_UL_LAST}"; then _flazsh_utility_finish '' ''
  else _flazsh_utility_reset
  fi
  return 0
}
_flazsh_utility_line_init() {
  # Stock ZLE does not call line-finish on Ctrl-C. A surviving ledger at the
  # next PRIMARY editor has no preexec link. Continuation/vared editors wait.
  [[ ${CONTEXT:-start} == start ]] && (( _FLAZSH_UL_COUNT )) || return 0
  local command=$_FLAZSH_UL_LAST
  if (( ! _FLAZSH_UL_PENDING && ${+ZLE_LINE_ABORTED} )); then command=$ZLE_LINE_ABORTED; fi
  _FLAZSH_UL_PENDING=1
  _flazsh_utility_cancel "$command"
}
autoload -Uz add-zsh-hook add-zle-hook-widget
add-zsh-hook preexec _flazsh_utility_preexec
add-zsh-hook precmd _flazsh_utility_cancel
add-zle-hook-widget line-finish _flazsh_utility_line_finish
add-zle-hook-widget line-init _flazsh_utility_line_init
