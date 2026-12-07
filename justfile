# recipe arguments reach the shell as "$@", so a quoted `-r "0,0 100x100"` stays one word
set positional-arguments

default:
    @just --list

# dev build (target/debug/yip)
build:
    cargo build

# release build (LTO, codegen-units=1, strip)
release:
    cargo build --release

# release codegen with debug symbols, for samply / cargo-flamegraph
profile-build:
    cargo build --profile release-debug

test:
    cargo test --workspace

lint:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings

windows_target := "--target x86_64-pc-windows-gnu --no-default-features --all-targets"

# the windows port as it builds for windows, without recording: bindgen makes the ffmpeg bindings
# from the linux headers, whose layouts don't match the windows target. the capture backends are
# held to the lint set too, since the linux lint run never compiles them
check-windows:
    cargo check --workspace --exclude yip-rec {{ windows_target }}
    cargo clippy -p yip-capture {{ windows_target }} -- -D warnings

# the gate for every push; ci.yml runs it
ci: lint test check-windows

fmt:
    cargo fmt --all

# pass-through. e.g. `just run -r "0,0 100x100" -o /tmp/snap.png`
run *ARGS:
    cargo run -- "$@"

# interactive picker -> clipboard (most common dev loop)
pick:
    cargo run --quiet -- -i -c

# same, with debug-level tracing on stderr
pick-debug:
    cargo run --quiet -- -i -c -vv

# start the daemon in the foreground (Ctrl-C to stop)
daemon:
    cargo run -- daemon start

# stop the running daemon
daemon-stop:
    cargo run --quiet -- daemon stop

# restart the daemon (use after rebuilding - stale daemons serve old code)
daemon-restart: daemon-stop daemon

# check whether a daemon is running and where its socket lives
daemon-status:
    @pgrep -af "[y]ip daemon" || echo "no daemon process"
    @ls -la "${XDG_RUNTIME_DIR:-/tmp}/yip.sock" 2>/dev/null || ls -la "/tmp/yip-$(id -u).sock" 2>/dev/null || echo "no daemon socket"

# sampling profiler (samply). Pass-through args, e.g. `just profile -r -c`
profile *ARGS: profile-build
    samply record ./target/release-debug/yip "$@"

# samply on the common dev path (picker -> clipboard)
profile-pick: profile-build
    samply record ./target/release-debug/yip -i -c

# samply on a no-flag full-desktop capture -> file
profile-shoot: profile-build
    samply record ./target/release-debug/yip -o /tmp/snap-profile.png

# samply on an explicit-region capture. e.g. `just profile-region "0,0 1920x1080"`
profile-region RECT: profile-build
    samply record ./target/release-debug/yip -r "{{ RECT }}" -o /tmp/snap-profile.png

# cold-start end-to-end latency (no daemon - full process spin-up each run)
bench-cold: release
    hyperfine --warmup 2 --runs 10 './target/release/yip -o /tmp/snap-bench.png'

# daemon hot-path latency. Spins up a fresh daemon, benches against it, stops it
bench-daemon: release
    #!/usr/bin/env bash
    set -euo pipefail
    # fails when no daemon is running, which is the state wanted
    ./target/release/yip daemon stop >/dev/null 2>&1 || true
    ./target/release/yip daemon start &
    daemon_pid=$!
    trap "kill $daemon_pid 2>/dev/null || true" EXIT
    sleep 0.3
    hyperfine --warmup 2 --runs 10 './target/release/yip -o /tmp/snap-bench.png'

# full benchmark sweep (one-shot + daemon, 5 capture shapes each). uses
# release-debug so the `[prof] ...` per-request breakdown lines show up
bench-table: profile-build
    ./bench.sh

# install to ~/.cargo/bin
install:
    cargo install --path crates/yip

clean:
    cargo clean
