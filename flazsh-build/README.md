# flazsh-build

Opt-in AOT configuration compiler for stock `/bin/zsh`. It does not install or
rewrite `.zshrc`, connect to a daemon, or edit home configuration.

```sh
cargo +1.97.1-aarch64-apple-darwin test --manifest-path flazsh-build/Cargo.toml -j2
cargo +1.97.1-aarch64-apple-darwin build -p flazsh-build -j2
target/debug/flazsh-build TRUSTED_ZSHRC STORE_DIRECTORY
```

Source `STORE_DIRECTORY/current/init.zsh` **at top level in a fresh interactive
zsh** to review the result. The input executes once in a separate `zsh -dfi`
process with closed stdin. This isolates shell state, not filesystem/network
effects: only compile trusted config. It is not a security sandbox. `/etc/zshenv`
still runs because zsh always reads it. Capture is not a login shell or a PTY;
TTY-dependent setup requires an explicit runtime adapter.

Declare ordinary static configuration globals in the trusted input:

```zsh
typeset -ga FLAZSH_BUILD_GLOBALS=(MY_CONFIG precmd_functions)
typeset -gA MY_CONFIG=(greeting 'hello world')
typeset -ga precmd_functions=(my_prompt)
my_prompt() { print -r -- "$MY_CONFIG[greeting]"; }
```

New or changed ordinary globals must be declared; removed inherited ordinary
globals are rejected. All unsupported names are
reported together and publication fails. Declaration is an author contract that
the value is static. Arrays, associative arrays, integer/export attributes and
scalars retain their native `typeset -p` declarations. Readonly values and
names containing `session`, `pid`, or `fd` identifier tokens are rejected. Special parameters are
denied except the deliberate configuration allowlist below. A literal capture
process PID anywhere in serialized configuration is also rejected; `$$` inside
a function body remains a live expression. These checks cannot prove arbitrary
code is free of encoded process identity: runtime resources require an adapter.

Captured state:

- Loaded functions in one `zcompile -M -c` digest; uncalled functions stay lazy.
  Native absolute-path autoload bindings select that digest without adding it to
  global `fpath`. An explicit `unfunction`/autoload reload therefore reaches the
  original disk provider, including reloads inside other captured functions.
  Digest member names containing `/`, or equal to `.`/`..`, fail capture rather
  than silently changing the function basename.
  Preexisting autoload stubs retain their body/flags and original disk lookup.
  Serialized definitions are reparsed in a clean child before compilation:
  compiling retained real-plugin private programs directly crashes stock zsh.
- Normal/global/suffix aliases, mutable options, `fpath`, zstyles, user widgets,
  keymap bindings and links. Protected `.safe`, `menuselect` and `listscroll`
  keymaps are reused, with completion modules loaded before binding restoration.
- Changed static native config: `path`/`PATH`, `cdpath`/`CDPATH`,
  `PROMPT`/`prompt`/`PS1`, `PS2`–`PS4`, `RPROMPT`/`RPS1`, `RPS2`, `SPROMPT`,
  `HISTCHARS`, `WORDCHARS`. Tied arrays serialize once and restore both halves.
  Unchanged inherited values remain owned by the loading shell.
- Explicitly declared ordinary globals, including plugin config and hook arrays.
- Allowlisted standard zsh modules, loaded before globals and widget restoration.
  Unsupported modules fail capture with a name-only diagnostic.

Invocation, privilege, job-control and startup-file options belong to the
loading shell. PID/FD/session state, traps installed by `trap`, open descriptors,
background workers, terminal state, current directory, umask,
ZLE hook registrations outside widgets/keymaps, and arbitrary side effects are
not replayed. A runtime initializer must recreate these before affected hooks
run. Function tracing attributes and exhaustive plugin parity are not yet
validated. No tree-shaking or compinit-dump optimization is claimed; existing
completion function/parameter state can be captured under the same rules.

Runtime-init adapters and actual-config acceptance remain prerequisites for
live migration. A successful fixture test is not evidence of full `.zshrc`
parity. Build against the same zsh binary/architecture used for loading, and
rebuild after zsh upgrades or a dependency/config change. Deferred autoload
dependencies remain external, so a generation is not a hermetic plugin bundle.

Every capture writes a private staging directory. The SHA-256 identity includes
length-delimited function source, deferred stubs, globals, shell state, options
standard modules, runtime-required names and zsh version. Publication moves the completed generation into
`generations/HASH`, seals its files read-only, then atomically renames a relative
`current` symlink. Existing digest files are never opened for writing or replaced;
prior generations remain available to shells mapping them. Concurrent identical
builds reuse the same generation. Files and publication directories are synced;
there is no generation deletion/garbage collection command.

A variable whose name looks like it holds a secret (`*_KEY`, `*_TOKEN`,
`*SECRET*`, `*PASSWORD`, `*_URL` and the like) is never written to a generation,
even when declared static; the build warns with the names. Export secrets at
shell start, for example from `.zshenv`. A variable inherited from the
environment and left unchanged by the rc is not written either.

Stores contain executable private configuration; the store is made owner-only. Build
stdout only reports the generation path; arbitrary startup output is suppressed
to avoid printing secrets. Failure diagnostics expose parameter names, not values.

The reproducible synthetic benchmark uses 1,000 functions, 40 local assignments
each, invoking the first and last functions after loading. It measures 30 fresh
shells via macOS `/usr/bin/time -l`:

```sh
.venv/bin/python flazsh-build/benchmarks/fixture.py
```

One local run: source median 35.864 ms / 5,914,624 bytes maximum RSS; compiled
median 9.430 ms / 3,604,480 bytes. Source 1,302,779 bytes; digest 5,032,096 bytes.
Latency includes process launch and `time` overhead; these are synthetic results,
not real configuration or 300-shell memory measurements.

## Owner profile and runtime contract

`profile.zsh` is an opt-in trusted wrapper for the owner's existing config. It
requires `CLAUDECODE` unset. It inventories
typed ordinary globals automatically; inherited unchanged environment remains
live. Static ordinary globals, aliases and unknown functions are retained.
Explicit process/session/FD identities, scratch result variables and known
transient editor state are named in `runtime-required.txt`, never serialized.
Unknown readonly config fails closed; `sysexits` is supplied by the restored
standard system module. Conflicting static/runtime declarations fail closed.

Only designated legacy entries are removed from hook arrays: histdb writers,
old prompt provider, zsh-z, direnv and autosuggestion startup. Unknown hooks,
completion, highlighting, abbreviation, vi and Ctrl+T bindings remain. Their
functions remain available; this does not guess which functions are unused.

The caller must source its runtime initializer **after generated init and before
the first prompt/ZLE cycle**. It must attach the native prompt/history/directory/
suggestion provider, install its hooks/widgets, initialize `GPG_TTY=$TTY`, and
reset `_ZSH_HIGHLIGHT_PRIOR_BUFFER`/`_ZSH_HIGHLIGHT_PRIOR_CURSOR` for that terminal.
Legacy `HISTDB_FD`, `HISTDB_INODE`, `HISTDB_SESSION`, `_HISTDB_RS_PENDING`,
`_HISTDB_RS_START_TIME`, `_ZSH_PROMPT_CMD_START`, `_ZSH_PROMPT_RS` and
`ZSH_AUTOSUGGEST_COMPLETIONS_PTY_NAME` must stay inactive or be freshly recreated
by their actual provider; never copy a build-time value.`REPLY`/`reply` remain owned by runtime calls. Existing autocomplete startup hooks
remain responsible for their fresh ZLE FD/PTY callbacks when first activated.

No live home edit or pane action is performed by the real-profile verifier:

```sh
.venv/bin/python flazsh-build/benchmarks/real_profile.py
```

It uses scratch caches and ZDOTDIR, denies home writes except its private scratch
directory, denies ssh-agent/ssh-add execution, and never sends a history write.
It loads source and generated init in separate fresh PTYs and compares only
structural state; reports expose names/counts, never private config values.
One local run matched all aliases, styles, widgets, keymaps, options and function
names (279 aliases, 417 widgets, 414 functions). Comparable 30-shell batches:
actual config source median 88.464 ms / 6,651,904 bytes maximum RSS; compiled
20.338 ms / 4,964,352 bytes; digest 573,296 bytes. Measurements include process and
home-sandbox overhead. They do not validate interactive completion execution,
native runtime attachment, 300 simultaneous shells, or full unknown-function
behavior. Deferred autoload/cache dependencies must remain available.

## Explicit dependency contract (opt in)

For a trusted input `config.zsh`, create `config.zsh.dependencies` beside it.
Each nonempty line is one absolute UTF-8 file or directory path without `..`; spaces are literal,
with no quoting, comments or expansion. The input and sidecar are included
implicitly. Directory roots include all descendants and symlink targets, even
outside the root. Missing declared paths are recorded as sentinels: their later
appearance invalidates the snapshot. Unreadable paths, unsupported file types,
symlink cycles and store overlap fail closed. Do not declare all of home or a
parent containing the output store.

This is an author-reviewed completeness contract, like `FLAZSH_BUILD_GLOBALS`.
Declare every source/config/data input, conditional include, plugin tree, runtime
adapter and local versioned environment input that can affect the result. The
builder does not infer hidden reads, network/process results or environment
changes; `SOURCE_TRACE` is not an exhaustive dependency oracle. Build-time side
effects still require isolation before any unattended rebuild service is enabled.

Every captured `fpath` entry must be absolute, contain no `..`, and be covered by a declared root,
along with its adjacent `.zwc` candidate. Declaring the containing directory
covers both; declaring only the function directory does not cover its adjacent
`directory.zwc`. This includes missing candidates and earlier lookup roots, so
new autoload winners invalidate without trying to reproduce zsh's resolver.
Existing lazy autoload definitions and native disk lookup remain unchanged.
External autoload inputs are monitored inputs, **not frozen generation contents**.

The bounded native snapshot records ordered roots, logical/resolved paths,
symlink targets, directory entries, file modes and file contents. Limits are 256
roots (including the two implicit paths), 50,000 visited entries, 64 recursive
levels and 128 MiB of serialized snapshot data; limits fail rather than truncate.
The sidecar/private manifest is limited to 1 MiB. Snapshot order is deterministic;
mtime-only changes do not invalidate. The snapshot is checked before/after
capture and again before changing `current`. A detected change leaves `current`
intact. These checks do not provide an atomic filesystem transaction or detect
an input changed and restored entirely between observations.

Contracted generations include a private `dependencies.manifest`, ordered NUL
encoded `fpath.inputs`, and a dependency identity in their generation hash.
Compiler/capture policy and target architecture also participate in that hash.
A dependency edit therefore changes generation identity even if shell state is
unchanged. Check a trusted generation without executing shell config:

```sh
target/debug/flazsh-build verify STORE_DIRECTORY/current
```

Success reports only that declared filesystem inputs currently match. Failure
has nonzero status and no dependency paths/values in diagnostics. Treat the
manifest/store as trusted private executable configuration; this command is not
an ownership, ABI/runtime compatibility or safe-loader check. It hashes inputs
on the caller's worker, so it must not run in prompt/ZLE or each shell startup.

Without the sidecar the existing two-argument build/load behavior remains;
`verify` rejects such generations. Removing the sidecar opts future builds out.
Existing generations stay loadable after dependency changes.

## Generating the sidecar

`flazsh-build deps TRUSTED_ZSHRC` runs the input once in a disposable `zsh -dfi`
with `SOURCE_TRACE` and prints each sourced file and `fpath` directory that
exists, one per line (redirect to `CONFIG.dependencies`). It is a starting point:
review it and add data, plugin trees and conditional includes it cannot see.

## Automatic refresh and autoload promotion

```sh
target/debug/flazsh-build refresh TRUSTED_ZSHRC STORE_DIRECTORY
target/debug/flazsh-build agent-plist TRUSTED_ZSHRC STORE_DIRECTORY > agent.plist
```

`refresh` is a one-shot, idempotent trigger target. Under a store lock it runs
`verify` on `current`; unchanged inputs print `unchanged <generation>`, otherwise
it builds and prints `promoted <generation>`: a new sealed generation, then the
atomic `current` switch. Old generations are never modified or deleted, so live
shells keep their mapped files. A concurrent refresh exits 75 without building.
A dependency sidecar is required. Compiler upgrades are not detected by
`verify`; run a plain build after upgrading `flazsh-build`.

`agent-plist` only prints a launchd definition (nothing is installed or loaded;
it pins `PATH` and, if found on it, `FLAZSH_DIRENV`):
`WatchPaths` for every contract root plus a 15-minute `StartInterval`. launchd
watches a directory's direct entries, not its tree, so the interval backstops deep
edits. It runs trusted config unattended, so the build-time side-effect caveat
above applies. The cutover's `build-store.sh` installs and reloads it after each
build; it pins `FLAZSH_PROFILE_RC` from the caller and logs
to `~/Library/Logs/flazsh-build.log`.

Setting `typeset -g FLAZSH_BUILD_PROMOTE_AUTOLOADS=1` in the trusted input freezes
plain autoload providers into the generation (`promoted.zwc`, a mapped digest) so
they no longer depend on live disk files. Only functions with `-U`/`-z` flags
whose first `fpath` winner is a regular file, with no adjacent `.zwc` candidate
on the way, are promoted; everything else keeps lazy disk lookup. It requires a
dependency contract, whose change detection triggers the rebuild that picks up
edited providers. Explicit `unfunction` plus `autoload` still reaches disk.
