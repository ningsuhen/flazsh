# Native suggestion I/O remains in C. These widgets only edit the ZLE buffer.
typeset -gi _FLAZSH_SUGGEST_ACTIVE=1
typeset -g _ZSH_AUTOSUGGEST_DISABLED=1
# Ghost text: one mid gray reads as secondary on light and dark backgrounds
# alike (zsh 5.9 region_highlight has no faint). Color 8 does not: Solarized
# maps it to base03, invisible on dark and darker than typed text on light.
typeset -g _FLAZSH_GHOST=fg=245
POSTDISPLAY=
_flazsh_suggest_highlight() {
  # Rewrite region_highlight only when the ghost-text span changed.
  if [[ -n $POSTDISPLAY ]]; then
    local want="${#BUFFER} $(( ${#BUFFER}+${#POSTDISPLAY} )) $_FLAZSH_GHOST memo=flazsh-suggest"
    (( ${#region_highlight} == 1 && ${region_highlight[(Ie)$want]} )) ||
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
ZSH_AUTOSUGGEST_IGNORE_WIDGETS+=(_flazsh_fd _flazsh_suggest_redraw _flazsh_suggest_accept _flazsh_suggest_forward _flazsh_suggest_word)
for _flazsh_map in emacs viins; do
  bindkey -M $_flazsh_map '^[[F' _flazsh_suggest_accept
  bindkey -M $_flazsh_map '^[[4~' _flazsh_suggest_accept
  bindkey -M $_flazsh_map '^[OF' _flazsh_suggest_accept
  bindkey -M $_flazsh_map '^@' _flazsh_suggest_accept
  bindkey -M $_flazsh_map '^[[C' _flazsh_suggest_forward
  bindkey -M $_flazsh_map '^F' _flazsh_suggest_forward
  bindkey -M $_flazsh_map '^[f' _flazsh_suggest_word
  bindkey -M $_flazsh_map '^[[1;3C' _flazsh_suggest_word
  bindkey -M $_flazsh_map '^[[1;5C' _flazsh_suggest_word
done
unset _flazsh_map
