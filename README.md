# flazsh

One Rust daemon for stock zsh. It renders prompts and Git state, offers
contextual suggestions, searches history and records commands durably. A small
zsh module talks to the daemon over a Unix socket, so the shell starts no extra
process and adds no IPC hop per prompt.

Prompt display is synchronous: one response before editing starts, served from
cache except in a directory with no Git state yet, where the daemon holds it
briefly for the first Git job. The shell waits at most 50 ms, then prints a plain
fallback; a late reply repaints once, only while the line is still empty. Git and
cache work prepare the next prompt in the background. Suggestions are
asynchronous, and a superseded editor request cancels its queued work so a
stale result never appears.

## Install

### Homebrew (macOS)

```sh
brew install ningsuhen/tap/flazsh
```

Installs `flazsh` (the daemon) and `flazsh-ctl` (the query and admin CLI).

### Cargo

```sh
cargo install flazsh
```

Installs the daemon, `flazsh`. `flazsh-ctl` is built from source only.

### apt (Linux: coming soon)

```sh
sudo install -d /etc/apt/keyrings
curl -fsSL https://ningsuhen.github.io/apt/key.asc | sudo gpg --dearmor -o /etc/apt/keyrings/flazsh.gpg
echo "deb [arch=amd64,arm64 signed-by=/etc/apt/keyrings/flazsh.gpg] https://ningsuhen.github.io/apt stable main" | sudo tee /etc/apt/sources.list.d/flazsh.list
sudo apt update
sudo apt install flazsh
```

### From source

Use Rust 1.97.1; `rust-toolchain.toml` pins it, so rustup picks it up.

```sh
git clone https://github.com/ningsuhen/flazsh
cd flazsh
cargo install --path flazsh --locked
cargo install --path flazsh-ctl --locked
```

## Build and test

```sh
cargo build --release
ulimit -n 4096                   # the 300-client harness test needs more descriptors
cargo test --workspace
```

## Layout

| Member | What |
|---|---|
| `flazsh/` | the daemon: transport, protocol, prompt and Git state, history and suggestions |
| `flazsh-ctl/` | query and admin CLI; connects to the daemon and sends operations |
| `flazsh-harness/` | standalone benchmark: N concurrent clients against any daemon that speaks the protocol |
| `flazsh-module/` | zsh module written in Zig (`zmodload flazsh`), built against a zsh 5.9 source tree |
| `flazsh-client-core/` | allocation-free Rust wire codecs and checked buffers for the native client |
| `flazsh-build/` | configuration compiler with immutable generations and explicit dependency checks |
| `flazsh-env/` | typed directory environment cache with a bounded export worker |
| `flazsh-prompt/` | prompt renderer, background workers and shared cache |
| `flazsh-hints/` | failure hints: what went wrong and the fix, after a command fails |
| `flazsh-highlight/` | zsh-aware syntax highlighting, behind `FLAZSH_HIGHLIGHT` |
| `flazsh-metrics/` | daemon metric snapshots over time and the dashboard model |
| `flazsh-history/` | durable SQLite storage, search and feedback accounting |
| `flazsh-service/` | bounded history service that runs heavy work on native workers |
| `flazsh-cutover/` | `prepare`: stages a reviewable switch of an existing zsh setup to flazsh |
| `flazsh-retire/` | reversible removal of the plugins flazsh replaces, and a one-time history import |
| `tests/` | integration tests: the native module, the daemon and interactive keyboard checks |

## Protocol

ASCII byte-length framing over a Unix stream socket at `$FLAZSH_SOCKET`, else
`$TMPDIR/flazsh-$UID.sock` (mode 0600, listen backlog at least 1024). The header is `<LEN>\t<REQID>\t<OP>\n`,
and the payload is length-delimited fields `<flen>\t<bytes>`. Each shell keeps
one persistent connection. See `flazsh/src/framing.rs` and `flazsh/src/protocol.rs`.

## Native boundary

The Rust core checks frame lengths, integer arithmetic, output capacities and
overlapping regions before every access. Parsing uses safe slices. Encoding and
buffer compaction return errors without changing lengths or offsets on failure.

Zig owns the zsh objects and defers signal traps across transactions, so borrowed
parameters cannot disappear between a check and its use. The FFI contract needs
the matching zsh ABI and valid live caller allocations. This is not a blanket
guarantee for arbitrary C pointers or foreign shell code.

Run `make -C flazsh-module test-core-ffi` for the standalone Zig boundary harness
(Debug safety checks and UndefinedBehaviorSanitizer).

## License

MIT. See [LICENSE](LICENSE).
