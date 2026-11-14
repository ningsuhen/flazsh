# Persistent soak harness

```sh
cargo +1.97.1-aarch64-apple-darwin build -p flazsh-harness -j2
target/debug/flazsh-harness --socket SOCKET --daemon-pid PID
```

Defaults: 300 clients, 3,000 requests per active operation, five seconds per idle
window. Existing `--clients`, `--iters`, `--socket`, `--daemon-pid` remain; added
`--idle SECONDS` and `--context none|directory|scope`. Unknown/malformed options
fail. Run identical arguments against isolated before/after daemon builds and
retain complete output; this program never starts/stops a daemon or opens a live
history DB. Do not compare the old reconnecting burst to this persistent soak.

Phases:

1. Sample daemon metrics across an idle window with no harness clients.
2. Connect all clients with unique stable 128-bit tokens. Admission is bounded to
   32 simultaneous handshakes to respect Unix accept backlogs; all 300 established
   streams are retained together. One warmup PING per stream.
3. Sample a connected idle window. Readers await data/EOF and validate any pushes;
   no keepalive traffic or reconnect occurs. Post-idle unique-nonce PINGs use the
   same streams and all must succeed.
4. Exact `iters` PINGs, including any remainder when not divisible by clients.
   Optional fixture queries run next, retaining the same streams.
5. Sample fully initialized idle state after active/query work, then verify all
   original streams again with nonces. Memory/CPU can differ from transport-only
   idle after prompt watches/context caches have been populated.
6. Reject one oversized malicious peer, deliberately reconnect one client with
   its same token/boot identity, and verify all healthy clients. External daemon
   restart is explicitly `not_run`; its lifecycle belongs to the caller.

Every normal reply must have the expected operation, exact request ID and all
four standard prefix fields; PONG also must echo the unique nonce. Operation
field counts/generations are checked. Coalesced frames are retained individually,
never silently discarded. PROMPT_UPDATE pushes must match a known prompt request
and its original generation prefix. I/O/connection waits have ten-second bounds;
idle uses one shared deadline. Any wrong/missing/duplicate reply, unexpected push,
EOF, timeout or task failure exits nonzero. Total reply accounting is checked
independently after reconnect, including the retired connection's replies.
Unexpected replies report expected/actual operation and request IDs. With the
explicit fixture gate, ERROR bodies are retained byte-exact with escaped control
bytes, alongside request operation/client ID; otherwise message bodies are
redacted. Other response fields, including tokens, commands and suggestions,
are never dumped in errors.

## Explicit fixture queries

```sh
FLAZSH_BENCH_FIXTURE_DB=ISOLATED_FIXTURE_DB \
FLAZSH_BENCH_CWD=ISOLATED_GIT_WORKTREE \
target/debug/flazsh-harness --socket SOCKET --daemon-pid PID --context directory
```

The fixture env variable is a safety gate and must name an existing file; it does
not configure the daemon. The caller must start that daemon against its isolated
fixture DB (prefer read-only fixture mode). With no gate, only transport queries
run. `FLAZSH_BENCH_PREFIX` defaults to `git `; command/suggestion contents are never
printed. No BEGIN, END, CHPWD, history import or mutation requests are sent.

`directory` prepares one CONTEXT per connection before EDIT. `none` leaves EDIT
on the shared global index. `scope` prepares SEARCH_SCOPE for the directory,
exercising retained scoped-search state; EDIT remains global in that mode because
SEARCH_SCOPE does not prepare suggestion context. Then `iters` PROMPT_CONTEXT and
`iters` EDIT requests report independent p50/p99/max and validated counts. Separate
metric rows show context allocation, prompt, edit, and fully initialized idle.

The frontend is **one process with 300 persistent Unix sockets**, using Tokio's
current-thread runtime. It does not fork a process per client or emulate 300 zsh
heaps, ZLE painting, terminal input or 300 terminal panes. No subprocesses are
used for sampling or transport. RTT includes async write/read and validated
response reception; encoding precedes the timer. Startup/connect timings and
latencies must not be described as key-to-photon measurements.

## Native macOS metrics

Native `proc_pid_rusage(RUSAGE_INFO_V0)` uses the SDK `libproc.h` /
`sys/resource.h` ABI. CPU counters use Mach absolute-time units in Apple's XNU
implementation and are converted with `mach_timebase_info` using checked 128-bit
integer arithmetic. Reported CPU deltas are **nanoseconds**, wall time also
nanoseconds, memory is **bytes**, package-idle and interrupt wakeups are separate
**cumulative event counters**. They are not a count of all scheduler wakeups.
Native tests compare CPU units with `getrusage` and verify a missing PID fails.

Primary implementation references:

- [XNU task accounting](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/kern/task.c)
  (`task_power_info_locked`, `rm_time_mach`).
- [XNU rusage export](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/kern/bsd_kern.c)
  (`fill_task_rusage`, memory/wakeup ledger fields).
- [XNU rusage copyout](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/kern_resource.c)
  (`gather_rusage_info`, `proc_get_rusage`).

Resident size and physical footprint are distinct kernel metrics. Neither is
claimed as USS, PSS, or private memory; do not sum them. `direct_children` uses
native `proc_listpids(PROC_PPID_ONLY)` and counts only immediate children, never
an entire process tree. The represented server count is one daemon plus those
direct children, while the harness frontend remains one separate process.

Absent PID, unsupported platform, denied/failed native sampling or counter
regression/restart produce explicit missing (`available=false` or `None`), never
a fabricated zero. Native identity (UUID/start time) must agree for deltas. Raw
zero counters are reported only when returned by a successful native API; the
harness does not independently certify the hardware's accounting capability.

Tests include 300 real mock-server Unix streams: exactly 300 accepts, all still
open at multiple points through idle, all post-idle nonces valid, and zero
reconnections. Root's isolated-daemon benchmark supplies actual performance data;
the mock test asserts persistence/correctness, not daemon performance.
