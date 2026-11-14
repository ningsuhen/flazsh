# fzf sources this file for each preview. The daemon owns the read-only DB handle;
# no direct sqlite3 invocation, policy exception, shell SQL or helper pipelines.
histdb-detail() {
  [[ $# -ge 2 && $2 == <-> ]] || return 1
  if [[ ! -x ${FLAZSH_CTL:-} || -z ${FLAZSH_PREVIEW_SOCKET:-} ]]; then
    print -r -- 'History preview service is unavailable.'
    return 1
  fi
  FLAZSH_SOCKET=$FLAZSH_PREVIEW_SOCKET "$FLAZSH_CTL" detail "$2"
}
