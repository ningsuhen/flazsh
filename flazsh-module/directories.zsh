# Directory tracking and z replacement are explicit opt-in; all prompt paths stay native.
emulate -L zsh
setopt no_aliases
typeset -gi _FLAZSH_DIRECTORIES_ACTIVE=0
[[ ${FLAZSH_DIRECTORIES_ENABLED:-0} == 1 && -x ${FLAZSH_CTL:-} ]] || return 0
if (( $+functions[z] && ! $+functions[_flazsh_legacy_z] )); then
  functions[_flazsh_legacy_z]=$functions[z]
fi
_flazsh_directory_fallback() {
  if (( $+functions[_flazsh_legacy_z] )); then
    _flazsh_legacy_z "$@"
  elif (( $# == 0 )); then
    print -ru2 -- 'usage: z QUERY...  (jump to the best-ranked visited directory matching QUERY)'
    return 2
  else
    print -ru2 -- 'z: directory provider unavailable'
    return 2
  fi
}
z() {
  emulate -L zsh
  setopt no_aliases
  # Keep legacy option/list/regex modes available, including `z` with no query.
  if (( $# == 0 )) || [[ $1 == -* && $1 != -- ]]; then
    _flazsh_directory_fallback "$@"
    return $?
  fi
  [[ $1 != -- ]] || shift
  if (( $# == 1 )) && [[ -d $1 ]]; then
    builtin cd -- "$1"
    return $?
  fi
  local destination result
  # A command substitution retains NUL in zsh. The suffix carries status even on
  # no-hit/errors; read consumes the exact path without stripping newlines.
  local response=$("$FLAZSH_CTL" jump "$@" 2>/dev/null; print -rn -- "$?")
  result=${response[-1]}
  if [[ $result == 0 ]] && IFS= read -r -d '' destination <<< "${response[1,-2]}"; then
    builtin cd -- "$destination"
  elif [[ $result == 1 ]]; then
    print -ru2 -- 'z: no matching directory'
    return 1
  else
    _flazsh_directory_fallback "$@"
  fi
}
typeset -gi _FLAZSH_DIRECTORIES_ACTIVE=1
flazsh visit
return 0
