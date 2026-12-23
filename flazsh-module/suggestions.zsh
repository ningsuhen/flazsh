# Native suggestion I/O remains in C. These widgets only edit the ZLE buffer.
typeset -gi _FLAZSH_SUGGEST_ACTIVE=1
typeset -g _ZSH_AUTOSUGGEST_DISABLED=1
# Ghost text: one mid gray reads as secondary on light and dark backgrounds
# alike (zsh 5.9 region_highlight has no faint). Color 8 does not: Solarized
# maps it to base03, invisible on dark and darker than typed text on light.
typeset -g _FLAZSH_GHOST=fg=245
POSTDISPLAY=
# Daemon highlighting (FLAZSH_HIGHLIGHT=1 on the daemon): EDIT_RESULT F6 lands in _FLAZSH_HL as
# `start end style` lines. Styles are overridable: typeset -A _FLAZSH_HL_STYLE=(command fg=green ...).
typeset -gA _FLAZSH_HL_STYLE=(
  command fg=green option fg=cyan string fg=yellow variable fg=magenta
  comment fg=245 operator fg=blue redirect fg=blue error fg=red,bold
)
typeset -g _FLAZSH_HL=
# Save the original key binding so cleanup_ can restore it on unload.
typeset -gA _FLAZSH_BIND_SAVE=()
_flazsh_bind() {
  local map=$1 key=$2 widget=$3 out k
  if [[ -n $map ]]; then
    out=$(bindkey -M "$map" "$key" 2>/dev/null)
    k="$map:$key"
  else
    out=$(bindkey "$key" 2>/dev/null)
    k="${KEYMAP:-main}:$key"
  fi
  # Only the first save counts. terminfo[kcuu1] is ^[[A on xterm and updown.zsh binds both that
  # and the literal, so a second call would otherwise store the module's own widget over the
  # stock binding and restore nothing on unload.
  [[ -n $out && -z ${_FLAZSH_BIND_SAVE[$k]+x} ]] && _FLAZSH_BIND_SAVE[$k]=${out#*\" }
  if [[ -n $map ]]; then
    bindkey -M "$map" "$key" "$widget"
  else
    bindkey "$key" "$widget"
  fi
}
_flazsh_hl_paint() {
  # Save the original _zsh_highlight so cleanup_ can restore it on unload. The guard has
  # to test set-ness, not emptiness: `${var+}` with an empty word is empty either way, so a bare
  # `+` would re-save on every paint and capture the retired body this function just installed.
  if [[ -z ${_FLAZSH_HL_SAVED+x} ]]; then
    _FLAZSH_HL_SAVED=${functions[_zsh_highlight]:-}
    _FLAZSH_HL_EXISTED=${+functions[_zsh_highlight]}
  fi
  # Retire the in-shell highlighter: both zsh-syntax-highlighting and fast-syntax-highlighting
  # repaint through `_zsh_highlight`, so a no-op there silences either, even if loaded late.
  [[ $functions[_zsh_highlight] == *flazsh-retired* ]] ||
    function _zsh_highlight() { : flazsh-retired; return 0 }
  local -a mine=( ${(M)region_highlight:#*memo=flazsh-hl} ) want=()
  local line start end name
  for line in ${(f)_FLAZSH_HL}; do
    read -r start end name <<<$line
    [[ -n $name && -n $_FLAZSH_HL_STYLE[$name] ]] || continue
    want+=( "$start $end $_FLAZSH_HL_STYLE[$name] memo=flazsh-hl" )
  done
  [[ "${mine[*]}" == "${want[*]}" ]] ||
    region_highlight=( ${region_highlight:#*memo=flazsh-hl} $want )
}
_flazsh_suggest_highlight() {
  [[ -n $_FLAZSH_HL ]] && _flazsh_hl_paint ||
    { (( ${#region_highlight:#*memo=flazsh-hl} != ${#region_highlight} )) && _flazsh_hl_paint; }
  # Rewrite region_highlight only when the ghost-text span changed.
  if [[ -n $POSTDISPLAY ]]; then
    local want="${#BUFFER} $(( ${#BUFFER}+${#POSTDISPLAY} )) $_FLAZSH_GHOST memo=flazsh-suggest"
    # Count only our own entries: the syntax highlighter's are none of our business.
    local -a mine=( ${(M)region_highlight:#*memo=flazsh-suggest} )
    (( ${#mine} == 1 )) && [[ $mine[1] == "$want" ]] ||
      region_highlight=( ${region_highlight:#*memo=flazsh-suggest} "$want" )
  elif (( ${#region_highlight} )); then
    region_highlight=( ${region_highlight:#*memo=flazsh-suggest} )
  fi
  (( $+functions[_flazsh_utility_paint] )) && _flazsh_utility_paint
  return 0
}
_flazsh_suggest_redraw() {
  # The utility ledger's buffer diff runs once, inside _flazsh_utility_paint.
  flazsh edit
  _flazsh_suggest_highlight
  return 0
}
_flazsh_suggest_preexec() { flazsh observe "$1" }
autoload -Uz add-zsh-hook
add-zsh-hook preexec _flazsh_suggest_preexec
_flazsh_suggest_accept() {
  if [[ -n $POSTDISPLAY && $CURSOR == ${#BUFFER} ]]; then
    (( $+functions[_flazsh_utility_paint] )) && _flazsh_utility_paint
    local -i start=${#BUFFER}
    BUFFER+=$POSTDISPLAY
    CURSOR=${#BUFFER}
    POSTDISPLAY=
    (( $+functions[_flazsh_utility_accept] )) && _flazsh_utility_accept $start ${#BUFFER}
  elif [[ -z $BUFFER ]] && (( $+functions[_flazsh_resume_offer] )) && _flazsh_resume_offer; then
    # An agent just exited and printed how to resume it: the offer is in the buffer.
    :
  elif (( _FLAZSH_HINT_ID )) && [[ -n $_FLAZSH_HINT_FIX ]]; then
    # Failure hint: first press puts the fix in the buffer, the next cycles; after the last candidate
    # the buffer is the user's own text again and the fix is candidate 1, armed for the next press.
    if [[ $BUFFER != $_FLAZSH_HINT_FIX ]]; then
      _FLAZSH_HINT_TYPED=$BUFFER
      BUFFER=$_FLAZSH_HINT_FIX
    else
      flazsh hint-next
      case $? in
        0) BUFFER=$_FLAZSH_HINT_FIX ;;
        2) BUFFER=$_FLAZSH_HINT_TYPED ;;
        *) return 0 ;;
      esac
      zle reset-prompt
    fi
    CURSOR=${#BUFFER}
  else
    zle .end-of-line
  fi
  return 0
}
_flazsh_suggest_forward() {
  if [[ -n $POSTDISPLAY && $CURSOR == ${#BUFFER} ]]; then
    _flazsh_suggest_accept
  else
    zle .forward-char
  fi
}
_flazsh_suggest_word() {
  if [[ -n $POSTDISPLAY && $CURSOR == ${#BUFFER} ]]; then
    (( $+functions[_flazsh_utility_paint] )) && _flazsh_utility_paint
    local -i start=${#BUFFER}
    BUFFER+=$POSTDISPLAY
    zle .forward-word
    local end=$CURSOR
    POSTDISPLAY=${BUFFER[$((end+1)),-1]}
    BUFFER=${BUFFER[1,end]}
    (( $+functions[_flazsh_utility_accept] )) && _flazsh_utility_accept $start ${#BUFFER}
  else
    zle .forward-word
  fi
  return 0
}
autoload -Uz add-zle-hook-widget
add-zle-hook-widget line-pre-redraw _flazsh_suggest_redraw
zle -N _flazsh_suggest_accept
zle -N _flazsh_suggest_forward
zle -N _flazsh_suggest_word
# zsh-autocomplete restores its region_highlight snapshot when its list lands, which drops the ghost's
# gray; it then calls this name (zsh-autosuggestions' hook) if defined. flazsh owns the ghost here.
(( $+functions[_zsh_autosuggest_highlight_apply] )) || _zsh_autosuggest_highlight_apply() { _flazsh_suggest_highlight }
# $terminfo[] only exists once zsh/terminfo is loaded; without it the kcuf1 binding below is skipped.
zmodload -s zsh/terminfo
for _flazsh_map in emacs viins; do
  _flazsh_bind $_flazsh_map '^[[F' _flazsh_suggest_accept
  _flazsh_bind $_flazsh_map '^[[4~' _flazsh_suggest_accept
  _flazsh_bind $_flazsh_map '^[OF' _flazsh_suggest_accept
  _flazsh_bind $_flazsh_map '^@' _flazsh_suggest_accept
  _flazsh_bind $_flazsh_map '^[[C' _flazsh_suggest_forward
  # Application cursor mode (smkx) sends Right as ^[OC; zsh leaves it unbound in
  # emacs and on vi-forward-char in viins, so the ghost would never be accepted.
  _flazsh_bind $_flazsh_map '^[OC' _flazsh_suggest_forward
  [[ -n ${terminfo[kcuf1]} ]] && _flazsh_bind $_flazsh_map "${terminfo[kcuf1]}" _flazsh_suggest_forward
  _flazsh_bind $_flazsh_map '^F' _flazsh_suggest_forward
  _flazsh_bind $_flazsh_map '^[f' _flazsh_suggest_word
  _flazsh_bind $_flazsh_map '^[[1;3C' _flazsh_suggest_word
  _flazsh_bind $_flazsh_map '^[[1;5C' _flazsh_suggest_word
done
unset _flazsh_map
