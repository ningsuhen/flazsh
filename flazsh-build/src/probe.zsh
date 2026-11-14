# Read-only dependency probe: runs the trusted input once in a disposable
# interactive zsh. stderr carries SOURCE_TRACE lines, then one fpath: line per entry.
setopt sourcetrace
builtin source "$1" >/dev/null
unsetopt sourcetrace
for __d in ${(u)fpath[@]}; do print -u2 -r -- "fpath:$__d"; done
