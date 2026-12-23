#!/bin/sh
# Install runtime assets (module, adapter, flazsh-ctl) into a new immutable,
# content-named directory and switch `runtime` atomically. Nothing already
# installed is overwritten, so shells that mapped an older module are safe.
# flazsh.so is the C module: build it first with
#   make -C @REPO@/flazsh-module ZSH_SOURCE=<configured zsh 5.9 source tree>
# (the Zig port is not part of this cutover).
set -eu
R="@REPO@"
[ -f "$R/flazsh-module/flazsh.so" ] || { echo "missing flazsh-module/flazsh.so: run the make command above" >&2; exit 1; }
[ "$R/flazsh-module/flazsh.so" -nt "$R/flazsh-module/flazsh.zig" ] || { echo "flazsh.so is older than flazsh.zig: rebuild it" >&2; exit 1; }
H="${FLAZSH_HOME:-$HOME/.local/share/flazsh}"
# Atomic symlink swap: rename over the link itself, never into the directory it points to.
case "$(uname)" in Linux) NOFOLLOW=-T ;; *) NOFOLLOW=-h ;; esac
SUM=$( { cat "$R"/flazsh-module/*.zsh "$R/flazsh-module/flazsh.so"; echo bundle-alias; /bin/zsh --version; } | shasum -a 256 | cut -c1-16)
D="$H/assets/$SUM"
mkdir -p "$H/assets" "$H/bin"
if [ ! -d "$D" ]; then
  T="$D.tmp.$$"; mkdir -p "$T"
  cp "$R"/flazsh-module/*.zsh "$R/flazsh-module/flazsh.so" "$T/"
  [ "$(uname)" != Darwin ] || codesign --force -s - "$T/flazsh.so"
  # Homebrew zsh (native arm64) looks for <module>.bundle; Apple zsh looks for .so; ship both.
  ln -s flazsh.so "$T/flazsh.bundle"
  # Byte-compile after the copy so each .zwc is newer than its .zsh (zsh then loads
  # it automatically). The checksum above covers sources only, never .zwc output.
  for f in "$T"/*.zsh; do /bin/zsh -fc 'zcompile -- "$1"' _ "$f"; done
  # Some macOS filesystems require write access to the directory being renamed.
  # Freeze its contents first, keeping only the staging root writable until it
  # reaches its final name. Publish the runtime pointer only after freezing it.
  chmod -R a-w "$T"
  chmod u+w "$T"
  mv "$T" "$D"
  chmod a-w "$D"
fi
ln -sfn "assets/$SUM" "$H/runtime.new" && mv -f $NOFOLLOW "$H/runtime.new" "$H/runtime"
# Never expose a partial binary: copy beside the target, then rename (always, as
# the tool builds can change without changing $SUM). flazsh-build is installed
# too: the profile refresh agent (build-store.sh) runs it unattended.
trap 'rm -f "$H"/bin/*.tmp.$$' EXIT
for tool in flazsh-ctl flazsh-build; do
  staged="$H/bin/$tool.$SUM.tmp.$$"
  cp "$R/target/release/$tool" "$staged"
  chmod 755 "$staged"
  mv -f "$staged" "$H/bin/$tool.$SUM"
  ln -sfn "$tool.$SUM" "$H/bin/$tool.new" && mv -f $NOFOLLOW "$H/bin/$tool.new" "$H/bin/$tool"
done
# Keep the live target and the newest other version (rollback); drop older ones.
# Unlinking a binary a running process still maps is safe on this filesystem.
prune_bin() {
  _cur=$(readlink "$H/bin/$1" 2>/dev/null || true); _kept=0
  for _f in $(ls -t "$H/bin/$1".* 2>/dev/null); do
    _b=${_f##*/}
    case $_b in "$_cur"|*.tmp.*|"$1.new") continue ;; esac
    _kept=$((_kept + 1))
    [ "$_kept" -le 1 ] || rm -f "$_f"
  done
}
for tool in flazsh-ctl flazsh-build; do prune_bin "$tool"; done
# Best effort: drop superseded installs, keeping live + previous and anything a live zsh maps.
"$H/bin/flazsh-build" gc "$H" || true
echo "runtime -> assets/$SUM"
