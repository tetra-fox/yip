# tinysnap dev tasks. Run `just` (no args) to see all recipes.
# Assumes you're already in the nix dev shell (direnv auto-loads via .envrc).

# Show available recipes.
default:
    @just --list


# ---- build ----

# Dev build (target/debug/tinysnap).
build:
    cargo build

# Release build (LTO, codegen-units=1, strip).
release:
    cargo build --release

# Release codegen with debug symbols, for samply / cargo-flamegraph.
profile-build:
    cargo build --profile release-debug


# ---- lint / check ----

# Fast type check, no codegen.
check:
    cargo check

clippy:
    cargo clippy --all-targets -- -D warnings

fmt:
    cargo fmt

fmt-check:
    cargo fmt --check

# Pre-merge sanity sweep: check + fmt-check + clippy + tests.
ci: check fmt-check clippy test

test:
    cargo test


# ---- run ----

# Pass-through. e.g. `just run -- -r -o /tmp/snap.png`
run *ARGS:
    cargo run -- {{ARGS}}

# Interactive picker → clipboard (most common dev loop).
pick:
    cargo run --quiet -- -r -c

# Same, with TINYSNAP_DEBUG=1 stderr diagnostics.
pick-debug:
    TINYSNAP_DEBUG=1 cargo run --quiet -- -r -c


# ---- daemon ----

# Start the daemon in the foreground (Ctrl-C to stop).
daemon:
    cargo run -- daemon

# Kill any running daemon. No-op if none.
daemon-kill:
    @pkill -f "tinysnap daemon" && echo "killed stale daemon" || echo "no daemon running"

# Restart the daemon (use after rebuilding — stale daemons serve old code).
daemon-restart: daemon-kill daemon


# ---- profiling ----

# Sampling profiler (samply). Pass-through args, e.g. `just profile -r -c`.
profile *ARGS: profile-build
    samply record ./target/release-debug/tinysnap {{ARGS}}

# samply on the common dev path (picker → clipboard).
profile-pick: profile-build
    samply record ./target/release-debug/tinysnap -r -c

# samply on a no-flag full-desktop capture → file.
profile-shoot: profile-build
    samply record ./target/release-debug/tinysnap -o /tmp/snap-profile.png

# samply on an explicit-region capture. e.g. `just profile-region 0,0,1920,1080`
profile-region RECT: profile-build
    samply record ./target/release-debug/tinysnap -r {{RECT}} -o /tmp/snap-profile.png

# Cold-start end-to-end latency (no daemon — full process spin-up each run).
bench-cold: release
    hyperfine --warmup 2 --runs 10 './target/release/tinysnap -o /tmp/snap-bench.png'

# Daemon hot-path latency. Spins up a fresh daemon, benches against it, kills it.
bench-daemon: release
    #!/usr/bin/env bash
    set -euo pipefail
    just daemon-kill >/dev/null 2>&1 || true
    ./target/release/tinysnap daemon &
    daemon_pid=$!
    trap "kill $daemon_pid 2>/dev/null || true" EXIT
    sleep 0.3
    hyperfine --warmup 2 --runs 10 './target/release/tinysnap -o /tmp/snap-bench.png'


# ---- misc ----

# Install to ~/.cargo/bin.
install:
    cargo install --path .

# Wipe build artifacts.
clean:
    cargo clean
