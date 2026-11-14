# flazsh

One Rust daemon that serves every zsh shell: prompt and git state, shared
history with suggestions, directory jumps and cached `direnv` environments.
Shells talk to it over a per-user Unix socket through a small native zsh module,
so a prompt never waits on a subprocess.

```sh
cargo install flazsh
flazsh            # the daemon; configured by environment, see `flazsh --help`
```

The daemon is configured with environment variables:

- `FLAZSH_HISTORY_DB`: history database to serve (unset: no history)
- `FLAZSH_HISTORY_MODE`: `read-write` to record history (default: read-only)
- `FLAZSH_DIRENV`: `direnv` executable (empty: disable)

The zsh module, the build tool and the setup helpers live in the same repository:
<https://github.com/ningsuhen/flazsh>.
