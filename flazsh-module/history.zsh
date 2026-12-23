# Native local-pane history picker. Enter edits BUFFER; it never executes it.
# One flazsh-ctl process owns the UI and persistent daemon connection.
_flazsh_history_picker() {
  emulate -L zsh
  setopt localoptions no_aliases
  [[ -x ${FLAZSH_CTL:-} ]] || { zle -M 'Native history picker unavailable'; return 1; }
  local selected
  # No `zle -I`: the picker draws inline below the cursor line, anchored to
  # it, and puts the cursor back on exit; reset-prompt then repaints in place.
  if IFS= read -r -d '' selected < <(
    FLAZSH_SOCKET=${FLAZSH_SOCKET:-${FLAZSH_PREVIEW_SOCKET:-}} \
    FLAZSH_PICKER_SESSION=${_FLAZSH_SESSION:-} \
    "$FLAZSH_CTL" history-picker --query "$BUFFER"
  ); then
    BUFFER=$selected
    CURSOR=${#BUFFER}
  fi
  zle reset-prompt
  zle -R
}
zle -N _flazsh_history_picker
_flazsh_bind emacs '^R' _flazsh_history_picker
_flazsh_bind viins '^R' _flazsh_history_picker
_flazsh_bind vicmd '^R' _flazsh_history_picker
