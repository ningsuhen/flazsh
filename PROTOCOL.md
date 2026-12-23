# flazsh wire protocol (v1)

Single source of truth for the daemon↔module wire contract. The daemon
(`flazsh/`) and the Zig module (`flazsh-module/`) both implement this. The
history/search crate (`flazsh-history/`) is driven by the
daemon through its Rust API (§Seam), not directly over the wire.

## Conventions
- Integers: ASCII decimal (leading `-` for negatives). No other encoding.
- Bytes/strings: raw bytes, length-prefixed by the field framing (UTF-8 for text).
- Timestamps: unix epoch milliseconds (i64).
- Delimiters: `\t` (0x09) inside the header and between a field's length and its
  bytes; `\n` (0x0A) terminates the header only.
- Max frame payload: 8192 bytes. Larger payloads use §Chunking.

## Frame
    <LEN>\t<REQID>\t<OP>\n<payload>
    payload = F0 F1 ... FN
    each Fi  = <flen_i>\t<bytes_i>        # flen_i = byte length of bytes_i
    LEN      = total payload bytes = Σ (digits(flen_i) + 1 + flen_i)

Receiver algorithm:
1. Read until `\n` → header. Parse LEN, REQID, OP.
2. BOUND: if LEN > 8192 the frame is invalid → close the connection. Do NOT
   allocate. (This is the "early advertised-length bound".)
3. Read exactly LEN bytes → payload.
4. Parse fields left-to-right: read ASCII digits to `\t` → flen, then flen bytes.
   Use checked arithmetic for every offset (`start+flen`, `nl+1+len`); overflow →
   close.
5. After a frame is consumed, CONTINUE with any remaining bytes in the read buffer
   — a single read may hold several coalesced frames. Loop until the buffer holds
   only a partial frame.

Invariants (regression-covered in `flazsh/tests/framing_regressions.rs`):
- I1: no unchecked `nl+1+len` / `start+flen` (u64::MAX inputs must not overflow).
- I2: an advertised LEN above the cap is rejected before allocation.
- I3: a read carrying N valid coalesced frames yields N processed frames, not an error.

## Chunking (payload > 8 KiB)
Long commands use HISTORY_CHUNK (client→daemon), with the standard prefix and:
- F4 total command bytes : usize
- F5 byte offset : usize (first part is 0; subsequent parts are contiguous)
- F6 command part : bytes (nonempty)
- F7 host : bytes
- F8 directory : bytes
- F9 started : i64 (Unix ms)

One incomplete command is retained per connection. Prefix, total and metadata
must match across parts; command plus metadata must fit the 64 KiB admission
bound. Intermediate CHUNK_ACCEPTED replies echo F0–F3, then F4 event_sequence
and F5 next byte offset. The completed command is admitted as BEGIN and receives
DURABLE only after persistence. There is no CONT operation.

Large history/search/detail responses use CHUNK (daemon→client). Each echoes
F0–F3, then F4 original response operation, F5 zero-based chunk index, F6 chunk
count, F7 bytes. Concatenating F7 reconstructs the entire encoded response frame,
including its header. Parts carry at most 4096 bytes; the total transfer is
bounded to 2 MiB. Clients match REQID and validate ordering before decoding it.

**Never silently truncate.** A record that cannot be carried whole is either
chunked, or — when the client's bounded retry buffer is exhausted — an EXPLICIT
recording gap: retain already-admitted pending events for retry and expose any
events that cannot be retained as explicit loss (OP=GAP, §GAP). Lost events may
be durably audited, never reported as recorded commands. Unacknowledged loss
remains visible and retryable; no success or cursor advance is inferred.

## Standard payload prefix (every request)
- F0 session_token   : string — STABLE per shell process (§Session token).
- F1 event_sequence  : u64 — per-session monotonic, client-assigned (0 for non-history ops).
- F2 editor_generation : u64 — bumped on each ZLE buffer change.
- F3 prompt_generation : u64 — bumped on each prompt recompute.
OP-specific fields follow F3, in the order listed below. Successful replies echo
F0–F3 unless stated otherwise. ERROR carries a single F0 diagnostic (no standard
prefix); correlate it by REQID. Unsupported operations return ERROR.

The dispatchers are `flazsh/src/{protocol,history,environment,transport,prompt}.rs`.
`SHELL_STATE` and the legacy `PROMPT` name are unsupported; prompt traffic uses
PROMPT_CONTEXT with PROMPT_RESULT/PROMPT_UPDATE. Shell variables named PROMPT are
not wire operations.

## Session token (CRITICAL)
- The client mints a stable token ONCE at shell startup (16 random bytes, hex),
  holds it in a zsh parameter (`_FLAZSH_SESSION`), and sends it as F0 in every frame.
- It is DISTINCT from the transport connection id (which resets on reconnect).
- It survives daemon restart and transport reconnect (same shell process → same token).
- A new shell process mints a new token (a new session).
- The daemon keys watermarks, retained-event replay, and `(session_token,
  event_sequence)` idempotency on this token.

## Operations
`<OP>` is the header op. Fields are listed in wire order after the F0–F3 prefix.

### HELLO (client→daemon, first frame on a connection)
- F4 protocol_version : u64 (=1)
- F5 client_caps      : string (comma-separated capability names)
- F6 shell_pid        : u64
- F7 cwd              : bytes
Reply HELLO_ACK:
- F4 daemon_boot_id   : string (unique per daemon process; restart ⇒ new id ⇒ cold caches)
- F5 server_caps      : string
- F6 history_index_generation : u64 (currently 0)

Server capabilities: `transport`; `prompt` when enabled; `suggest,search,detail,jump,completion`
when history is readable; `hist,gap-audit` when writable; `env` when enabled.

### PING (client→daemon)
- F4 nonce : bytes
Reply PONG echoes the prefix and F4 nonce.

### RESUME (client→daemon, on reconnect after a gap)
- F4 last_durable_watermark : u64 (highest watermark the client has acked)
The client then resends retained BEGIN/END frames with event_sequence >
last_durable_watermark; the daemon dedupes via (session_token, event_sequence).
Reply RESUME_ACK:
- F4 current_durable_watermark : u64
- F5 history_index_generation  : u64

### BEGIN (client→daemon, at zshaddhistory)
- F4 command   : bytes (full line, multiline preserved)
- F5 host      : bytes
- F6 directory : bytes
- F7 started   : i64 (unix ms)
Reply DURABLE after persistence (see below), or ERROR. No ACCEPTED admission
reply is emitted by the current daemon.

### END (client→daemon, at precmd entry)
- F4 begin_sequence : u64 (matches the BEGIN's event_sequence)
- F5 exit_status    : i32
- F6 finished       : i64 (unix ms)
Reply DURABLE after persistence, or ERROR (as for BEGIN).

### GAP (client→daemon, explicit recording gap)
- F4 gap_start : u64 (first event_sequence NOT recorded)
- F5 gap_end   : u64 (last event_sequence NOT recorded)
Legacy six-field GAP reports visibility only. Reply GAP_STATUS echoes F0–F3,
then F4 gap_start, F5 gap_end, F6 `0`: no durable audit, no cursor advance, no
permission to discard retained events. Malformed ranges return ERROR.

When HELLO_ACK advertises `gap-audit`, a client may explicitly acknowledge that
events were lost by sending exactly seven fields, with F1 = 0 and:
- F6 reason : `retry-buffer-overflow` or `oversized-event` (typed, no raw data).

F0 is a nonempty UTF-8 session token of at most 128 bytes. F2/F3 are u64.
F4/F5 are positive integers at most i64::MAX, with gap_start ≤ gap_end.
Numeric fields accept 1–20 ASCII decimal digits, no sign or whitespace.
New loss must start at the next contiguous accounted sequence. Drain retained
earlier records first. A range cannot overlap actual recorded events or another
audit. The range/reason stays stable across retries. An exact replay is
idempotent after a lost reply or restart; changed range/reason is rejected.

After the FULL/fullfsync transaction commits, reply GAP_RECORDED echoes F0–F3:
- F4 gap_start : u64.
- F5 gap_end : u64.
- F6 reason : the exact typed reason.
- F7 accounted_watermark : u64 (recorded events OR explicitly audited loss).
- F8 status : `lost-range-recorded`.

This is a durable audit of loss, **not durability of the lost commands**. It
creates no history/event/command rows for the lost range. No ordinary DURABLE
reply is sent for GAP. A client matches session/range/reason before accepting
the receipt, keeps a visible loss notice, and may then resume recording after
the accounted cursor. Events inside an audited range are rejected. END cannot
target a BEGIN that was lost; discard/audit any unmatched outcome separately.

Read-only/unavailable service, validation/admission/conflict/storage failures
with a usable range return GAP_STATUS with F6 = `0`; malformed ranges return
ERROR. Neither response advances any watermark. Clients keep unresolved loss
and retry after retained earlier events have drained or storage recovers.

### DURABLE (daemon→client push, after a FULL/fullfsync commit)
- F4 session_token    : string
- F5 durable_watermark : u64 (highest contiguous accounted event_sequence)
Actual events are durable; an earlier explicitly acknowledged GAP_RECORDED may
account for lost ranges. The client discards retained actual events through the
watermark. A watermark must never be presented as proof lost commands exist.
RESUME_ACK uses this same accounted cursor, including durable loss audits.

### PROMPT_CONTEXT (client→daemon, at precmd)
- F4 cwd            : bytes
- F5 COLUMNS        : u64
- F6 exit_status    : i32
- F7 duration_ms    : u64
- F8 jobs           : u64
- F9 env_generation : u64
- F10 virtual_env : text (optional; empty by default)
- F11 mode : text (optional; `sync` suppresses asynchronous follow-up)
Reply PROMPT_RESULT:
- F4 prompt_generation : u64
- F5 prompt_text      : bytes (rendered; %/terminal-escaped; NEVER eval'd by the client)
- F6 stale            : u8 (1 = served from cache while revalidating)
- F7 right_prompt_text : bytes (escaped, never evaluated)
- F8 project_root : bytes (empty if unknown)
- F9 project_kind : text (empty if unknown)
The module always sends `sync` (F11) and waits at most 50 ms for PROMPT_RESULT, then prints a
plain fallback. A later PROMPT_RESULT of the same generation repaints once, only while BUFFER is
empty. A `sync` request gets no PROMPT_UPDATE; for a directory with no git state yet, a shell's
first PROMPT_RESULT there waits for the first git job, at most 30 ms, and its later ones do not
wait. Without `sync` the daemon may push PROMPT_UPDATE (same fields) when a git refresh lands and
prompt_generation still matches; the module ignores it.

Failure hints (`FLAZSH_HINTS=show`; off by default, and then every PROMPT_RESULT stays at
ten fields). When the command that just failed gets a hint, PROMPT_RESULT appends:
- F10 hint_id : u64 (0 = nothing to apply, or a text-only hint)
- F11 hint_fix : bytes (the candidate on show, at most 512 bytes, no control bytes; empty when F10 is 0)
- F12 hint_index : u64 (1-based; 0 when F10 is 0)
- F13 hint_count : u64
The **row** (`help: <message>   Ctrl+Space apply | 1/3   <label>`, zsh prompt escapes) is
the first line of F5 prompt_text. No row, no F10-F13: the prompt is unchanged. A hint is
offered only for a fresh failure (a BEGIN with its END, then this prompt); an empty Enter
repeats `$?` with no BEGIN and gets none. The daemon waits a few milliseconds for the hint;
past that there is no row, and none is added later.

### HINT_NEXT (client→daemon, Ctrl+Space on a fix already in the buffer)
- F4 hint_id : u64 (F10 of the PROMPT_RESULT)
Reply HINT_RESULT: echo F0-F3, then
- F4 hint_id : u64 (0 = unknown or stale id; nothing else matters)
- F5 hint_index : u64 (1-based; 0 = wrapped past the last candidate: the user's own text)
- F6 hint_count : u64
- F7 hint_fix : bytes (the next candidate; after a wrap, candidate 1, armed for the next press)
- F8 prompt_text : bytes (the prompt re-rendered with the row's new `i/n`; a wrap shows candidate 1 as 1/n)
The daemon keeps the last PROMPT_CONTEXT of a connection while a hint is live, to re-render.
No PROMPT_UPDATE is sent. The outcome needs no client message: the daemon infers it from
the session's next BEGIN (text equals a candidate: applied unedited) and END (exit status).

### CONTEXT (client→daemon, at the first edit of a prompt, non-blocking)
- F4 cwd        : bytes
- F5 recent_n   : u64, 0..8 (optional; a 5-field frame means no recent commands)
- F6.. recent   : `recent_n` pairs of `command : bytes`, `exit_status : i32`
Binds this session's suggestion context. Reply CONTEXT_READY: F4 context_generation.
Identical contexts share one prepared overlay. A catalog refresh leaves bound overlays
untouched; the next CONTEXT re-prepares against the new catalog.

### EDIT (client→daemon, at zle-line-pre-redraw, non-blocking)
- F4 buffer : bytes (current line)
- F5 cursor : u64
- F6 cwd    : bytes (context comes from CONTEXT)
Cursor is measured in Unicode characters; mid-line edits return no suggestion.
EDIT never waits for CONTEXT_READY and never fails for context state: an unbound,
pending or evicted context is answered from the global catalog with
`context_generation` 0. Reply EDIT_RESULT:
- F4 editor_generation : u64 (echo of F2)
- F5 suggestion         : bytes (ghost text after the buffer; empty = none)
- F6 highlight_spans    : bytes (empty unless the daemon runs with FLAZSH_HIGHLIGHT=1, default off).
  One `start end style` line per span: character offsets (end exclusive), style one of
  command, option, string, variable, comment, operator, redirect, error. Spans never overlap.
  No spans for a line over 4096 bytes, invalid UTF-8 or nesting past 16. Non-empty spans tell
  the module to apply them and retire the in-shell highlighter.
- F7 alias_tip          : bytes (reserved, empty)
- F8 candidate_id       : u64 (0 = none)
- F9 catalog_generation : u64
- F10 context_generation: u64 (0 = global answer)
- F11 policy_version    : u64
Clients drop a reply whose token, editor generation, prompt generation, buffer or
cursor no longer match the live line.
While a failure hint is live for this prompt generation and the buffer is empty or a strict
prefix of its fix, F5 is the rest of the fix (the fix outranks history), with candidate_id 0
(nothing to credit) and a non-zero context_generation (0 would make the client resend
CONTEXT). Typed text that diverges from the fix gets the ordinary suggestion.

### EDIT_CANCEL (client→daemon)
F0–F3 only (F2 editor_generation, F3 prompt_generation). Drops queued or running
optional suggestions for generations up to that pair. No reply.

### PROMPT_CANCEL (client→daemon)
F0–F3 only. Cancels queued prompt work up to prompt_generation F3. No reply.

### STATS (client→daemon)
F0–F3 only. Reply STATS_RESULT echoes F0–F3, then `name=value` decimal fields:
queries_started, queries_cancelled, contexts_started, contexts_cancelled,
edits_global_fallback, context_preps, context_prep_us, context_prep_max_us,
refreshes, refresh_us, refresh_max_us, queued, then git, `sessions`, `env_cache_entries`
(cached direnv exports), `context_models` (live suggestion models; idle ones are dropped
after 10 minutes), `sqlite_connections`, `footprint_kb`, then `boot_ms` (the boot's Unix
millisecond timestamp, present once the daemon has booted) and up to five
`git_top_worktree_N=<jobs> jobs <seconds>s <path>` lines, busiest first, for the worktrees
with the most git jobs (not decimal; skip them when parsing `name=value` pairs). The daemon
logs the counter fields (no `boot_ms`, no worktree lines) every 5 minutes at INFO when any
counter moved; `flazsh-ctl metrics` prints METRICS and STATS.

### SEARCH_SCOPE (client→daemon)
- F4 kind : `global`, `directory`, or `session`
- F5 value : directory bytes or stable session token
Reply SCOPE_READY: F4 scope_token : u64; F5 index_generation : u64.
Global scope does not require preparation: use scope_token 0 in SEARCH.

### SEARCH (client→daemon, Ctrl+R)
- F4 query : bytes
- F5 scope_token : u64 (0 = global)
- F6 limit : usize (default 20, clamped to 1–20)
Opens a stable search snapshot. Reply SEARCH_RESULT:
- F4 snapshot_generation : u64
- F5 next_token : u64 (search token if more pages exist; 0 otherwise)
- F6 row_count : usize
- F7 search_token : u64 (remains valid after the final page)
- F8 onward : row_count separate byte-exact command fields

### SEARCH_PAGE / SEARCH_PREVIOUS (client→daemon)
- F4 search_token : u64
- F5 limit : usize (default 20, clamped to 1–20)
Fetch the next/previous page; reply SEARCH_RESULT as above.

### CANCEL (client→daemon)
- F4 search_token : u64
Closes that search snapshot; replies OK. Disconnect also releases owned searches.

### OCCURRENCES / DETAIL (client→daemon)
OCCURRENCES fields: F4 command bytes, F5 offset : usize, F6 limit : usize (1–20).
DETAIL fields: F4 history_id : i64.
Reply DETAIL_RESULT: F4 row_count, followed by eight fields per row:
`history_id, started, exit_status, duration, legacy_session, host, directory, command`.
Optional numeric values are empty when absent; duration is in seconds. Commands
and paths remain exact bytes. Empty results have row_count 0.

### UTILITY_ELIGIBLE / UTILITY_EPISODE (client→daemon, local counts)
Both require the standard F0–F3 prefix: F0 is a nonempty UTF-8 session token
(at most 128 bytes), F1 must be 0, and F2/F3 are unsigned editor/prompt
generations. Utility event IDs have their own per-session namespace, independent
of BEGIN/END sequences. Neither request admits raw commands, prefixes, output,
or keystroke bytes. Field counts are exact; extra fields are rejected.

UTILITY_ELIGIBLE has exactly five fields:
- F4 event_id : positive integer, at most i64::MAX; stable across retries.

Record one eligible command even if no suggestion was shown, so abstention
does not inflate the useful-accept denominator.

UTILITY_EPISODE has exactly eighteen fields:
- F4 event_id : positive integer, at most i64::MAX; stable across retries.
- F5 episode_id : positive integer, at most i64::MAX; identifies one painted episode.
- F6 candidate_id : positive i64, from EDIT_RESULT.
- F7 policy_version : u64, from EDIT_RESULT.
- F8 catalog_generation : u64, from EDIT_RESULT.
- F9 context_generation : u64, from EDIT_RESULT.
- F10 prefix_chars : u32.
- F11 candidate_chars : u32; strictly greater than prefix_chars.
- F12 shown_at_ms : nonnegative i64 unix milliseconds; paint time.
- F13 accepted_chars : u32; at most candidate_chars minus prefix_chars.
- F14 retained_chars : u32; at most accepted_chars.
- F15 accept_actions : u32; zero iff accepted_chars is zero. Repeated correction
  and acceptance can exceed the number of distinct accepted characters.
- F16 correction_actions : u32; corrections attributable to accepted text;
  must be zero if accepted_chars is zero.
- F17 executed_begin_sequence : positive integer at most i64::MAX, or an empty
  field for a cancelled editor. Cancellation requires retained_chars = 0.

Utility numeric fields accept ASCII decimal digits only (1–20 bytes), with
checked conversion to the declared integer type. No signs or whitespace.
Counts measure characters, not bytes. The daemon computes estimated_saved_keys
as retained_chars minus accept_actions minus correction_actions for an executed
episode, or zero for cancellation. Negative estimates are retained. There is
no client-supplied saved-keys field. Only executed episodes with retained text
count as useful accepts; cancellation is not a dislike label.

Reply UTILITY_RECORDED echoes F0–F3 and F4 event_id after persistence. The client
retains the exact event until this acknowledgement and replays it after a lost
reply or reconnect. Replaying an identical (session_token, event_id, payload)
is idempotent, including after daemon restart; a conflicting payload returns
ERROR. Read-only service, admission, validation, and storage failures return
ERROR without an acknowledgement. Utility acknowledgements never advance the
history durable watermark.

### METRICS (client→daemon, local counts)
Reply METRICS_RESULT echoes F0–F3, then decimal aggregate counters:
- F4 eligible_commands : u64.
- F5 shown_episodes : u64.
- F6 useful_executed_accepts : u64.
- F7 estimated_saved_keys : i64; character estimate, not physical key measurement.
- F8 correction_actions : u64.
- F9 cancelled_episodes : u64.

### CHPWD (client→daemon, on cd)
- F4 directory : bytes
Updates session/environment context; replies OK. Does not record frecency.

### STATUS (client→daemon, per-pane state for status bars)
- F4 cwd : bytes (optional; absolute, NUL-free, UTF-8, at most 4096 bytes — else ERROR; empty or absent means the session's cwd)
- F5 shell_pid : u32 (optional; the pane's shell, tmux `#{pane_pid}`. Jobs and exit status come from that shell's newest session; without it, or for an unknown pid, they read 0/empty)
Requires the STATUS lane to be enabled (`FLAZSH_STATUS=on`; off by default, and then
STATUS returns ERROR). A pure cache read: it never schedules a git job, so a status bar
polling it adds no work to the daemon. Reply STATUS_RESULT echoes F0–F3, then:
- F4 cwd : bytes
- F5 branch : bytes (empty when not a git repository)
- F6 staged : u32
- F7 unstaged : u32
- F8 untracked : u32
- F9 ahead : u32
- F10 behind : u32
- F11 stashes : u32
- F12 stale : u8 (1 = no cached snapshot, or the snapshot is stale)
- F13 project_root : bytes (empty if unknown)
- F14 project_kind : text (empty if unknown)
- F15 jobs : u64 (background jobs from the session's last PROMPT_CONTEXT; 0 when none)
- F16 exit_status : i32 (from the session's last PROMPT_CONTEXT; empty when none)
`flazsh-ctl status-line [dir [shell-pid]]` renders this as a compact tmux status-bar line, so a
status bar reads the daemon's cached state over the existing socket instead of forking
`git status` per pane per refresh.

### VISIT (client→daemon, optional directory tracking)
- F4 directory : absolute path bytes, nonempty, NUL-free, at most 4096 bytes
- F5 timestamp_ms : nonnegative Unix epoch milliseconds
Requires writable history (`hist` capability); replies OK after recording.
Native clients send on startup and actual directory transitions, never per prompt.
This optional observation is bounded and may be dropped under backpressure.

### JUMP (client→daemon)
- F4 query : bytes (ordered subsequence)
- F5 now : Unix epoch seconds
Reply JUMP_RESULT:
- F4 directory : exact destination bytes; empty means no match
Returns the highest frecency match, with stable last-visit/path tie breaks.
The CLI writes the destination followed by NUL; shell adapters use quoted builtin cd.

### COMPLETION (client→daemon, explicit completion key; never on the prompt or keystroke path)
- F4 prefix : bytes (the buffer up to the cursor; 0..512 bytes, valid UTF-8 and NUL-free; empty returns none)
- F5 limit  : u64 (1..16; larger values are clamped to 16, 0 returns none)
Reply COMPLETION_RESULT:
- F4 count      : u64
- F5.. candidate : `count` history commands that start with the prefix and are longer than it, best first
Ranking and eligibility are the ghost-text policy (displayable, typo-free, one-off commands
need a longer prefix) but with no confidence gate: a close race returns both. The prefix is
matched byte for byte against the global catalog (no per-session context).
No candidates is `count` 0, not an error. Requires the `completion` capability. The shell
side is opt-in (`FLAZSH_COMPLETION_ENABLED=1`, default off): `flazsh-ctl complete <prefix>`
prints the candidates NUL-terminated.

### RECENT (client→daemon, Up/Down key; never on the keystroke path)
- F4 prefix : bytes (0..512 bytes, NUL-free; raw bytes, so a truncated multi-byte prefix matches; empty means every command)
- F5 limit  : u64 (clamped to 32)
Reply COMPLETION_RESULT (same shape as COMPLETION): history commands that start with the prefix and
are longer than it, most recently run in any session first. Displayable commands only; no score,
typo or one-off filter. Requires the `completion` capability. The shell side is opt-in
(`FLAZSH_GLOBAL_UPDOWN=1`, default off): Up/Down call `flazsh-ctl recent <prefix>` once per walk.

### ENV_BEGIN / ENV_PART / ENV_RESOLVE (client→daemon)
Environment transactions carry typed data, never executable shell text.

ENV_BEGIN: F4 absolute cwd bytes (at most 4096), F5 invalidation epoch : u64,
F6 total input bytes : usize (at most 256 KiB). Reply ENV_STATUS `building`.
ENV_PART: F4 contiguous byte offset, F5 part bytes (at most 6 KiB).
Input is alternating name/value netstrings (`<length>:<bytes>,`), at most 4096
pairs. Each part replies ENV_STATUS `building`.
ENV_RESOLVE: F4 output byte offset (initially 0). Starts resolution once input
is complete; replies ENV_STATUS `pending` while work runs. An unsolicited
ENV_STATUS `ready` or `failed` notifies completion; clients fetch ready output
with ENV_RESOLVE, rather than polling on an idle timer.

ENV_STATUS echoes the prefix, then F4 status: `building`, `pending`, `ready`,
`failed`, `disabled`, `oversized`, `invalid`, `stale`, `busy`, `missing`, or
`incomplete`.

### ENV_DIFF (daemon→client, reply to ENV_RESOLVE)
- F4 status : `fresh`
- F5 cwd : bytes
- F6 invalidation epoch : u64
- F7 total output bytes : usize (at most 256 KiB)
- F8 byte offset : usize
- F9 part bytes (at most 3 KiB)
Output records are netstrings `(set,name,value)` or `(unset,name)`. Fetch all
parts before applying; recheck cwd, generation and epoch at the safe point.
The daemon uses `direnv export json`; allow checks remain enforced. No output
is evaluated as shell code. Transactions expire after 30 seconds; at most 16
are active. A completed final part releases its transaction.

## Backpressure
- One outstanding + one replaceable latest EDIT per shell.
- One coalesced pending PROMPT_UPDATE per shell.
- History events (BEGIN/END) on a reserved queue, never replaced.
- Queues bounded in bytes; overloaded clients stop being read (they retain history,
  drop optional queries).

## flazsh-history seam (daemon → history/search crate)
The daemon does NOT touch SQLite directly. It calls the flazsh-history API
(signatures as implemented in `flazsh-history/src`):
- `History::open(path) -> Result<History>` / `open_readonly(path)`
- `commit(&mut self, events: &[Event]) -> Result<Vec<Watermark>>` — batch Begin/End
  events; returns per-session watermarks AFTER a durable FULL/fullfsync commit.
  The daemon emits DURABLE pushes from these watermarks.
- `watermark(&self, session: &str) -> Result<u64>`
- `record_gap(&mut self, gap: &RecordingGap) -> Result<GapReceipt>` — FULL/fullfsync
  audit into `flazsh_gaps`, no synthetic event/history rows. Typed reasons are
  `RetryBufferOverflow` and `OversizedEvent`. Returns the audited range plus the
  contiguous accounted cursor; never send an ordinary DURABLE for this operation.
- `commands(&self) -> Result<Vec<Command>>` — feeds the search index.
- `visit(&self, directory: &[u8], timestamp: i64) -> Result<()>` /
  `directories(&self) -> Result<Vec<search::Directory>>` — frecency for JUMP.
- `Event { session: String, sequence: u64,
    kind: Begin { command, host, directory: Vec<u8>, started: i64 }
         | End { begin_sequence: u64, exit_status: i32, finished: i64 } }`
- `search::Index::new(generation, commands)`; `suggest(&self, prefix) -> Option<Arc<[u8]>>`
  (O(log N)); `search(&self, query, Cursor, limit) -> Page` (bounded 8192 scan,
  ≤20 rows, frozen Arc); `search::jump`.
Path dependency: `flazsh-history = { path = "../flazsh-history" }`.
Workspace rusqlite pinned to `0.41.1` (bundled; SQLite 3.54.1 actual, ≥3.51.3
WAL-reset floor; avoids link conflicts).

## Caching
Caches live in the daemon's memory, so a restart starts cold. Replies carry the request's
generations, and a client drops one that no longer matches the live line.
