# flazsh-env

A typed asynchronous cache for `direnv export json`, embedded in the existing
daemon. Two native workers handle coordination and one supervised export at a
time. There is no extra daemon, per-prompt shell evaluation, or idle polling.

```rust,ignore
let environment = Environment::new(inherited_variables)?; // complete OsString pairs
let service = Service::start(Config::new(absolute_direnv_path))?;
let request = Request {
    cwd: absolute_cwd,
    environment,
    generation: client_generation,
    invalidation_generation: watcher_generation,
};
let reply = service.try_request(request.clone())?; // never waits or touches disk
let resolution = reply.await??;
if let Some(snapshot) = resolution.fresh_for(&latest_request) {
    // Apply snapshot.diff.changes as typed Change::Set / Change::Unset.
    // Do not evaluate generated shell text.
}
```

`Environment` validates OS environment names, rejects NULs/duplicates, and preserves
all inherited variables, including direnv state. Debug output redacts values.
The background cache key combines canonical cwd, a length-delimited SHA-256 of the
complete environment, exact environment equality, and explicit invalidation epoch.
Caller generation is echoed independently, so simultaneous generations share one
inflight export. `fresh_for` rejects another cwd, environment or generation without
I/O. Only `Outcome::Fresh` exposes an applicable snapshot; `Outcome::Stale` retains
an optional previous snapshot for identical canonical cwd/environment as diagnostic
state. A blocked/failed export never applies its partial JSON.

Cache misses run the configured absolute executable with arguments `export json`,
a cleared environment populated from the incoming snapshot, null stdin, and piped
output. Only the child's `DIRENV_WATCHES` is removed. This forces direnv to reload
and recheck authorization even when inherited inputs changed or edits share
second-resolution timestamps. `DIRENV_DIFF` remains intact for undo/reapply. The
service never runs `allow`, edits `.envrc`, or changes home configuration.

Exports parse once into unique JSON keys with string values (`Set`) or null
(`Unset`). Duplicate keys, non-string values and NULs reject the entire diff.
Control characters in values remain literal data; no `eval` or generated script
runs in the service. Raw stdout/stderr are never logged or returned as diagnostics.
Failures expose typed reasons and captured byte counts.

Admission holds at most 64 queued messages and 64 inflight waiters, with 16 queued
jobs and one active export. Incoming environments are limited to 256 KiB and 4,096
variables. LRU cache bounds are 32 entries and 8 MiB of accounted retained payload.
Stdout is capped at 256 KiB; stderr at 32 KiB. Timeout defaults to 10 seconds and is
configurable up to 60 seconds. Closing the last service handle cancels pending
receipts and terminates active owned work.

Every subprocess gets a new process group. Timeout, shutdown, output overflow and
successful completion terminate residual group members and reap the leader.
`waitid(WNOWAIT)` keeps the leader PID reserved until group cleanup, preventing
PID reuse from targeting another group. Only the created group is signaled.
Deliberately detached descendants that create a new session require external
sandboxing; ordinary descendants are covered and tested.

`Snapshot.inputs` exports `WatchInput {path, source, watch_parent, fingerprint}`.
Metadata covers ancestor `.envrc`/`.env` discovery, config files and library entries,
allow/deny state, the executable, incoming direnv state, and bounded decoded
`DIRENV_WATCHES`. The format is URL-safe base64 plus zlib plus JSON. File identities,
mode, nanosecond mtime/ctime, symlink/target metadata and bounded content hashes
protect cache reuse. Missing inputs retain their nearest existing directory for
watch registration. A cache hit currently validates these fingerprints on the
background coordinator, never on the reactor. Changes during an export reject
that result. Unrecognized/incomplete watch metadata prevents caching.

Watch decoding is bounded to 1 MiB and 1,024 paths; regular-file hashing is bounded
to 1 MiB per file and 8 MiB total. Undeclared filesystem/network/time inputs cannot
be inferred from arbitrary `.envrc` code; callers must invalidate explicitly when
such inputs change.

Root integration remains: register these paths with the shared native watcher,
bump invalidation epochs on changes, transport complete environment snapshots,
and check the latest cwd/generation before applying changes through native zsh
parameter APIs. OS-valid environment names are not automatically valid zsh
parameter names; validate the whole operation set before applying special/scalar
parameters. Never apply `Stale.previous` or evaluate direnv shell exports. This
crate does not edit daemon, protocol, C client or home hooks.

Validation uses Rust `1.97.1-aarch64-apple-darwin`, `-j2`, and the configured compiler
gate:

```
cargo +1.97.1-aarch64-apple-darwin test --offline -j2 --manifest-path flazsh-env/Cargo.toml
cargo +1.97.1-aarch64-apple-darwin clippy --offline -j2 --manifest-path flazsh-env/Cargo.toml --all-targets -- -D warnings
```

Twelve tests pass. They cover immediate full-queue admission, exact environment
keys/canonical aliases, twenty coalesced generations, generation gating, typed
unset/control values, blocked partial exports, config/allow/dependency changes,
LRU bounds, output limits/invalid JSON/duplicate keys/NULs, timeout and successful
residual-child cleanup, and shutdown/reaping. Installed-direnv tests additionally
verify blocking, test-only approval, changed inherited inputs with loaded direnv
state, and reblocking after editing. All test config/data/cache paths are under
this crate's `.tmp`; the sole `allow` invocation approves only its newly created
fixture. Installed-direnv coverage skips when the executable is unavailable.

Interoperability references, checked 2026-11-07: direnv
[export behavior](https://github.com/direnv/direnv/blob/v2.37.1/internal/cmd/cmd_export.go),
[approval and RC loading](https://github.com/direnv/direnv/blob/v2.37.1/internal/cmd/rc.go),
[watch metadata](https://github.com/direnv/direnv/blob/v2.37.1/internal/cmd/file_times.go),
and [watch encoding](https://github.com/direnv/direnv/blob/v2.37.1/gzenv/gzenv.go).
Actual installed version tested: 2.37.1.
