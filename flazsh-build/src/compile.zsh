# Reparse serialized definitions in a clean process. zcompile can crash when
# handed plugin-private native programs retained by the capture process.
emulate -LR zsh
setopt noaliases
builtin source "$1/modules.zsh" || exit 1
builtin source "$1/functions.zsh" || exit 1
builtin zcompile -M -c -- "$1/functions.zwc" ${(f)"$(<"$1/functions.names")"} || exit 1
if [[ -s $1/promoted.names ]]; then
  builtin zcompile -U -M "$1/promoted.zwc" "$1"/promoted/*(N) || exit 1
fi
