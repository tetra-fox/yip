# recipe arguments reach the shell as "$@", so a quoted `-r "0,0 100x100"` stays one word
set positional-arguments

default:
    @just --list

# dev build (target/debug/yip)
build:
    cargo build

# release build (target/release/yip)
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

# bindgen makes the ffmpeg bindings from the linux headers, whose layouts don't match the windows
# target, so yip-rec stays out. the linux lint run never compiles cfg(windows) code

# lint the windows build, without recording
check-windows:
    cargo clippy --workspace --exclude yip-rec {{ windows_target }} -- -D warnings

# the gate ci.yml runs on main and on pull requests
ci: lint test check-windows

fmt:
    cargo fmt --all

# cut the embedded ui font down to the characters the ui draws. re-run after a ui string gains one
subset-font:
    nix shell nixpkgs#python3Packages.fonttools --command pyftsubset "$(nix build nixpkgs#dejavu_fonts --no-link --print-out-paths)/share/fonts/truetype/DejaVuSans.ttf" --text='0123456789:.,x- CTRLOSP' --layout-features='' --drop-tables+=kern --output-file=crates/yip-render/assets/fonts/DejaVuSans-subset.ttf

# pass-through. e.g. `just run -r "0,0 100x100" -o /tmp/snap.png`
run *ARGS:
    cargo run -- "$@"

# interactive picker -> clipboard (most common dev loop)
pick:
    cargo run --quiet -- -i -c

# same, with debug-level tracing on stderr
pick-debug:
    cargo run --quiet -- -i -c -vv

# interactive record -> /tmp/yip-<timestamp>.mp4, ctrl-c or the panel's stop saves.
# extra flags pass through to `yip rec` (just rec --audio)
rec *args:
    cargo run --quiet -- rec -o "/tmp/yip-%Y%m%d-%H%M%S.mp4" "$@"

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
    -@cargo run --quiet -- daemon status

# samply with pass-through args, e.g. `just profile -r "0,0 1920x1080" -c`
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

# daemon hot-path latency against a fresh daemon, stopped afterwards
bench-daemon: release
    #!/usr/bin/env bash
    set -euo pipefail
    ./target/release/yip daemon stop >/dev/null 2>&1
    ./target/release/yip daemon start &
    daemon_pid=$!
    trap "kill $daemon_pid 2>/dev/null || true" EXIT
    sleep 0.3
    hyperfine --warmup 2 --runs 10 './target/release/yip -o /tmp/snap-bench.png'

# benchmark sweep against grim and wayshot, with yip's per-phase timings
bench-table: release
    ./bench.sh

# install to ~/.cargo/bin
install:
    cargo install --path crates/yip

clean:
    cargo clean
