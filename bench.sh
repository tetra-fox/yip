#!/usr/bin/env bash
# yip against grim and wayshot, with yip's per-phase timings
#
# the rect defaults fit three 3840x2160 monitors side by side at scale 1.67
#
# usage:
#   nix develop --command bash bench.sh         # in-tree, with dev shell
#   BIN=./target/debug/yip bash bench.sh       # another build
#   TINY_RECT="100,100 200x200" bash bench.sh   # custom region rect (logical)
#   SKIP_OTHERS=1 bash bench.sh                 # yip only, no grim/wayshot

set -euo pipefail
cd "$(dirname "$0")"

BIN=${BIN:-./target/release/yip}
WARMUP=${WARMUP:-3}
RUNS=${RUNS:-20}

# logical coords, "X,Y WxH", for yip's -r and grim's and wayshot's -g
TINY_RECT=${TINY_RECT:-"96,120 180x120"}
MEDIUM_RECT=${MEDIUM_RECT:-"96,120 1150x647"}
CROSS_RECT=${CROSS_RECT:-"1893,120 958x647"}

# an empty SINGLE_OUTPUT skips the single-display rows for grim and wayshot
SINGLE_DISPLAY=${SINGLE_DISPLAY:-0}
SINGLE_OUTPUT=${SINGLE_OUTPUT:-DP-1}

OUT=/tmp/yip-bench-snap.png
ONESHOT_LOG=/tmp/yip-bench-oneshot.log
DAEMON_LOG=/tmp/yip-bench-daemon.log
WAYSHOT_HARNESS=/tmp/yip-bench-wayshot.sh

if [[ ! -x $BIN ]]; then
    echo "bench.sh: $BIN not built (just release builds the default)" >&2
    exit 1
fi

GRIM_BIN=${GRIM_BIN:-$(command -v grim 2>/dev/null || true)}
WAYSHOT_BIN=${WAYSHOT_BIN:-$(command -v wayshot 2>/dev/null || true)}
export WAYSHOT_BIN

HAS_GRIM=0
HAS_WAYSHOT=0
[[ -n $GRIM_BIN    && -z ${SKIP_OTHERS:-} ]] && HAS_GRIM=1
[[ -n $WAYSHOT_BIN && -z ${SKIP_OTHERS:-} ]] && HAS_WAYSHOT=1

# wayshot hangs at exit on nvidia's driver, so it's killed once its file
# stops growing for 15 ms
cat > "$WAYSHOT_HARNESS" <<'EOF'
#!/usr/bin/env bash
out=$1; shift
rm -f "$out"
"${WAYSHOT_BIN:-wayshot}" "$@" "$out" &
pid=$!
prev=0
stable=0
while kill -0 "$pid" 2>/dev/null; do
    sz=$(stat -c%s "$out" 2>/dev/null || echo 0)
    if (( sz > 0 && sz == prev )); then
        ((stable++))
        if (( stable >= 3 )); then
            kill "$pid" 2>/dev/null || true
            break
        fi
    else
        stable=0
        prev=$sz
    fi
    sleep 0.005
done
wait "$pid" 2>/dev/null || true
EOF
chmod +x "$WAYSHOT_HARNESS"

# debug level turns on the phase spans, whose close lines carry the timings
PHASE_LOG=yip=debug

# a phase is a direct child of the `screenshot` or `request` span. the root
# span is `total`
avg_prof() {
    local log=$1
    LC_ALL=C awk -v runs="$RUNS" '
        / close time\.busy=/ {
            n = split($2, scope, ":")
            if (scope[1] != "screenshot" && scope[1] != "request") next
            if (n == 2) key = "total"
            else if (n == 3) key = scope[2]
            else next
            match($0, /time\.busy=[0-9.]+/)
            val = substr($0, RSTART + 10, RLENGTH - 10)
            unit = substr($0, RSTART + RLENGTH)
            sub(/ .*/, "", unit)
            if (unit == "ns") val /= 1e6
            else if (unit == "s") val *= 1e3
            else if (unit != "ms") val /= 1e3
            cur[key] = val
            if (key == "total") {
                total++
                for (k in cur) { run[total, k] = cur[k]; seen[k] = 1 }
                delete cur
            }
        }
        END {
            first = total - runs + 1
            if (first < 1) first = 1
            order = "connect outputs plan prewarm capture encode finish total"
            split(order, keys, " ")
            out = ""
            for (i = 1; i <= length(keys); i++) {
                k = keys[i]
                if (!(k in seen)) continue
                sum = 0
                for (r = first; r <= total; r++) sum += run[r, k]
                out = out sprintf("%s=%.2f ", k, sum / (total - first + 1))
            }
            print out "n=" (total - first + 1)
        }
    ' "$log"
}

# the commands carry quoting and redirects, and hyperfine 2 runs no shell by default
measure() {
    local cmd=$1 json mean stddev
    json=$(mktemp)
    hyperfine --shell=default --warmup "$WARMUP" --runs "$RUNS" -i --export-json "$json" "$cmd" >/dev/null 2>&1
    read -r mean stddev < <(jq -r '.results[0].summary.time_wall_clock | "\(.mean * 1000) \((.stddev // 0) * 1000)"' "$json")
    rm -f "$json"
    printf "%.1f ± %.1f ms\n" "$mean" "$stddev"
}

declare -A SUMMARY
ROWS=("full-desktop" "single-4k" "region-tiny" "region-medium" "region-cross-seam")

row_label() {
    case $1 in
        full-desktop)       echo "full-desktop (3x4k stitch)" ;;
        single-4k)          echo "single display (-d $SINGLE_DISPLAY)" ;;
        region-tiny)        echo "region: tiny ($TINY_RECT logical)" ;;
        region-medium)      echo "region: medium ($MEDIUM_RECT logical)" ;;
        region-cross-seam)  echo "region: cross-seam ($CROSS_RECT logical)" ;;
    esac
}

# a running daemon would serve the one-shot rows. stopping it through the
# binary spares the clipboard-serve helper
stop_daemon() {
    "$BIN" daemon stop >/dev/null 2>&1 || true
}

bench_yip_oneshot() {
    local row=$1
    local yip_args=$2
    stop_daemon
    : > "$ONESHOT_LOG"
    local t
    t=$(measure "RUST_LOG=$PHASE_LOG $BIN $yip_args -o $OUT 2>>$ONESHOT_LOG")
    SUMMARY[$row\|yip-oneshot]=$t
    printf "  yip one-shot   %s   prof: %s\n" "$t" "$(avg_prof "$ONESHOT_LOG")"
}

bench_yip_daemon() {
    local row=$1
    local yip_args=$2
    stop_daemon
    : > "$DAEMON_LOG"
    RUST_LOG=$PHASE_LOG "$BIN" daemon start >>"$DAEMON_LOG" 2>&1 &
    local dpid=$!
    sleep 2.5
    local t
    t=$(measure "$BIN $yip_args -o $OUT")
    kill "$dpid" 2>/dev/null || true
    wait "$dpid" 2>/dev/null || true
    SUMMARY[$row\|yip-daemon]=$t
    printf "  yip daemon     %s   prof: %s\n" "$t" "$(avg_prof "$DAEMON_LOG")"
}

bench_grim_default() {
    local row=$1
    local grim_args=$2
    local t
    t=$(measure "$GRIM_BIN $grim_args $OUT")
    SUMMARY[$row\|grim-default]=$t
    printf "  grim default    %s\n" "$t"
}

bench_grim_fast() {
    local row=$1
    local grim_args=$2
    local t
    t=$(measure "$GRIM_BIN -l 1 $grim_args $OUT")
    SUMMARY[$row\|grim-fast]=$t
    printf "  grim -l 1       %s\n" "$t"
}

bench_wayshot() {
    local row=$1
    local wayshot_args=$2
    local t
    t=$(measure "$WAYSHOT_HARNESS $OUT $wayshot_args")
    SUMMARY[$row\|wayshot]=$t
    printf "  wayshot         %s\n" "$t"
}

run_row() {
    local row=$1
    local yip_args=$2
    local grim_args=$3
    local wayshot_args=$4

    echo "=== $(row_label "$row") ==="
    bench_yip_oneshot "$row" "$yip_args"
    bench_yip_daemon  "$row" "$yip_args"
    (( HAS_GRIM ))    && bench_grim_default "$row" "$grim_args"
    (( HAS_GRIM ))    && bench_grim_fast    "$row" "$grim_args"
    (( HAS_WAYSHOT )) && bench_wayshot      "$row" "$wayshot_args"
    echo
}

print_summary() {
    local tools=("wayshot" "grim-default" "grim-fast" "yip-oneshot" "yip-daemon")
    local headers=("wayshot" "grim default" "grim \`-l 1\`" "yip one-shot" "**yip daemon**")

    echo "## summary"
    echo
    printf "| %-44s |" "operation"
    for h in "${headers[@]}"; do printf " %-14s |" "$h"; done
    printf "\n"
    printf "| %s |" "$(printf '%.0s-' {1..44})"
    for _ in "${tools[@]}"; do printf " %s |" "$(printf '%.0s-' {1..14})"; done
    printf "\n"
    for row in "${ROWS[@]}"; do
        printf "| %-44s |" "$(row_label "$row")"
        for t in "${tools[@]}"; do
            local v=${SUMMARY[$row\|$t]:-"-"}
            if [[ $t == yip-daemon && $v != "-" ]]; then v="**$v**"; fi
            printf " %-14s |" "$v"
        done
        printf "\n"
    done
}

trap 'stop_daemon; rm -f "$WAYSHOT_HARNESS"' EXIT

echo "tools detected: yip$( ((HAS_GRIM))    && echo , grim)$( ((HAS_WAYSHOT)) && echo , wayshot)"
echo

run_row full-desktop      ""                       ""                       ""
run_row single-4k         "-d $SINGLE_DISPLAY"     "-o $SINGLE_OUTPUT"      "-o $SINGLE_OUTPUT"
run_row region-tiny       "-r \"$TINY_RECT\""      "-g \"$TINY_RECT\""      "-g \"$TINY_RECT\""
run_row region-medium     "-r \"$MEDIUM_RECT\""    "-g \"$MEDIUM_RECT\""    "-g \"$MEDIUM_RECT\""
run_row region-cross-seam "-r \"$CROSS_RECT\""     "-g \"$CROSS_RECT\""     "-g \"$CROSS_RECT\""

print_summary
