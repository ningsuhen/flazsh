"""Cost and saving of flazsh-module/allocator.zsh: time to first prompt and physical
footprint, with and without the guard, in a fixture HOME that already has a store and
runtime assets (keep one with FLAZSH_TEST_KEEP=1 from the hardening_startup tests).

    python flazsh-build/benchmarks/allocator_guard.py .tmp/hardening-<name>-<pid>

Runs are interleaved (A, B, A, B...) so machine drift hits both equally. The shell is
started like the terminal most panes use: cleared environment, `/bin/zsh -l`.
"""
from __future__ import annotations
import ctypes, os, pty, statistics, subprocess, sys, time
from pathlib import Path

if sys.version_info[:3] != (3, 12, 2):
    raise SystemExit("Use the project Python 3.12.2 venv")

LINE = "[[ -o interactive && -r $HOME/.local/share/flazsh/runtime/allocator.zsh ]] && builtin source $HOME/.local/share/flazsh/runtime/allocator.zsh\n"


class Usage(ctypes.Structure):
    _fields_ = [("uuid", ctypes.c_ubyte * 16)] + [(n, ctypes.c_uint64) for n in ("user", "system", "idle", "interrupt", "pageins", "wired", "resident", "footprint", "start", "exit")]


lib = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
lib.proc_pid_rusage.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]


def once(fx: Path, guard: bool) -> tuple[float, float]:
    ready = fx / "ready"
    ready.unlink(missing_ok=True)
    home = fx / "home"
    (home / ".zshenv").write_text(LINE if guard else "")
    env = {"HOME": str(home), "TERM": "xterm-256color", "TMPDIR": str(fx), "FLAZSH_HOME": str(home / ".local/share/flazsh"),
           "FLAZSH_SOCKET": str(fx / "no-daemon.sock"), "HISTFILE": str(fx / "hist"), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin"}
    master, slave = pty.openpty()
    start = time.monotonic()
    child = subprocess.Popen(["/bin/zsh", "-l"], stdin=slave, stdout=slave, stderr=slave, env=env, cwd=home / "work", start_new_session=True)
    os.close(slave)
    try:
        while not ready.exists():
            if time.monotonic() - start > 15 or child.poll() is not None:
                raise RuntimeError("no first prompt")
            try:
                os.set_blocking(master, False); os.read(master, 65536)
            except (BlockingIOError, OSError):
                pass
            time.sleep(0.002)
        ms = (time.monotonic() - start) * 1000
        time.sleep(0.4)
        usage = Usage()
        if lib.proc_pid_rusage(child.pid, 0, ctypes.byref(usage)):
            raise OSError(ctypes.get_errno(), "proc_pid_rusage")
        return ms, usage.footprint / 1048576
    finally:
        child.kill(); child.wait(); os.close(master)


def main() -> None:
    fx = Path(sys.argv[1]).resolve()
    t = {False: [], True: []}
    f = {False: [], True: []}
    for _ in range(20):
        for guard in (False, True):
            ms, mib = once(fx, guard)
            t[guard].append(ms); f[guard].append(mib)
    for guard in (False, True):
        print("guard" if guard else "plain", "first prompt ms median", round(statistics.median(t[guard]), 1), "footprint MiB median of 5", round(statistics.median(f[guard][:5]), 3))
    print("added ms (median of paired deltas)", round(statistics.median(b - a for a, b in zip(t[False], t[True])), 1))
    print("footprint saved MiB (median of paired deltas)", round(statistics.median(a - b for a, b in zip(f[False], f[True])), 3))
    print("plain footprint samples", [round(x, 2) for x in f[False][:5]], "guard", [round(x, 2) for x in f[True][:5]])


main()
