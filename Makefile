CARGO ?= cargo

.PHONY: all build release check test test-live test-pulse run install update uninstall clean help

all: build

build:
	$(CARGO) build

release:
	$(CARGO) build --release

check:
	RUSTFLAGS="-D warnings" $(CARGO) check --all-targets --locked

test:
	RUSTFLAGS="-D warnings" $(CARGO) test --locked

test-plugins:
	RUSTFLAGS="-D warnings" $(CARGO) build -p hello-plugin --locked
	RUSTFLAGS="-D warnings" $(CARGO) test --locked --test plugin_integration

test-live:
	RUSTFLAGS="-D warnings" $(CARGO) test --locked -- --ignored

test-pulse: test-live

run:
	$(CARGO) run

STOP_DAEMON := @if command -v tunr >/dev/null 2>&1; then tunr daemon stop || true; fi

install:
	$(CARGO) install --path . --locked

update:
	$(STOP_DAEMON)
	$(CARGO) install --path . --locked --force

uninstall:
	$(STOP_DAEMON)
	$(CARGO) uninstall tunr

clean:
	$(CARGO) clean

help:
	@echo "Tunr Makefile targets:"
	@echo "  build       Build debug binary"
	@echo "  release     Build optimized release binary"
	@echo "  check       Type-check all targets with warnings denied (--locked)"
	@echo "  test        Run unit and integration tests (--locked)"
	@echo "  test-live   Run ignored live audio backend tests (--locked)"
	@echo "  test-pulse  Alias for test-live (backward compatibility)"
	@echo "  run         Launch Tunr TUI via cargo run"
	@echo "  install     Install tunr binary via cargo install"
	@echo "  update      Rebuild and reinstall tunr binary (--force)"
	@echo "  uninstall   Uninstall tunr binary"
	@echo "  clean       Remove Cargo build artifacts"
	@echo "  help        Show this help message"
