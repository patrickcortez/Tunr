set shell := ["sh", "-cu"]
set windows-shell := ["powershell.exe", "-NoLogo", "-Command"]

cargo := env("CARGO", "cargo")
export RUSTFLAGS := env("RUSTFLAGS", "-D warnings")

# List available recipes
default:
    @just --list

# Build debug binary
build:
    {{cargo}} build --locked

# Build optimized release binary
release:
    {{cargo}} build --release --locked

# Type-check all targets with warnings denied
check:
    {{cargo}} check --all-targets --locked

# Run unit and integration tests
test *args:
    {{cargo}} test --locked {{args}}

# Build reference plugin cdylib and run plugin integration tests
test-plugins:
    {{cargo}} build -p hello-plugin --locked
    {{cargo}} test --locked --test plugin_integration

# Run ignored live audio backend tests
test-live *args:
    {{cargo}} test --locked '--' --ignored {{args}}

# Type-check Android / Termux target (native on Android, cargo-ndk API 24 elsewhere)
android-check:
    {{cargo}} {{ if os() == "android" { "check --all-targets --locked" } else { "ndk -t aarch64-linux-android --platform 24 check --all-targets --locked" } }}

# Launch Tunr TUI via cargo run
run *args:
    {{cargo}} run --locked {{args}}

# Stop any running tunr playback daemon before replacing or removing the binary
_stop-daemon:
    @{{ if os_family() == "windows" { "if (Get-Command tunr -ErrorAction SilentlyContinue) { try { tunr daemon stop } catch {} }; exit 0" } else { "if command -v tunr >/dev/null 2>&1; then tunr daemon stop || true; fi" } }}

# Install Linux desktop entry and icon into XDG_DATA_HOME (~/.local/share)
install-desktop:
    @{{ if os() == "linux" { 'if [ -z "${TERMUX_VERSION:-}" ]; then data_dir="${XDG_DATA_HOME:-$HOME/.local/share}"; install -Dm644 assets/Tunr-Icon.png "$data_dir/icons/hicolor/512x512/apps/tunr.png"; install -Dm644 assets/tunr.desktop "$data_dir/applications/tunr.desktop"; if command -v gtk-update-icon-cache >/dev/null 2>&1; then gtk-update-icon-cache -f -t "$data_dir/icons/hicolor" >/dev/null 2>&1 || true; fi; if command -v update-desktop-database >/dev/null 2>&1; then update-desktop-database "$data_dir/applications" >/dev/null 2>&1 || true; fi; fi' } else { "exit 0" } }}

# Remove Linux desktop entry and icon from XDG_DATA_HOME (~/.local/share)
uninstall-desktop:
    @{{ if os() == "linux" { 'if [ -z "${TERMUX_VERSION:-}" ]; then data_dir="${XDG_DATA_HOME:-$HOME/.local/share}"; rm -f "$data_dir/icons/hicolor/512x512/apps/tunr.png" "$data_dir/applications/tunr.desktop"; if command -v gtk-update-icon-cache >/dev/null 2>&1; then gtk-update-icon-cache -f -t "$data_dir/icons/hicolor" >/dev/null 2>&1 || true; fi; if command -v update-desktop-database >/dev/null 2>&1; then update-desktop-database "$data_dir/applications" >/dev/null 2>&1 || true; fi; fi' } else { "exit 0" } }}

# Install tunr binary via cargo install (and desktop icon on Linux)
install: install-desktop
    {{cargo}} install --path . --locked

# Rebuild and reinstall tunr binary (--force, refreshing desktop icon on Linux)
update: _stop-daemon install-desktop
    {{cargo}} install --path . --locked --force

# Uninstall tunr binary (and desktop icon on Linux)
uninstall: _stop-daemon uninstall-desktop
    {{cargo}} uninstall tunr

# Remove Cargo build artifacts
clean:
    {{cargo}} clean
