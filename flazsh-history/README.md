# flazsh-history

One SQLite connection on the history thread; immutable search snapshots on the
compute thread. The reactor never calls database methods directly.

`History::open` preserves the histdb `commands`, `places`, and `history` schema.
Its additional tables provide client event identity and contiguous durable
watermarks. Commands remain SQLite TEXT, preserving original bytes. No live
history file was changed during implementation or tests.

`commit` persists up to 128 events / 64 KiB in one FULL/fullfsync transaction.
Only its successful result permits a DURABLE acknowledgement. Conflicting replay
fails the whole batch; matching replay cannot duplicate an occurrence. END names
its exact BEGIN. A client must retain its session token and unacknowledged events
through daemon reconnects. ACCEPTED does not permit dropping events.

The lane must flush on the first of 100 ms, 128 events, 64 KiB, or shutdown.
Publish accepted commands to the compute index only after commit. Rebuilding the
entire index belongs at startup or controlled compaction, never per keystroke.
The current library provides storage and snapshots; transport admission, lane
scheduling, client retry buffers and shutdown draining are integration work.

`search::Index::suggest` uses a prefix range and recency maximum tree: O(log N).
Search pages scan at most 8192 dictionary entries and return at most 20 rows;
an empty page with a cursor means continue. Keep an Arc to the same immutable
index throughout paging, and include its generation in requests/replies.
Byte masks prune subsequence candidates. `jump` ranks daemon-owned visit data.
The caller must reject stale editor generations and limit query sizes.

```sh
cargo test --manifest-path flazsh-history/Cargo.toml
cargo run --release --manifest-path flazsh-history/Cargo.toml --example bench_search -- /path/to/history.db
```

The benchmark opens the corpus read-only. It measures library compute latency,
not 300-client RTT, terminal rendering, wakeups, memory footprint or power-loss
durability. These remain end-to-end release gates.

Compatibility reference: larkery/zsh-histdb and the existing zsh-histdb-rs schema.
This crate's implementation is new. SQLite is bundled through pinned rusqlite;
opening a writable store rejects SQLite versions older than 3.51.3.
