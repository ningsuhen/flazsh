# Global Up/Down is opt-in (FLAZSH_GLOBAL_UPDOWN=1, default off). Up walks history that starts with
# the text left of the cursor, newest first across every pane; Down walks back and ends on what was
# typed. One `flazsh-ctl recent` call per walk, on the key press, never on the keystroke path. A
# multi-line buffer or an unreachable daemon falls back to zsh's own Up/Down.
emulate -L zsh
setopt no_aliases
[[ ${FLAZSH_GLOBAL_UPDOWN:-0} == 1 && -x ${FLAZSH_CTL:-} ]] || return 0
typeset -ga _flazsh_ud_list=()
typeset -g _flazsh_ud_prefix='' _flazsh_ud_line=''
typeset -gi _flazsh_ud_index=-1
_flazsh_ud_reset() { _flazsh_ud_list=(); _flazsh_ud_prefix=''; _flazsh_ud_line=''; _flazsh_ud_index=-1 }
_flazsh_ud_show() {
  BUFFER=$1
  CURSOR=$#BUFFER
  _flazsh_ud_line=$BUFFER
}
flazsh-global-up() {
  emulate -L zsh
  setopt no_aliases
  if (( _flazsh_ud_index < 0 )) || [[ $BUFFER != $_flazsh_ud_line ]]; then
    [[ $BUFFER != *$'\n'* ]] || { zle .up-line-or-history; return 0 }
    local prefix=${BUFFER[1,CURSOR]}
    local response=$("$FLAZSH_CTL" recent "$prefix" 2>/dev/null; print -rn -- "$?")
    case ${response[-1]} in
      0|1) ;;
      *) _flazsh_ud_reset; zle .up-line-or-history; return 0 ;;
    esac
    _flazsh_ud_list=("${(@0)${response[1,-2]}}")
    _flazsh_ud_list=("${(@)_flazsh_ud_list:#}")
    _flazsh_ud_prefix=$prefix
    _flazsh_ud_index=0
    _flazsh_ud_line=$BUFFER
  fi
  (( _flazsh_ud_index < $#_flazsh_ud_list )) || return 0
  (( ++_flazsh_ud_index ))
  _flazsh_ud_show ${_flazsh_ud_list[_flazsh_ud_index]}
}
flazsh-global-down() {
  emulate -L zsh
  setopt no_aliases
  if (( _flazsh_ud_index > 0 )) && [[ $BUFFER == $_flazsh_ud_line ]]; then
    (( --_flazsh_ud_index ))
    if (( _flazsh_ud_index )); then
      _flazsh_ud_show ${_flazsh_ud_list[_flazsh_ud_index]}
    else
      _flazsh_ud_show $_flazsh_ud_prefix
    fi
  else
    zle .down-line-or-history
  fi
  return 0
}
zle -N flazsh-global-up
zle -N flazsh-global-down
autoload -Uz add-zle-hook-widget
add-zle-hook-widget line-init _flazsh_ud_reset
zmodload -s zsh/terminfo
for _flazsh_map in emacs viins; do
  _flazsh_bind $_flazsh_map '^[[A' flazsh-global-up
  _flazsh_bind $_flazsh_map '^[OA' flazsh-global-up
  _flazsh_bind $_flazsh_map '^[[B' flazsh-global-down
  _flazsh_bind $_flazsh_map '^[OB' flazsh-global-down
  [[ -n ${terminfo[kcuu1]} ]] && _flazsh_bind $_flazsh_map "${terminfo[kcuu1]}" flazsh-global-up
  [[ -n ${terminfo[kcud1]} ]] && _flazsh_bind $_flazsh_map "${terminfo[kcud1]}" flazsh-global-down
done
unset _flazsh_map
return 0
