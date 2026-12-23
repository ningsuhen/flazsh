#!/bin/sh
# Read-only readiness gate. Exit 0 only if every check passes; a failed check
# names what to run to fix it.
set -u
H="${FLAZSH_HOME:-$HOME/.local/share/flazsh}"
fail=0
# chk FIX COMMAND...: run COMMAND quietly; on failure print FIX beside it.
chk() { fix=$1; shift; if "$@" >/dev/null 2>&1; then echo "ok    $*"; else echo "FAIL  $*"; echo "      fix: $fix"; fail=1; fi; }
ASSETS="run sh @OUT@/install-assets.sh"
STORE="run sh @OUT@/build-store.sh"
chk "re-run flazsh-cutover prepare" zsh -n "@OUT@/zshrc.candidate"
chk "$STORE" test -r "$H/store/current/init.zsh"
chk "$ASSETS" test -r "$H/runtime/init.zsh"
chk "$ASSETS" test -r "$H/runtime/flazsh.so"
chk "$ASSETS" test -x "$H/bin/flazsh-ctl"
chk "build flazsh-build in @REPO@ (cargo build --release -p flazsh-build), then $STORE" "@REPO@/target/release/flazsh-build" verify "$H/store/current"
chk "start the flazsh daemon; it is not answering on its socket" "$H/bin/flazsh-ctl" ping
[ "$(shasum -a 256 < "@ZDOT@/.zshrc" | cut -d' ' -f1)" = "@LIVE_SHA@" ] \
  && echo "ok    live .zshrc unchanged since review" \
  || { echo "FAIL  live .zshrc changed since review"; echo "      fix: re-run flazsh-cutover prepare"; fail=1; }
[ "$fail" = 0 ] || echo "preflight failed: apply the fixes above, then run apply.sh again"
exit $fail
