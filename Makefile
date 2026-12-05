CARGO ?= cargo
XDG_DATA_HOME ?= $(HOME)/.local/share

.PHONY: all build release check test test-plugins test-live test-pulse run install install-desktop update uninstall uninstall-desktop clean help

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

install-desktop:
	@if [ "$$(uname -s)" = "Linux" ] && [ -z "$$TERMUX_VERSION" ]; then \
		install -Dm644 assets/Tunr-Icon.png "$(XDG_DATA_HOME)/icons/hicolor/512x512/apps/tunr.png"; \
		install -Dm644 assets/tunr.desktop "$(XDG_DATA_HOME)/applications/tunr.desktop"; \
		if command -v gtk-update-icon-cache >/dev/null 2>&1; then gtk-update-icon-cache -f -t "$(XDG_DATA_HOME)/icons/hicolor" >/dev/null 2>&1 || true; fi; \
		if command -v update-desktop-database >/dev/null 2>&1; then update-desktop-database "$(XDG_DATA_HOME)/applications" >/dev/null 2>&1 || true; fi; \
	fi

uninstall-desktop:
	@if [ "$$(uname -s)" = "Linux" ] && [ -z "$$TERMUX_VERSION" ]; then \
		rm -f "$(XDG_DATA_HOME)/icons/hicolor/512x512/apps/tunr.png" "$(XDG_DATA_HOME)/applications/tunr.desktop"; \
		if command -v gtk-update-icon-cache >/dev/null 2>&1; then gtk-update-icon-cache -f -t "$(XDG_DATA_HOME)/icons/hicolor" >/dev/null 2>&1 || true; fi; \
		if command -v update-desktop-database >/dev/null 2>&1; then update-desktop-database "$(XDG_DATA_HOME)/applications" >/dev/null 2>&1 || true; fi; \
	fi

install: install-desktop
	$(CARGO) install --path . --locked

update: install-desktop
	$(STOP_DAEMON)
	$(CARGO) install --path . --locked --force

uninstall: uninstall-desktop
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
	@echo "  install           Install tunr binary via cargo install (and Linux desktop icon)"
	@echo "  install-desktop   Install Linux desktop entry and icon into XDG_DATA_HOME"
	@echo "  update            Rebuild and reinstall tunr binary (--force)"
	@echo "  uninstall         Uninstall tunr binary (and Linux desktop icon)"
	@echo "  uninstall-desktop Remove Linux desktop entry and icon from XDG_DATA_HOME"
	@echo "  clean       Remove Cargo build artifacts"
	@echo "  help        Show this help message"
