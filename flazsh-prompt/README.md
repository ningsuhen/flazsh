# Prompt implementation inside flazsh

The renderer and request/git types are adapted from the owner's existing
zsh-prompt-rs implementation. This is a library, with no prompt-server binary,
socket or subprocess forwarding hop. The final flazsh process owns it.

Keep the original zsh-prompt-rs colors and sparse icons exactly. ANSI colors are
owned by the terminal theme; the owner's reference palette is Solarized.
Do not redesign the prompt to compensate for a terminal palette propagation bug.
FlashTTY light/dark palette application is being verified independently.
Data gathering runs
on bounded background workers; the renderer consumes ready facts. Native libc
load/host sampling replaces sysctl/hostname processes, and libgit2 replaces git
subprocesses. Cold/slow state must never block shell editing or prompt fallback.

User-controlled path/branch text must be escaped for zsh prompt expansion and
terminal controls. Unicode truncation must preserve character boundaries. UI
width/contrast and Flashtty visual verification remain release gates.

Project roots and language labels come from bounded background marker discovery,
not directory names or command guesses. The nearest manifest wins; mixed markers
retain all detected types. A nested Git boundary stops inherited project labels.
Logical symlink paths are preserved so a project root stays within its client cwd.
`Service::project()` reads this cached metadata without probing the filesystem.

## Shared cache

The reactor owns one `cache::Service` for all shells. Rendering reads immutable
snapshots and admits work with `try_send`; it never probes disk or runs Git.
The directory cache holds at most 256 entries, coalesces concurrent refreshes,
caches negative repository results, and rejects old-generation completions.
Invalidated or failed Git state is marked stale while the previous snapshot remains
available. Watched snapshots stay fresh during silent 30-second safety refreshes;
incomplete watch coverage retains the conservative two-second fallback. Queue
saturation backs off for one second.
Native prompts read a bounded synchronous snapshot. Background results prepare
the next prompt without repainting during editing. Git freshness uses equal-width
`⚠` / `✔` text symbols without changing the segment's status colors.

## Native invalidation and idle behavior

`Service::notification()` now wakes for both worker completions and filesystem
invalidations. Continue awaiting that notification and calling `poll_completed`:
it coalesces native events for 60 ms, invalidates matching cached directories,
keeps old snapshots visibly stale, and queues a bounded worker refresh itself.
Returned directories include both stale invalidations and accepted completions.
Backend errors, rescan flags, and bounded-channel overflow invalidate all cached
directories conservatively. `Service::invalidate_all()` exposes that same path.

On macOS, notify's native FSEvents backend registers minimal recursive roots for
known Git worktrees and external linked-worktree metadata. Recursive roots are
shared across requests and overlapping worktrees; registration does not walk
the filesystem. Events under `.git/objects`, `.git/logs`, `target`, and
`node_modules` are discarded before entering the queue. There are at most 64
worktree/directory groups and 512 native roots; eviction removes unused watches.
HOME itself is never recursively watched. Negative-repository directories use
nonrecursive watches so `git init` is noticed without watching their ancestors.
NonmacOS fallback watches at most 64 directory parents from at most 4,096 index
entries plus metadata; this is explicitly incomplete coverage. Cache reads stay
marked stale when coverage is incomplete, capped, evicted or unavailable. The
two-second on-demand refresh remains a safety net, including ignored build-tree
events and negative-repository ancestor changes. No idle rescan timer runs.

`Service::system_snapshot() -> Option<SystemSnapshot>` is a memory-only accessor
for the latest host/load facts. Two Git workers share one process-wide sampler;
only a Git job samples it, at most once every two seconds. The daemon can remove
its periodic system sampler and update its stored snapshot after
`poll_completed`. Before the first job, the accessor returns `None`; retain a
bootstrap/fallback value then. Existing `workers`, lookup, poll and render
signatures remain unchanged. A watcher thread blocks when idle; debounce timeout
exists only while events await publication.
