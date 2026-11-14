"""Opt-in owner-config capture/parity/benchmark; never changes live home files."""
from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
import os
import pty
import re
import statistics
import subprocess
import sys
import time


@dataclass(frozen=True)
class Measurement:
    milliseconds: float
    rss_bytes: int


if sys.version_info[:3] != (3, 12, 2):
    raise SystemExit("Use the project Python 3.12.2 venv")
root = Path(__file__).resolve().parents[2]
home = Path.home()
scratch = root / ".tmp/real-config"
scratch.mkdir(mode=0o700, parents=True, exist_ok=True)
cache = scratch / "cache"
cache.mkdir(exist_ok=True)
zdot = scratch / "zdot"
zdot.mkdir(exist_ok=True)
(cache / "symbolichotkeys-off").write_text(time.strftime("%Y-%m-%d") + "\n")
policy = scratch / "read-only-home.sb"
policy.write_text(
    '(version 1)\n(allow default)\n'
    f'(deny file-write* (subpath "{home}"))\n'
    f'(allow file-write* (subpath "{scratch}"))\n'
    '(deny process-exec (literal "/usr/bin/ssh-add") (literal "/usr/bin/ssh-agent"))\n'
)
environment = os.environ.copy()
environment.pop("CLAUDECODE", None)
environment.update(HISTDB_RS_CLIENT="/usr/bin/true", XDG_CACHE_HOME=str(cache),
                   ZDOTDIR=str(zdot), TERM="xterm-256color")
guard = ["/usr/bin/sandbox-exec", "-f", str(policy)]
compiler = root / "target/debug/flazsh-build"
profile = root / "flazsh-build/profile.zsh"
store = scratch / "store"
build = subprocess.run([*guard, str(compiler), str(profile), str(store)],
                       cwd=home, env=environment, capture_output=True, text=True)
if build.returncode:
    (scratch / "build.failure").write_text(build.stderr)
    names = re.findall(r"(?:uncaptured global|process identity cannot be captured|static global is missing, special, or readonly|unsupported module|conflicting static/runtime global): ([A-Za-z_][A-Za-z0-9_/]*)", build.stderr)
    print("capture_failed; unsupported_names=" + ",".join(sorted(set(names))))
    raise SystemExit(build.returncode)
init = store / "current/init.zsh"
dump = scratch / "inspect.zsh"
dump.write_text(r'''
exec > "$2.startup" 2>&1
builtin source "$1" || exit 1
builtin alias -L > "$2.aliases"
builtin alias -L -g >> "$2.aliases"
builtin alias -L -s >> "$2.aliases"
builtin zstyle -L > "$2.styles"
builtin functions -M > "$2.math-functions"
builtin hash -d -L > "$2.named-directories"
builtin zle -l -L > "$2.widgets"
{
  for __flazsh_map in ${(f)"$(builtin bindkey -l)"}; do
    print -r -- "$__flazsh_map"
    builtin bindkey -M "$__flazsh_map" -L
  done
  builtin bindkey -l -L
} > "$2.maps"
{
  for __flazsh_option in ${(ok)options}; do
    case $__flazsh_option in localoptions|localpatterns|localtraps) continue ;; esac
    print -r -- "$__flazsh_option=$options[$__flazsh_option]"
  done
} > "$2.options"
print -rl -- ${(ok)functions} > "$2.function-names"
print -r -- "aliases=${#aliases} widgets=${#widgets} functions=${#functions}" > "$2.counts"
HISTFILE="$2.history"
SAVEHIST=0
''')


def inspect(source: Path, label: str) -> None:
    master, slave = pty.openpty()
    try:
        child = subprocess.run([*guard, "/bin/zsh", "-dfi", "--", str(dump),
                                str(source), str(scratch / label)], cwd=home,
                               env=environment, stdin=slave, stdout=slave,
                               stderr=subprocess.PIPE, timeout=30)
        if child.returncode:
            raise SystemExit(f"{label}: isolated PTY inspection failed (details retained privately)")
    finally:
        os.close(master)
        os.close(slave)


inspect(profile, "source")
inspect(init, "compiled")
categories = ("aliases", "styles", "widgets", "maps", "options", "function-names", "math-functions", "named-directories")
failed: list[str] = []
for category in categories:
    expected = (scratch / f"source.{category}").read_bytes()
    actual = (scratch / f"compiled.{category}").read_bytes()
    if category == "math-functions":
        # Native registry iteration order changes after reinsertion; definition
        # identity, arity and target are the contract, not hash-table order.
        expected = b"\n".join(sorted(expected.splitlines()))
        actual = b"\n".join(sorted(actual.splitlines()))
    matched = expected == actual
    print(f"{category}: {'match' if matched else 'DIFFER'}")
    if not matched:
        failed.append(category)
print((scratch / "compiled.counts").read_text().strip())
if failed:
    raise SystemExit("Parity failed; values retained privately, no live migration")

measure = scratch / "measure.zsh"
measure.write_text('exec >/dev/null 2>&1\nsource "$1" || exit 1\nSAVEHIST=0\nHISTFILE=\"$2\"\n')


def sample(source: Path) -> Measurement:
    start = time.perf_counter()
    result = subprocess.run(["/usr/bin/time", "-l", *guard, "/bin/zsh", "-dfi", "--",
                             str(measure), str(source), str(scratch / "history")],
                            cwd=home, env=environment, capture_output=True, text=True, timeout=30)
    if result.returncode:
        raise SystemExit("Measurement failed; no result claimed")
    match = re.search(r"(\d+)\s+maximum resident set size", result.stderr)
    if not match:
        raise SystemExit("Native RSS accounting unavailable")
    return Measurement((time.perf_counter() - start) * 1000, int(match[1]))


for label, source in (("source", home / ".zshrc"), ("compiled", init)):
    sample(source)
    samples = [sample(source) for _ in range(30)]
    print(f"{label}: n=30 median_ms={statistics.median(s.milliseconds for s in samples):.3f} "
          f"median_max_rss_bytes={statistics.median(s.rss_bytes for s in samples):.0f}")
print(f"digest_bytes={(store / 'current/functions.zwc').stat().st_size}")
