# flazsh-service

Daemon-facing typed history API. `Service::start(explicit_path, Mode)` returns a
service handle and an asynchronous startup receipt. Await startup, then use
`try_request` and await its Tokio oneshot. Admission never waits; full queues return
`Error::Busy`. Ingress and query queues have 1,024 slots under one shared 8 MiB
queued-payload/envelope quota. Requests retain at most 64 KiB. No database path
default exists.

Three native workers share one process: a durable writer/dispatcher, a query lane,
and a read-only compute worker. Catalog rebuilds and context preparation never
block the writer or suggestion lane. Published generations and prepared contexts
remain available during replacement. Dropping handles drains admitted work.
`Mode::ReadOnly` never migrates or writes and supports legacy histdb databases.

- `Commit(Vec<Event>)` returns `Durable(Vec<Watermark>)` after SQLite FULL-sync
  commit. Stable session tokens and event sequences make replay a no-op;
  conflicting replay fails. `Resume` returns the contiguous committed watermark.
- Commits coalesce background refreshes. Usage comes from
  `History::suggestion_usage`; duplicate receipts never increment counts.
  `Refresh` is an asynchronous publication barrier, also useful for shadowing
  external writers. Old frozen search generations remain valid.
- `PrepareContext {token,directory}` preserves the directory-only API.
  `PrepareContextRich {token,context}` accepts `Context {directory,project_root,
  project_type,recent}`. Roots and type labels are explicit caller information;
  no filesystem/language inference runs here. `recent` is chronological and holds
  at most eight `RecentCommand {command,exit_status}` entries.
- Background context evidence uses at most 100,000 historical rows, 4,096 evidence
  entries, 1,024 explicit project labels, and 1,024 token bindings. Identical
  contexts share one Arc context and snapshot, including across inflight requests.
  At most 32 distinct preparations/scopes and 1,024 coalesced context waiters are
  admitted. Incremental prepared models have a 128-model/16 MiB LRU cap; the global
  catalog is shared independently. Token and model eviction use recent access;
  an evicted token returns explicit unknown-context rather than a global fallback.
  Refresh prepares each unique model once, then replaces all its token bindings.
  Project/type and transition frequencies shrink toward the global prior. Transitions require the
  same known host and session and chronological `(start_time,id)` adjacency;
  longer sparse sequences back off to shorter supported sequences. Outcomes never
  change command provenance from `Unknown` to `Human`.
- Explicit project labels persist only in read-write mode. Read-only contexts may
  supply labels without persisting them. Unknown directories get no type label.
  Label changes refresh contexts while reusing the global catalog. Identical
  contexts on the same catalog reuse their cached preparation.
- `ContextReady.generation` and `Suggestion.context_generation` identify a context
  revision, independently of `Suggestion.catalog_generation`. Revisions change
  when context/status or its evidence changes. `Suggest` uses literal prefixes
  and snapshots only. The caller must reject stale editor replies before painting.
- `SearchOpen` freezes an `Arc<Index>` and query; `SearchPage` advances its cursor.
  At most 32 sessions; call `SearchClose` even after exhaustion. Pages contain at
  most 20 full original commands, including chains and temporary paths. Empty
  pages with a continuation cursor still need another request.
- `Detail {history_id}` returns zero or one occurrence. `Occurrences
  {command,offset,limit}` returns at most 100 exact-command occurrences, newest
  first. Occurrences preserve command/host/directory bytes and expose ID plus
  optional session/start/duration/exit status. Times are Unix seconds. No editor
  or fzf wiring lives in this crate.
- `Visit` records milliseconds. `Jump` considers legacy history and explicit
  visits; its ranking clock uses Unix seconds.
- `RecordUtility {session,event_id,event}` persists
  `UtilityEvent::EligibleCommand` or `UtilityEvent::Episode(Feedback)` using the
  existing `flazsh-history::feedback` accounting. Stable IDs make replay a no-op;
  conflicting replay fails. `Metrics` returns that module's count-only rollup.
  Cancellation gets no success credit or negative preference label. Stored
  payloads contain IDs, generation/timing metadata and numeric counts; no command,
  prefix, output or keystroke bytes. Read-only mode rejects utility writes.

Initial startup builds one complete catalog before `Ready`. Historical sampling
and Bayesian smoothing are bounded ranking heuristics, not validated probability
estimates. Context/occurrence work can delay its own background replies; bounded
admission is not a latency SLA. Live-corpus quality and resource measurements
belong to integration validation. Service tests touch only temporary fixtures.

Run `cargo +1.97.1-aarch64-apple-darwin test --offline -j2 --manifest-path flazsh-service/Cargo.toml`.
Preserve the configured compiler gate.
