from dataclasses import dataclass
from pathlib import Path
import re
import statistics
import subprocess
import sys
import time

@dataclass(frozen=True)
class Sample:
    latency_ms: float
    rss_bytes: int

if sys.version_info[:3] != (3, 12, 2):
    raise SystemExit('Run in the project Python 3.12.2 venv')
root = Path(__file__).resolve().parents[2]
fixture = root / '.tmp/compiler-benchmark'
fixture.mkdir(exist_ok=True)
config = fixture / 'input.zsh'
body = '; '.join(f'local value{i}=fixture-value-{i}' for i in range(40))
config.write_text('\n'.join(f'fixture_{i}() {{ {body}; print -r -- fixture-{i}; }}' for i in range(1000)))
compiler = root / 'target/debug/flazsh-build'
subprocess.run([str(compiler), str(config), str(fixture / 'store')], check=True, capture_output=True)

def measure(path: Path) -> Sample:
    start = time.perf_counter()
    result = subprocess.run(['/usr/bin/time', '-l', '/bin/zsh', '-dfi', '-c', 'source "$1" || exit 1; fixture_0 >/dev/null; fixture_999 >/dev/null', 'benchmark', str(path)], capture_output=True, text=True, check=True)
    elapsed = (time.perf_counter() - start) * 1000
    match = re.search(r'(\d+)\s+maximum resident set size', result.stderr)
    assert match
    return Sample(elapsed, int(match[1]))

for label, path in [('source', config), ('compiled', fixture / 'store/current/init.zsh')]:
    measure(path)
    samples = [measure(path) for _ in range(30)]
    print(f'{label}: n=30 latency_median_ms={statistics.median(s.latency_ms for s in samples):.3f} rss_median_bytes={statistics.median(s.rss_bytes for s in samples):.0f}')
print(f'fixture_source_bytes={config.stat().st_size}')
print(f'digest_bytes={(fixture / "store/current/functions.zwc").stat().st_size}')
