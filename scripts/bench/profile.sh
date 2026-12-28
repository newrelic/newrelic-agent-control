#!/usr/bin/env bash
# Profiles Agent Control while the ac-bench churn scenario keeps it busy.
#
# Usage: scripts/bench/profile.sh <perf|heap> [AGENTS]
#   perf  CPU profile with `perf record` (needs perf; builds with frame pointers); writes
#         perf-top.txt and, when `inferno` is installed, flame.svg
#   heap  allocation profile with dhat; writes dhat-heap.json and heap-top.txt
#
# Settings (environment): TARGET (default <arch>-unknown-linux-musl), OUT (default bench-results),
# CHURN_PUSHES (default 20), FORCE=1 to wipe existing Agent Control data.
# Same machine requirements as scripts/bench/run.sh.
set -euo pipefail

script_dir="$(cd "$(dirname "$0")" && pwd)"
mode="${1:?usage: profile.sh <perf|heap> [AGENTS]}"
agents="${2:-50}"
TARGET="${TARGET:-$(uname -m)-unknown-linux-musl}"
OUT="${OUT:-bench-results}/profile-$mode"
CHURN_PUSHES="${CHURN_PUSHES:-20}"
base="${CARGO_TARGET_DIR:-target}"

as_root=()
if [ "$(id -u)" -ne 0 ]; then
    as_root=(sudo)
fi
force=()
if [ "${FORCE:-}" = "1" ]; then
    force=(--force)
fi

if pgrep -x "newrelic-agent-" >/dev/null; then
    echo "An Agent Control process is already running; stop it before benchmarking" >&2
    exit 1
fi

cargo build --release -p ac-bench
ac_bench="$(realpath "$base")/release/ac-bench"

case "$mode" in
perf)
    CARGO_TARGET_DIR="$base/profile-perf" RUSTFLAGS="-C force-frame-pointers=yes" \
        cargo build --profile release-debug --bin newrelic-agent-control --target "$TARGET"
    ;;
heap)
    CARGO_TARGET_DIR="$base/profile-heap" \
        cargo build --profile release-debug --bin newrelic-agent-control --target "$TARGET" \
        --features dhat-heap
    ;;
*)
    echo "unknown mode $mode" >&2
    exit 1
    ;;
esac
ac_binary="$(realpath "$base")/profile-$mode/$TARGET/release-debug/newrelic-agent-control"

"${as_root[@]}" rm -rf "$OUT"
mkdir -p "$OUT"
cd "$OUT"

# dhat writes dhat-heap.json to the working directory of the Agent Control process.
"${as_root[@]}" "$ac_bench" run --binary "$ac_binary" --scenario churn --agents "$agents" \
    --runs 1 --churn-pushes "$CHURN_PUSHES" --poll-interval 1s --out run "${force[@]}" &
bench_pid=$!

if [ "$mode" = "perf" ]; then
    # Wait for Agent Control to start, then sample it until it exits.
    ac_pid=""
    for _ in $(seq 1 600); do
        # `pgrep -f` would also match ac-bench, whose command line names the binary. The kernel
        # keeps only the first 15 characters of a process name.
        ac_pid="$(pgrep -n -x "newrelic-agent-" || true)"
        [ -n "$ac_pid" ] && break
        sleep 0.1
    done
    [ -n "$ac_pid" ] || { echo "Agent Control did not start" >&2; exit 1; }
    "${as_root[@]}" perf record -F 2999 -g -p "$ac_pid" -o perf.data >/dev/null 2>&1 || true
fi

wait "$bench_pid"
"${as_root[@]}" chown -R "$(id -u):$(id -g)" .

if [ "$mode" = "perf" ]; then
    perf report -i perf.data --stdio --no-children --percent-limit 0.5 -g none \
        --sort sym > perf-top.txt 2>/dev/null
    if command -v inferno-flamegraph >/dev/null; then
        perf script -i perf.data 2>/dev/null | inferno-collapse-perf \
            | inferno-flamegraph > flame.svg
    fi
    echo "CPU profile: $OUT/perf-top.txt"
else
    python3 "$script_dir/dhat-top.py" dhat-heap.json > heap-top.txt
    echo "Heap profile: $OUT/heap-top.txt (open dhat-heap.json in the DHAT viewer for detail)"
fi
