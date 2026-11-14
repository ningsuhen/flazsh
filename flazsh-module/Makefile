ZIG ?= zig
ZSH_SOURCE ?=
ZIGFLAGS ?= -O ReleaseSafe -fstrip
CC ?= cc
EXPORTS := exports.txt
CORE_DIR := ../flazsh-client-core
CORE_TARGET := $(abspath ../target/client-core-module)
CORE_LIB := $(CORE_TARGET)/release/libflazsh_client_core.a
CORE_HEADER := $(CORE_DIR)/include/flazsh_client_core.h
CORE_SOURCES := $(wildcard $(CORE_DIR)/src/*.rs)
CORE_FFI_TEST := $(CORE_TARGET)/ffi-harness
GEN := $(abspath ../target/zig-module)

.PHONY: all clean test-core-ffi test-zig
all: flazsh.so

$(CORE_LIB): $(CORE_SOURCES) $(CORE_DIR)/Cargo.toml ../Cargo.toml ../Cargo.lock ../rust-toolchain.toml
	CARGO_TARGET_DIR="$(CORE_TARGET)" cargo +1.97.1-aarch64-apple-darwin rustc --offline -j2 --manifest-path ../Cargo.toml -p flazsh-client-core --release --lib --features module -- -C panic=abort

# zig 0.17 has no @cImport: translate-c output is imported as module "c".
flazsh.so: flazsh.zig utility.zig $(EXPORTS) $(CORE_HEADER) $(CORE_LIB)
	@test -n "$(ZSH_SOURCE)" || { echo 'Set ZSH_SOURCE to a configured zsh 5.9 source tree' >&2; exit 1; }
	@set -eu; \
	staged="$@.stage.$$$$"; \
	trap 'rm -f "$$staged"' EXIT INT TERM; \
	mkdir -p "$(GEN)"; \
	printf '%s\n' '#include "zsh.mdh"' '#include <sys/un.h>' '#include <poll.h>' '#include "flazsh_client_core.h"' > "$(GEN)/module_c.h"; \
	$(ZIG) translate-c -DMODULE -DIMPORTING_MODULE_zshQsmain -I"$(ZSH_SOURCE)/Src" -I"$(ZSH_SOURCE)" -I"$(CORE_DIR)/include" "$(GEN)/module_c.h" > "$(GEN)/module_c.zig"; \
	$(ZIG) build-obj $(ZIGFLAGS) -lc -fcompiler-rt -target aarch64-macos.14.0 -femit-bin="$(GEN)/flazsh.o" --dep c -Mroot=flazsh.zig -Mc="$(GEN)/module_c.zig"; \
	$(CC) -bundle -undefined dynamic_lookup -Wl,-dead_strip -Wl,-exported_symbols_list,$(EXPORTS) -o "$$staged" "$(GEN)/flazsh.o" "$(CORE_LIB)"; \
	mv -f "$$staged" "$@"

$(CORE_FFI_TEST): $(CORE_DIR)/tests/ffi_harness.zig $(CORE_HEADER) $(CORE_LIB)
	@set -eu; mkdir -p "$(GEN)"; \
	printf '%s\n' '#include "flazsh_client_core.h"' > "$(GEN)/core_c.h"; \
	$(ZIG) translate-c -I"$(CORE_DIR)/include" "$(GEN)/core_c.h" > "$(GEN)/core_c.zig"; \
	$(ZIG) build-exe -O Debug -lc -fsanitize-c=full -femit-bin="$@" --dep c -Mroot=$< -Mc="$(GEN)/core_c.zig" "$(CORE_LIB)"

# Debug build (all safety checks fatal). Needs a prior `make` for $(GEN)/module_c.zig.
test-zig: flazsh.so tests.zig
	$(ZIG) test -lc -fallow-shlib-undefined --dep c -Mroot=tests.zig -Mc="$(GEN)/module_c.zig" "$(CORE_LIB)"

test-core-ffi: $(CORE_FFI_TEST)
	"$(CORE_FFI_TEST)"

clean:
	rm -f flazsh.so
