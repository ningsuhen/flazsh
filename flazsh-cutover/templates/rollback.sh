#!/bin/sh
# Restore the startup files from a backup (default: latest), byte for byte.
# Usage: rollback.sh [BACKUP_DIR]. Does not touch daemons.
set -eu
Z="@ZDOT@"
D="${1:-$HOME/.local/state/flazsh-cutover/latest}"
(cd "$D" && shasum -a 256 -c SHA256SUMS >/dev/null) || { echo "backup corrupt: $D" >&2; exit 1; }
cp "$Z/.zshrc" "$D/rolled-back.zshrc" 2>/dev/null || true
trap 'rm -f "$Z"/.z*.new.$$' EXIT
for f in .zshrc .zshenv .zprofile; do
  if [ -f "$D/$f" ]; then cp "$D/$f" "$Z/$f.new.$$"; fi
done
for f in .zshrc .zshenv .zprofile; do
  if [ -f "$D/$f" ]; then mv -f "$Z/$f.new.$$" "$Z/$f"; fi
done
rm -f "$Z/.zshrc.pre-flazsh"
echo "restored from $D (new shells use the previous config)"
