from __future__ import annotations
import ctypes
from dataclasses import dataclass, asdict
import json
import os
from pathlib import Path
import pty
import statistics
import subprocess
import time
import sys

if sys.version_info[:3] != (3, 12, 2):
    raise SystemExit("Use the project Python 3.12.2 venv")

ROOT = Path(__file__).resolve().parents[2] / ".tmp/memory-benchmark"
ROOT.mkdir(parents=True, exist_ok=True)
HOME = Path.home()
class Usage(ctypes.Structure):
    _fields_ = [('uuid', ctypes.c_ubyte * 16)] + [(name, ctypes.c_uint64) for name in ('user', 'system', 'idle', 'interrupt', 'pageins', 'wired', 'resident', 'footprint', 'start', 'exit')]
lib = ctypes.CDLL('/usr/lib/libproc.dylib', use_errno=True)
lib.proc_pid_rusage.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]
@dataclass
class Sample:
    mode: str
    repetition: int
    resident_mib: float
    footprint_mib: float
    counts: str
    startup_ms: float

samples: list[Sample] = []
modes = ('bare', 'compiled', 'full', 'full_lean', 'full_no_nano', 'full_space')
for repetition in range(5):
    for mode in modes:
        folder = ROOT / 'zsh-memory-probes' / f'{mode}-{repetition}'
        folder.mkdir(parents=True, exist_ok=True)
        ready = folder / 'ready'
        ready.unlink(missing_ok=True)
        (folder / '.zshenv').write_text('unsetopt GLOBAL_RCS\n')
        source = '' if mode == 'bare' else ('builtin source "$HOME/.local/share/flazsh/store/current/init.zsh"\n' if mode == 'compiled' else 'builtin source "$HOME/.zshrc"\n')
        (folder / '.zshrc').write_text(source + '\nunset HISTFILE; SAVEHIST=0\n_memory_probe_ready() { print -r -- "${#functions} ${#aliases} ${#widgets} ${#parameters}" > "$ZDOTDIR/ready"; }\nprecmd_functions+=(_memory_probe_ready)\n')
        env = os.environ.copy()
        for key in ('CLAUDECODE', 'ZDOTDIR', 'MallocNanoZone', 'MallocSpaceEfficient', 'MallocLargeCache', 'FLAZSH_SOCKET'):
            env.pop(key, None)
        env.update(ZDOTDIR=str(folder), TERM='xterm-256color')
        if mode == 'full_lean':
            env.update(MallocNanoZone='0', MallocSpaceEfficient='1', MallocLargeCache='0')
        if mode == 'full_space':
            env.update(MallocSpaceEfficient='1')
        if mode == 'full_no_nano':
            env.update(MallocNanoZone='0')
        master, slave = pty.openpty()
        start = time.monotonic()
        child = subprocess.Popen(['/bin/zsh', '-di'], stdin=slave, stdout=slave, stderr=slave, env=env, cwd=ROOT, start_new_session=True)
        os.close(slave)
        try:
            while not ready.exists():
                if child.poll() is not None or time.monotonic()-start > 12:
                    raise RuntimeError(f'{mode}: no ready prompt')
                time.sleep(.01)
            startup_ms = (time.monotonic()-start)*1000
            time.sleep(.35)
            usage = Usage()
            if lib.proc_pid_rusage(child.pid, 0, ctypes.byref(usage)):
                raise OSError(ctypes.get_errno(), 'proc_pid_rusage')
            sample = Sample(mode, repetition, usage.resident/1048576, usage.footprint/1048576, ready.read_text().strip(), startup_ms)
            samples.append(sample)
            if repetition == 0:
                dump = subprocess.run(['/usr/bin/vmmap', '-summary', str(child.pid)], capture_output=True, text=True, check=True)
                (ROOT / f'zsh-memory-{mode}-vmmap.txt').write_text(dump.stdout)
        finally:
            child.terminate()
            try: child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                child.kill(); child.wait()
            os.close(master)
    print(f'completed repetition {repetition+1}', flush=True)
(ROOT / 'zsh-memory-samples.json').write_text(json.dumps([asdict(sample) for sample in samples], indent=2))
for mode in modes:
    group = [s for s in samples if s.mode == mode]
    print(mode, 'footprint MiB', round(statistics.median(s.footprint_mib for s in group), 3), 'resident MiB', round(statistics.median(s.resident_mib for s in group), 3), 'counts', group[0].counts, 'startup ms', round(statistics.median(s.startup_ms for s in group), 1))
