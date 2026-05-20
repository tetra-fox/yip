# awrf dev tasks. Run `just` (no args) to see all recipes.
# Assumes you're already in the nix dev shell (direnv auto-loads via .envrc)

# show available recipes
default:
    @just --list


# ---- build ----

# dev build (target/debug/awrf)
build:
    cargo build

# release build (LTO, codegen-units=1, strip)
release:
    cargo build --release

# release codegen with debug symbols, for samply / cargo-flamegraph
profile-build:
    cargo build --profile release-debug


# ---- lint / check ----

# fast type check, no codegen
check:
    cargo check

# type-check against the musl target. catches musl-hostile deps before tag-push.
# PKG_CONFIG_ALLOW_CROSS lets sctk/etc find host-installed libxkbcommon headers
# during cross-target build script runs (only a cargo check, no actual link).
# the env var is a no-op when host triple == target triple
check-musl:
    PKG_CONFIG_ALLOW_CROSS=1 cargo check --target x86_64-unknown-linux-musl --all-targets

clippy:
    cargo clippy --all-targets -- -D warnings

fmt:
    cargo fmt

fmt-check:
    cargo fmt --check

# pre-merge sanity sweep. mirrors .github/workflows/ci.yml's job set. ordered cheapest-fail-first
ci: fmt-check check clippy check-musl test

test:
    cargo test


# ---- run ----

# pass-through. e.g. `just run -- -r -o /tmp/snap.png`
run *ARGS:
    cargo run -- {{ARGS}}

# Interactive picker -> clipboard (most common dev loop)
pick:
    cargo run --quiet -- -r -c

# same, with AWRF_DEBUG=1 stderr diagnostics
pick-debug:
    AWRF_DEBUG=1 cargo run --quiet -- -r -c


# ---- daemon ----

# start the daemon in the foreground (Ctrl-C to stop)
daemon:
    cargo run -- daemon

# kill any running daemon
daemon-kill:
    @pkill -f "[a]wrf daemon" && echo "killed stale daemon" || echo "no daemon running"

# restart the daemon (use after rebuilding - stale daemons serve old code)
daemon-restart: daemon-kill daemon

# check whether a daemon is running and where its socket lives
daemon-status:
    @pgrep -af "[a]wrf daemon" || echo "no daemon process"
    @ls -la "${XDG_RUNTIME_DIR:-/tmp}/awrf.sock" 2>/dev/null || echo "no daemon socket at ${XDG_RUNTIME_DIR:-/tmp}/awrf.sock"


# ---- profiling ----

# sampling profiler (samply). Pass-through args, e.g. `just profile -r -c`
profile *ARGS: profile-build
    samply record ./target/release-debug/awrf {{ARGS}}

# samply on the common dev path (picker -> clipboard)
profile-pick: profile-build
    samply record ./target/release-debug/awrf -r -c

# samply on a no-flag full-desktop capture -> file
profile-shoot: profile-build
    samply record ./target/release-debug/awrf -o /tmp/snap-profile.png

# samply on an explicit-region capture. e.g. `just profile-region "0,0 1920x1080"`
profile-region RECT: profile-build
    samply record ./target/release-debug/awrf -r "{{RECT}}" -o /tmp/snap-profile.png

# cold-start end-to-end latency (no daemon - full process spin-up each run)
bench-cold: release
    hyperfine --warmup 2 --runs 10 './target/release/awrf -o /tmp/snap-bench.png'

# daemon hot-path latency. Spins up a fresh daemon, benches against it, kills it
bench-daemon: release
    #!/usr/bin/env bash
    set -euo pipefail
    just daemon-kill >/dev/null 2>&1 || true
    ./target/release/awrf daemon &
    daemon_pid=$!
    trap "kill $daemon_pid 2>/dev/null || true" EXIT
    sleep 0.3
    hyperfine --warmup 2 --runs 10 './target/release/awrf -o /tmp/snap-bench.png'

# full benchmark sweep (one-shot + daemon, 5 capture shapes each). uses
# release-debug so the `[prof] ...` per-request breakdown lines show up
bench-table: profile-build
    ./bench.sh


# ---- misc ----

# install to ~/.cargo/bin
install:
    cargo install --path .

# wipe build artifacts
clean:
    cargo clean
