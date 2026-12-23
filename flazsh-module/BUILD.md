# Stock zsh module

Build against a configured zsh 5.9 source tree with generated `Src/zsh.mdh`:

```sh
make -C flazsh-module ZSH_SOURCE=/path/to/configured/zsh-source
node --test tests/integration/module.test.mts
```

The module is written in Zig (0.17.x). The Makefile runs `zig translate-c` on the zsh
headers and the Rust core header (Zig no longer has `@cImport`), compiles the adapter
with `zig build-obj -O ReleaseSafe`, and links it with the system `cc` exactly like the old
C bundle: `-Wl,-dead_strip -Wl,-exported_symbols_list,exports.txt`, so `nm -gU flazsh.so`
shows only `setup_ features_ enables_ boot_ cleanup_ finish_`. Override the compiler with
`ZIG=`. On Linux the Makefile targets `<arch>-linux-gnu`, compiles with `-fPIC` and links
`-shared -Wl,--version-script` (generated from `exports.txt`; check with
`nm -D --defined-only flazsh.so`); override `ZIG_TARGET=`, `CARGO_TOOLCHAIN=` or
`CARGO_FLAGS=` if needed. `ZSH_SOURCE` must be a 5.9-era tree (zsh master lacks the `RESTRICTED` enum).

Panics: `flazsh.zig` installs `std.debug.no_panic` (a failed safety check traps; no trace
buffer, ~150 KB smaller). Reachable panics are bugs. `make test-zig` (Debug, all checks
fatal) covers malformed/truncated/oversized frames, full TX buffer, saturating time math.
There is no siglongjmp panic handler, by design.

Sanitizers: zig 0.17.1 has no ASan for Zig or Rust code (`zig cc -fsanitize=address`
compiles but no runtime is shipped). `make test-core-ffi` therefore uses UBSan
(`-fsanitize-c=full`), Debug safety checks, canaries, and guard-page buffers (data ends at
a PROT_NONE page) around the Rust core ABI. Not covered: heap overflows inside zsh-owned
allocations touched by the adapter, and the adapter running inside a real zsh under a
sanitizer (the integration tests cover behavior, not memory safety).

The module uses the public module feature table and exported zsh API. Socket
connect/send/receive are nonblocking; framing uses fixed bounded buffers, checked
lengths, FD_CLOEXEC and SO_NOSIGPIPE. A thin `zle -F` callback invokes native I/O.
The callback does no shell parsing of protocol data and never evaluates replies.
There are no subprocesses in this transport path.

Current milestone: `zmodload flazsh` and native `flazsh status`, `flazsh pump`,
`flazsh ping [nonce]` and `flazsh prompt [exit_status]`. Prompt requests are
asynchronous and populate `_FLAZSH_PROMPT` / `_FLAZSH_RPROMPT`; old-generation
replies are ignored. Live config is not changed by loading this module.

Generated init must use literal `PROMPT='${_FLAZSH_PROMPT}'` and
`RPROMPT='${_FLAZSH_RPROMPT}'` with `PROMPT_SUBST`, so user-controlled text from
the daemon is a parameter expansion result and never parsed for command
substitution. Never assign received text directly to PROMPT with PROMPT_SUBST.
Only a migrated shell sets `_FLAZSH_PROMPT_ACTIVE=1` to enable asynchronous
`zle reset-prompt`; the editor retains BUFFER and CURSOR. Migration and real
terminal parity remain pending. History/editor features are not wired yet.

After `cargo build -p flazsh`, run `node --test tests/integration/prompt.test.mts`
for a real same-daemon roundtrip, background refresh push and hostile-text check.

Generated init must prepend the installation directory to `module_path` before
loading. `fpath` does not load native modules. Do not install to live shell config
until integration, stalled-daemon, replay and keyboard checks pass.

Reference: [zsh modules](https://zsh.sourceforge.io/Doc/Release/Zsh-Modules.html),
[ZLE descriptor handlers](https://zsh.sourceforge.io/Doc/Release/Zsh-Line-Editor.html).

## Allocator guard (`allocator.zsh`)

macOS reads `MallocSpaceEfficient=1` once, when the allocator starts, saving about 1.4 MB per
interactive shell on the full profile (about 0.5 MB on a minimal one). `allocator.zsh` re-executes the shell once with it set, so every launcher
benefits. It installs with the runtime assets (`install-assets.sh`). The live `~/.zshenv`
needs this as its FIRST line, before anything else runs twice:

```zsh
[[ -o interactive && -r $HOME/.local/share/flazsh/runtime/allocator.zsh ]] && builtin source $HOME/.local/share/flazsh/runtime/allocator.zsh
```

Design: the script alone decides, with no native help. It re-executes (`exec -a $ZSH_ARGZERO
/bin/zsh [-l]`, same pid) only when the invocation is reproduced exactly: macOS, interactive,
stdin and stdout are terminals, no `-c` string, no script or positional arguments, the
interpreter is `/bin/zsh` and the invocation name is `zsh`/`-zsh`, and the shell's whole
option state equals the default state (`emulate -LR zsh`), so `-o`, `-f`, `-d`, `-r` and
`sh`/`ksh` emulation skip. Anything else skips and only misses the saving. The variable is
a loop guard and is unset in the shell at once so children never inherit it; `FLAZSH_LEAN_TRIED`
is a second, independent guard passed on the same `exec` (never re-exec when set, then unset).
The native-argv alternative was not needed: option comparison needs no capture and no
module load before the re-exec. zsh exits if `exec` fails, so the target is only the verified
running interpreter, `/bin/zsh`.
Tests: `cargo test -p flazsh --test hardening_startup guard children marker`.
Cost and saving: `flazsh-build/benchmarks/allocator_guard.py`.

Per-shell leak soak (one PTY shell must not grow with use):
`python flazsh-build/benchmarks/shell_soak.py`.

## Linux release and cross builds

`scripts/package-linux.sh <x86_64|aarch64>` builds against the headers in Ubuntu's `zsh-dev` deb
(pinned version and sha256 in the script): `ZSH_SOURCE=<extract>/usr/include/zsh`,
`ZSH_INCLUDE="<extract>/usr/include flazsh-module/shim"`. The deb's `config.h` enables libcap and
ncurses, whose headers the module never uses, so `shim/` supplies empty stand-ins. Cross builds set
`RUST_TARGET=<triple>` (core library under `target/client-core-module/<triple>/release`),
`ZIG_TARGET=<arch>-linux-gnu.2.39` and `CC="zig cc -target ..."`; Rust binaries link through a zig-cc
wrapper the script writes. `rust-toolchain.toml` names a macOS host triple, so the script sets
`RUSTUP_TOOLCHAIN=1.97.1`.
