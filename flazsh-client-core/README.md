# flazsh-client-core

Allocation-free Rust wire codec for the native zsh module. It has no dependencies,
processes, IPC, clocks, or retained caller pointers. Zig keeps zsh APIs, socket
ownership, parameter preflight, and native callbacks.

Normal workspace tests use the default std-compatible build. The module feature
is a separate no_std static artifact with panic abort, built by the module
Makefile in a dedicated target directory. Global workspace panic settings stay
unchanged. An accidental module build without panic abort fails compilation.

```sh
cargo +1.97.1-aarch64-apple-darwin test --offline -j2 -p flazsh-client-core
cargo +1.97.1-aarch64-apple-darwin clippy --offline -j2 -p flazsh-client-core --all-targets -- -D warnings
make -C flazsh-module test-core-ffi
```

`include/flazsh_client_core.h` is the C ABI. Fixed integer statuses distinguish
success, incomplete input, malformed wire, limits, overflow, capacity, and bad
caller spans. Mutable outputs and offsets remain unchanged on errors. Initialize
outputs in C and inspect them only after an OK status.

The codec preserves the module's limits: payload8192, header128, operation32,
fields64, RX16384, TX32768, and environment256KiB. A decoded frame borrows input
bytes through its field views; consume it before modifying or releasing RX.
`buffer_consume` validates current length and consumed count before compaction.
`span_copy` and netstring encoders validate capacity and offsets before writing.

Safe Rust slices and checked arithmetic guarantee that malformed wire cannot
escape codec buffer bounds under valid FFI memory contracts. The unsafe boundary
checks null/alignment, size/address overflow, and disjoint output versus input and
metadata. Non-null pointer validity, true allocation extent, lifetime and absence
of concurrent mutation remain caller obligations. This is not a blanket safety
guarantee for zsh APIs, C callbacks, native state, or arbitrary extensions.

Unit tests include all fragment boundaries, coalesced frames, binary fields,
integer/size limits, output atomicity and deterministic adversarial corpora. The
standalone Zig harness exercises ownership, overlap, canaries and failure paths
under Debug safety checks and UBSan (no ASan). It does not instrument SIP's system zsh or claim sanitizer
coverage of uninstrumented Rust internals. The module statically links the
no_std archive with dead stripping; final module size, RSS and startup must be
measured after Zig integration rather than inferred from static archive size.
