"""Per-shell leak soak: one PTY zsh with the native module on a private daemon must not
grow with use. Warm-up 200 prompts, then 1,000 more; physical footprint sampled every
100. Fails when the least-squares slope over the last 1,000 prompts exceeds 64 KB per
1,000 prompts. The slope is asserted, never an absolute size: allocator caching makes
single samples noisy.

    cargo build -p flazsh -p flazsh-ctl && make -C flazsh-module ZSH_SOURCE=<zsh 5.9 tree>
    python flazsh-build/benchmarks/shell_soak.py [--history ~/.histdb/zsh-history.db]

The history database is copied (sqlite3 .backup) into .tmp/shell-soak/ and deleted at the
end; the daemon has its own socket and lock. Nothing live is touched. Each prompt types a
few characters, accepts or clears the suggestion, and a `cd` runs every tenth prompt.
Suggestions are cleared before Enter, so no history command is ever executed.
"""
from __future__ import annotations
import argparse, ctypes, os, pty, shutil, signal, subprocess, sys, threading, time
from dataclasses import dataclass
from pathlib import Path

if sys.version_info[:3] != (3, 12, 2):
    raise SystemExit("Use the project Python 3.12.2 venv")

ROOT = Path(__file__).resolve().parents[2]
WARMUP, MEASURED, EVERY = 200, 1000, 100
LIMIT_KB_PER_1000 = 64.0
WORDS = ["git s", "ca", "ls -", "cd ", "rg to", "make", "pnpm t", "fd -e"]


class Usage(ctypes.Structure):
    _fields_ = [("uuid", ctypes.c_ubyte * 16)] + [(n, ctypes.c_uint64) for n in ("user", "system", "idle", "interrupt", "pageins", "wired", "resident", "footprint", "start", "exit")]


lib = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
lib.proc_pid_rusage.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]


def footprint_kb(pid: int) -> float:
    usage = Usage()
    if lib.proc_pid_rusage(pid, 0, ctypes.byref(usage)):
        raise OSError(ctypes.get_errno(), "proc_pid_rusage")
    return usage.footprint / 1024


@dataclass(frozen=True)
class Sample:
    prompt: int
    footprint_kb: float


def slope_per_1000(samples: list[Sample]) -> float:
    """Least-squares slope in KB per 1,000 prompts."""
    n = len(samples)
    mx = sum(s.prompt for s in samples) / n
    my = sum(s.footprint_kb for s in samples) / n
    num = sum((s.prompt - mx) * (s.footprint_kb - my) for s in samples)
    den = sum((s.prompt - mx) ** 2 for s in samples)
    return num / den * 1000


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--history", default=str(Path.home() / ".histdb/zsh-history.db"))
    ap.add_argument("--measured", type=int, default=MEASURED, help="prompts after warm-up (default 1000)")
    args = ap.parse_args()
    measured = args.measured
    work = ROOT / ".tmp/shell-soak"
    shutil.rmtree(work, ignore_errors=True)
    (work / "t").mkdir(parents=True)
    dirs = [work / "d1", work / "d2"]
    for d in dirs:
        d.mkdir()
    db = work / "history.db"
    subprocess.run(["sqlite3", args.history, f".backup {db}"], check=True)
    ready, zd = work / "ready", work / "zd"
    zd.mkdir()
    # No HISTFILE and SAVEHIST=0: file history is off.
    (zd / ".zshrc").write_text(f"""unset HISTFILE; SAVEHIST=0; HISTSIZE=10; PROMPT='%# '; RPROMPT=
bindkey -e
module_path=({ROOT}/flazsh-module $module_path)
export FLAZSH_HISTORY_ENABLED=1 FLAZSH_DIRECTORIES_ENABLED=1 FLAZSH_CTL={ROOT}/target/debug/flazsh-ctl
source {ROOT}/flazsh-module/init.zsh
(( $+builtins[flazsh] )) || print -r -- no-module >| {work}/failed
typeset -gi _SOAK_N=0
_soak_ready() {{ print -r -- $((++_SOAK_N)) >| {ready} }}
precmd_functions+=(_soak_ready)
""")
    daemon_env = {"HOME": str(work), "PATH": os.environ["PATH"], "TMPDIR": f"{work}/t/", "FLAZSH_LOCK": f"{work}/t/lock",
                  "FLAZSH_HISTORY_DB": str(db), "FLAZSH_HISTORY_MODE": "read-only", "FLAZSH_DIRENV": ""}
    daemon = subprocess.Popen([str(ROOT / "target/debug/flazsh")], env=daemon_env, stdout=subprocess.DEVNULL, stderr=open(work / "daemon.log", "w"))
    sock = work / f"t/flazsh-{os.getuid()}.sock"
    master = shell = None
    try:
        deadline = time.monotonic() + 90
        while not sock.exists():
            if time.monotonic() > deadline:
                raise RuntimeError("private daemon did not start: " + (work / "daemon.log").read_text()[-600:])
            time.sleep(0.02)
        master, slave = pty.openpty()
        env = {"HOME": str(work), "ZDOTDIR": str(zd), "PATH": os.environ["PATH"], "TERM": "xterm-256color",
               "TMPDIR": f"{work}/t/", "FLAZSH_SOCKET": str(sock)}
        shell = subprocess.Popen(["/bin/zsh", "-i"], stdin=slave, stdout=slave, stderr=slave, env=env, cwd=dirs[0], start_new_session=True)
        os.close(slave)

        def drain() -> None:
            while True:
                try:
                    data = os.read(master, 65536)
                except OSError:
                    return
                if b"\x1b[6n" in data:
                    os.write(master, b"\x1b[20;1R")

        threading.Thread(target=drain, daemon=True).start()

        def prompts() -> int:
            try:
                return int(ready.read_text().strip() or 0)
            except (FileNotFoundError, ValueError):
                return 0

        def wait_for(n: int) -> None:
            deadline = time.monotonic() + 20
            while prompts() < n:
                if time.monotonic() > deadline or shell.poll() is not None:
                    raise RuntimeError(f"stalled at prompt {prompts()}, wanted {n}")
                time.sleep(0.001)

        wait_for(1)
        if (work / "failed").exists():
            raise RuntimeError("the native module did not load: the soak would measure nothing")
        samples: list[Sample] = []
        for i in range(1, WARMUP + measured + 1):
            line = WORDS[i % len(WORDS)].encode()
            # Right arrow accepts a suggestion on odd prompts; ^U clears the line either way.
            keys = line + (b"\x1b[C" if i % 2 else b"") + b"\x15"
            if i % 10 == 0:
                keys += f"cd {dirs[(i // 10) % 2]}".encode()
            wait_for(i)
            os.write(master, keys + b"\r")
            wait_for(i + 1)
            if i >= WARMUP and (i - WARMUP) % EVERY == 0:
                samples.append(Sample(i, footprint_kb(shell.pid)))
        for s in samples:
            print(f"prompt {s.prompt:5d}  footprint {s.footprint_kb:9.1f} KB")
        slope = slope_per_1000(samples)
        print(f"slope over last {measured} prompts: {slope:+.1f} KB per 1,000 (limit {LIMIT_KB_PER_1000})")
        if slope > LIMIT_KB_PER_1000:
            print("FAIL: the shell grows with use")
            return 1
        print("PASS")
        return 0
    finally:
        if shell:
            shell.kill(); shell.wait()
        if master is not None:
            os.close(master)
        daemon.send_signal(signal.SIGTERM); daemon.wait()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
