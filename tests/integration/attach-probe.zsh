# Source only in the owner's dedicated test shell. Ctrl+X Ctrl+B snapshots the
# editor without accepting/executing its buffer. No production config changes.
typeset -g FLAZSH_UX_PROBE_DIR=${1:?pass a scratch directory}
typeset -g _FLAZSH_UX_OLD_HOST_SET=${+HISTDB_HOST}
typeset -g _FLAZSH_UX_OLD_HOST=${HISTDB_HOST-}
if [[ ${FLAZSH_TEST_LEGACY_HOST_FIX:-0} == 1 && -z $HISTDB_HOST && -n $HISTDB_RS_HOST ]] && (( $+functions[sql_escape] )); then
  # Controlled experiment for the shared legacy writer/reader initialization gap.
  # This changes only the test shell and is undone by detach.
  HISTDB_HOST="'$(sql_escape "$HISTDB_RS_HOST")'"
fi
typeset -g _FLAZSH_UX_OLD_FZF_TMUX_SET=${+FZF_TMUX}
typeset -g _FLAZSH_UX_OLD_FZF_TMUX=${FZF_TMUX-}
typeset -g _FLAZSH_UX_OLD_FZF_OPTS_SET=${+FZF_TMUX_OPTS}
typeset -g _FLAZSH_UX_OLD_FZF_OPTS=${FZF_TMUX_OPTS-}
# tmux send-keys targets a pane's PTY, not its client-side popup. Exercise the
# identical widgets inline here; test the popup separately with real UI input.
export FZF_TMUX=0 FZF_TMUX_OPTS=
typeset -ga _FLAZSH_UX_OLD_BINDINGS
typeset -ga _FLAZSH_UX_OLD_IGNORE_WIDGETS
_FLAZSH_UX_OLD_IGNORE_WIDGETS=("${ZSH_AUTOSUGGEST_IGNORE_WIDGETS[@]}")
ZSH_AUTOSUGGEST_IGNORE_WIDGETS+=(_flazsh_ux_capture)
_FLAZSH_UX_OLD_BINDINGS=()
for _flazsh_map in emacs viins vicmd; do
  _FLAZSH_UX_OLD_BINDINGS+=("$(bindkey -M $_flazsh_map '^X^B')")
done
unset _flazsh_map
_flazsh_ux_capture() {
  print -rn -- "$BUFFER" >| "$FLAZSH_UX_PROBE_DIR/buffer"
  print -rn -- "$POSTDISPLAY" >| "$FLAZSH_UX_PROBE_DIR/postdisplay"
  print -r -- "$CURSOR" >| "$FLAZSH_UX_PROBE_DIR/cursor"
  print -r -- "$KEYMAP" >| "$FLAZSH_UX_PROBE_DIR/keymap"
  print -r -- "${_FLAZSH_PROMPT_REVISION:-0}" >| "$FLAZSH_UX_PROBE_DIR/prompt_revision"
  print -r -- "$EPOCHREALTIME" >| "$FLAZSH_UX_PROBE_DIR/captured"
}
zle -N _flazsh_ux_capture
bindkey -M emacs '^X^B' _flazsh_ux_capture
bindkey -M viins '^X^B' _flazsh_ux_capture
bindkey -M vicmd '^X^B' _flazsh_ux_capture
_flazsh_ux_detach() {
  local -a keymaps=(emacs viins vicmd)
  local i
  for ((i=1;i<=3;i++)); do
    # These strings come only from zsh's own bindkey serialization above.
    eval "bindkey -M $keymaps[$i] $_FLAZSH_UX_OLD_BINDINGS[$i]"
  done
  zle -D _flazsh_ux_capture
  ZSH_AUTOSUGGEST_IGNORE_WIDGETS=("${_FLAZSH_UX_OLD_IGNORE_WIDGETS[@]}")
  if (( _FLAZSH_UX_OLD_HOST_SET )); then
    HISTDB_HOST=$_FLAZSH_UX_OLD_HOST
  else
    unset HISTDB_HOST
  fi
  unset _FLAZSH_UX_OLD_HOST_SET _FLAZSH_UX_OLD_HOST
  if (( _FLAZSH_UX_OLD_FZF_TMUX_SET )); then
    export FZF_TMUX=$_FLAZSH_UX_OLD_FZF_TMUX
  else
    unset FZF_TMUX
  fi
  if (( _FLAZSH_UX_OLD_FZF_OPTS_SET )); then
    export FZF_TMUX_OPTS=$_FLAZSH_UX_OLD_FZF_OPTS
  else
    unset FZF_TMUX_OPTS
  fi
  unset _FLAZSH_UX_OLD_FZF_TMUX_SET _FLAZSH_UX_OLD_FZF_TMUX _FLAZSH_UX_OLD_FZF_OPTS_SET _FLAZSH_UX_OLD_FZF_OPTS
  unfunction _flazsh_ux_capture _flazsh_ux_detach
  unset FLAZSH_UX_PROBE_DIR _FLAZSH_UX_OLD_BINDINGS _FLAZSH_UX_OLD_IGNORE_WIDGETS
}
print -r -- FLAZSH_UX_PROBE_READY
