#!/bin/sh
# Read-only readiness gate. Exit 0 only if every check passes.
set -u
H="${FLAZSH_HOME:-$HOME/.local/share/flazsh}"
fail=0
chk() { if "$@" >/dev/null 2>&1; then echo "ok    $*"; else echo "FAIL  $*"; fail=1; fi; }
chk zsh -n "@OUT@/zshrc.candidate"
chk test -r "$H/store/current/init.zsh"
chk test -r "$H/runtime/init.zsh"
chk test -r "$H/runtime/flazsh.so"
chk test -x "$H/bin/flazsh-ctl"
chk "@REPO@/target/release/flazsh-build" verify "$H/store/current"
chk "$H/bin/flazsh-ctl" ping
[ "$(shasum -a 256 < "@ZDOT@/.zshrc" | cut -d' ' -f1)" = "@LIVE_SHA@" ] \
  && echo "ok    live .zshrc unchanged since review" \
  || { echo "FAIL  live .zshrc changed since review; re-run prepare"; fail=1; }
exit $fail
