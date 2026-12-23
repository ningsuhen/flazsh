# Source before any add-zle-hook-widget call. Needs zsh/zle.
# zsh-syntax-highlighting and fast-syntax-highlighting wrap every widget, including a hook widget that
# add-zle-hook-widget already owns: zle-line-init -> highlight wrapper -> azhw:zle-line-init. A profile
# that loads the highlighter twice stacks the wrappers. The next add-zle-hook-widget registers the
# outermost wrapper as a hook of its own dispatcher, and the first prompt recurses until FUNCNEST.
# Follow the wrapper chain; when it ends at the dispatcher, re-point the hook widget at the dispatcher.
() {
  emulate -L zsh
  local hook target
  local -i hops
  for hook in zle-{line-init,line-finish,line-pre-redraw,keymap-select,isearch-exit,isearch-update,history-line-set}; do
    target=$hook
    for (( hops = 0; hops < 16; hops++ )); do
      [[ $widgets[$target] == user:_zsh_highlight_widget_* ]] || break
      target=${widgets[$target]#user:_zsh_highlight_widget_}
    done
    [[ $target != $hook && $widgets[$target] == user:azhw:$hook ]] && zle -N $hook azhw:$hook
  done
  return 0
}
