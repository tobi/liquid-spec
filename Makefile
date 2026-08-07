.PHONY: install uninstall build test lint fmt check clippy

# Cargo is usually on PATH, but non-interactive shells may omit it. Prefer the
# resolved command and fall back to the standard Cargo-home location. Override
# with `make CARGO=/path/to/cargo`.
CARGO ?= $(shell command -v cargo 2>/dev/null || printf '%s/bin/cargo' '$(if $(CARGO_HOME),$(CARGO_HOME),$(HOME)/.cargo)')

# Destination for the acceptance corpus and other runtime data.
# Override with e.g. `make install DATA_HOME=/usr/local/share`.
DATA_HOME ?= $(if $(XDG_DATA_HOME),$(XDG_DATA_HOME),$(HOME)/.local/share)
DATA_DIR  := $(DATA_HOME)/liquid-spec

# Native Rust developer workflow.
# `make check` mirrors CI: format, lint, test, and corpus load.

build:
	"$(CARGO)" build --workspace --locked

test:
	"$(CARGO)" test --workspace --locked

clippy:
	"$(CARGO)" clippy --workspace --locked -- -D warnings

lint: clippy
	"$(CARGO)" fmt --check

fmt:
	"$(CARGO)" fmt

check: lint test
	"$(CARGO)" run -p liquid-spec-cli --bin liquid-spec --locked -- tools check

# Build the CLI in release mode and install it in Cargo's user bin directory
# (usually ~/.cargo/bin, or $CARGO_HOME/bin when CARGO_HOME is set). Also copy
# the YAML corpus and the reference adapter into the XDG data directory so an
# installed binary can find them outside the source checkout.
install:
	"$(CARGO)" install --locked --path crates/liquid-spec-cli --bin liquid-spec --force
	mkdir -p "$(DATA_DIR)"
	rm -rf "$(DATA_DIR)/specs" "$(DATA_DIR)/examples"
	cp -a specs "$(DATA_DIR)/specs"
	cp -a examples "$(DATA_DIR)/examples"
	@echo "Installed liquid-spec binary via cargo install"
	@echo "Installed specs to $(DATA_DIR)/specs"
	@echo "Installed reference adapter to $(DATA_DIR)/examples"
	@echo "Override with LIQUID_SPEC_ROOT or DATA_HOME=/path make install"

uninstall:
	-"$(CARGO)" uninstall liquid-spec-cli
	-"$(CARGO)" uninstall liquid-spec
	rm -rf "$(DATA_DIR)"
	rm -f "$(HOME)/.cargo/bin/liquid-spec" "$(HOME)/.cargo/bin/liquid-spec-test-server"
	@echo "Removed liquid-spec binary (if present) and $(DATA_DIR)"
