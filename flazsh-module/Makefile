ZIG ?= zig
ZSH_SOURCE ?=
# Extra include roots (space-separated), e.g. <extracted zsh-dev deb>/usr/include (zsh.mdh there includes <zsh/config.h>).
ZSH_INCLUDE ?=
ZIGFLAGS ?= -O ReleaseSafe -fstrip
CC ?= cc
# Auto-download zsh headers if ZSH_SOURCE is not set (Linux only).
ZSH_DEV_VERSION ?= 5.9-6ubuntu2
ZSH_DEV_SHA256_x86_64 ?= 2abdf343427939186a92ad4f3029d441db26323f8b6cfe0f050c3a7a20a2c027
ZSH_DEV_SHA256_aarch64 ?= df561e2986db93f5e63c94dea8ca338fad2bf813f391112ea439ac9eab432eab
ZSH_CACHE ?= $(HOME)/.cache/flazsh-zsh-dev
# Rust toolchain: empty uses ../rust-toolchain.toml (or RUSTUP_TOOLCHAIN); set e.g. CARGO_TOOLCHAIN=+1.97.1 to force one.
CARGO ?= cargo
CARGO_TOOLCHAIN ?=
# macOS keeps the old -j2 (cargo rustc accepts it); Linux uses cargo build which doesn't.
ifeq ($(shell uname -s),Darwin)
CARGO_FLAGS ?= -j2
else
CARGO_FLAGS ?=
endif
# Per-OS target and link flags; override ZIG_TARGET to cross-build.
ifeq ($(shell uname -s),Darwin)
ZIG_OS ?= macos.14.0
ZIG_PIC :=
LINK_FLAGS = -bundle -undefined dynamic_lookup -Wl,-dead_strip -Wl,-exported_symbols_list,$(EXPORTS)
else
ZIG_OS ?= linux-gnu
ZIG_PIC := -fPIC
LINK_FLAGS = -shared -pthread -Wl,--gc-sections -Wl,--version-script=$(GEN)/exports.map
endif
ZIG_ARCH ?= $(patsubst arm64,aarch64,$(shell uname -m))
ZIG_TARGET ?= $(ZIG_ARCH)-$(ZIG_OS)
EXPORTS := exports.txt
CORE_DIR := ../flazsh-client-core
CORE_TARGET := $(abspath ../target/client-core-module)
# Cross builds: RUST_TARGET=<triple> (e.g. aarch64-unknown-linux-gnu) builds the core for it;
# pair with ZIG_TARGET=<arch>-linux-gnu.<glibc> and CC="zig cc -target $(ZIG_TARGET)".
RUST_TARGET ?=
ifeq ($(RUST_TARGET),)
CORE_LIB := $(CORE_TARGET)/release/libflazsh_client_core.a
CARGO_TARGET_FLAG :=
else
CORE_LIB := $(CORE_TARGET)/$(RUST_TARGET)/release/libflazsh_client_core.a
CARGO_TARGET_FLAG := --target $(RUST_TARGET)
endif
CORE_HEADER := $(CORE_DIR)/include/flazsh_client_core.h
CORE_SOURCES := $(wildcard $(CORE_DIR)/src/*.rs)
CORE_FFI_TEST := $(CORE_TARGET)/ffi-harness
GEN := $(abspath ../target/zig-module)

.PHONY: all clean test-core-ffi test-zig
all: flazsh.so

$(CORE_LIB): $(CORE_SOURCES) $(CORE_DIR)/Cargo.toml ../Cargo.toml ../Cargo.lock ../rust-toolchain.toml
ifeq ($(shell uname -s),Darwin)
	cd .. && CARGO_TARGET_DIR="$(CORE_TARGET)" $(CARGO) $(CARGO_TOOLCHAIN) rustc $(CARGO_FLAGS) --manifest-path Cargo.toml -p flazsh-client-core $(CARGO_TARGET_FLAG) --release --lib --features module -- -C panic=abort
else
	cd .. && CARGO_TARGET_DIR="$(CORE_TARGET)" RUSTFLAGS="-C panic=abort" $(CARGO) $(CARGO_TOOLCHAIN) build $(CARGO_FLAGS) --manifest-path Cargo.toml -p flazsh-client-core $(CARGO_TARGET_FLAG) --release --lib --features module
endif

# Auto-download zsh headers on Linux if ZSH_SOURCE is not set.
ifeq ($(ZSH_SOURCE),)
ifeq ($(shell uname -s),Linux)
ZSH_SOURCE = $(ZSH_CACHE)/zsh-dev-$(shell uname -m)/usr/include/zsh
ZSH_INCLUDE = $(ZSH_CACHE)/zsh-dev-$(shell uname -m)/usr/include $(CURDIR)/shim
ZSH_DEB_ARCH := $(shell uname -m | sed 's/x86_64/amd64/; s/aarch64/arm64/')
ZSH_DEB_URL := $(shell uname -m | sed 's/x86_64/http:\/\/archive.ubuntu.com\/ubuntu/; s/aarch64/http:\/\/ports.ubuntu.com\/ubuntu-ports/')/pool/main/z/zsh/zsh-dev_$(ZSH_DEV_VERSION)_$(ZSH_DEB_ARCH).deb
# A prerequisite only here, where its rule is: a caller that passes ZSH_SOURCE brings its own headers.
ZSH_HEADERS := $(ZSH_CACHE)/zsh-dev-$(shell uname -m)/usr/include/zsh/zsh.mdh
$(ZSH_HEADERS):
	@mkdir -p $(ZSH_CACHE)
	@DEB=$(ZSH_CACHE)/zsh-dev_$(ZSH_DEV_VERSION)_$(ZSH_DEB_ARCH).deb; \
	if [ ! -f $$DEB ]; then \
		curl -fsSL -o $$DEB $(ZSH_DEB_URL); \
	fi; \
	echo "$(ZSH_DEV_SHA256_$(shell uname -m))  $$DEB" | sha256sum -c - >/dev/null; \
	rm -rf $(ZSH_CACHE)/zsh-dev-$(shell uname -m); \
	mkdir -p $(ZSH_CACHE)/zsh-dev-$(shell uname -m); \
	dpkg-deb -x $$DEB $(ZSH_CACHE)/zsh-dev-$(shell uname -m)
endif
endif

# zig 0.17 has no @cImport: translate-c output is imported as module "c".
flazsh.so: $(filter-out tests.zig,$(wildcard *.zig)) $(EXPORTS) $(CORE_HEADER) $(CORE_LIB) $(ZSH_HEADERS)
	@test -n "$(ZSH_SOURCE)" || { echo 'Set ZSH_SOURCE to a configured zsh 5.9 source tree (or run on Linux for auto-download)' >&2; exit 1; }
	@set -eu; \
	staged="$@.stage.$$$$"; \
	trap 'rm -f "$$staged"' EXIT INT TERM; \
	mkdir -p "$(GEN)"; \
	printf '%s\n' '#include "zsh.mdh"' '#include <sys/socket.h>' '#include <sys/un.h>' '#include <poll.h>' '#include <pthread.h>' '#include "flazsh_client_core.h"' > "$(GEN)/module_c.h"; \
	$(ZIG) translate-c -DMODULE -DIMPORTING_MODULE_zshQsmain -I"$(ZSH_SOURCE)/Src" -I"$(ZSH_SOURCE)" $(addprefix -I,$(ZSH_INCLUDE)) -I"$(CORE_DIR)/include" "$(GEN)/module_c.h" > "$(GEN)/module_c.zig"; \
	$(ZIG) build-obj $(ZIGFLAGS) -lc -fcompiler-rt $(ZIG_PIC) -target $(ZIG_TARGET) -femit-bin="$(GEN)/flazsh.o" --dep c -Mroot=flazsh.zig -Mc="$(GEN)/module_c.zig"; \
	{ echo '{ global:'; sed 's/^_//; s/$$/;/' $(EXPORTS); echo 'local: *; };'; } > "$(GEN)/exports.map"; \
	$(CC) $(LINK_FLAGS) -o "$$staged" "$(GEN)/flazsh.o" "$(CORE_LIB)"; \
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
