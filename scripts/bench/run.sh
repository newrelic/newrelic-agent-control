#!/usr/bin/env bash
# Runs the Agent Control benchmark on this Linux host and writes bench-results/report.md.
#
# Run it on a dedicated machine: Agent Control is started against its real system directories
# (/etc/newrelic-agent-control, /var/lib/newrelic-agent-control, /var/log/newrelic-agent-control),
# which the benchmark refuses to touch if they already hold data unless FORCE=1.
#
# Settings (environment):
#   AGENTS       sub-agent counts, default 0,1,5,10,50
#   RUNS         repetitions of the latency scenarios, default 3
#   IDLE_RUNS    repetitions of the idle-cost scenario, default 3
#   IDLE_SECS    idle CPU window in seconds, default 30
#   CHURN_PUSHES config pushes per churn run, default 10
#   TARGET       Rust target of the Agent Control binary, default <arch>-unknown-linux-musl
#   OUT          results directory, default bench-results
#   FORCE=1      delete existing Agent Control data instead of refusing to start
set -euo pipefail

if [ "$(uname -s)" != "Linux" ]; then
    echo "The on-host benchmark only runs on Linux" >&2
    exit 1
fi

AGENTS="${AGENTS:-0,1,5,10,50}"
RUNS="${RUNS:-3}"
IDLE_RUNS="${IDLE_RUNS:-3}"
IDLE_SECS="${IDLE_SECS:-30}"
CHURN_PUSHES="${CHURN_PUSHES:-10}"
TARGET="${TARGET:-$(uname -m)-unknown-linux-musl}"
OUT="${OUT:-bench-results}"

force=()
if [ "${FORCE:-}" = "1" ]; then
    force=(--force)
fi
as_root=()
if [ "$(id -u)" -ne 0 ]; then
    as_root=(sudo)
fi

if pgrep -x "newrelic-agent-" >/dev/null; then
    echo "An Agent Control process is already running; stop it before benchmarking" >&2
    exit 1
fi

cargo build --release --bin newrelic-agent-control --target "$TARGET"
cargo build --release -p ac-bench

repo_target="${CARGO_TARGET_DIR:-target}"
ac_bench="$repo_target/release/ac-bench"
ac_binary="$repo_target/$TARGET/release/newrelic-agent-control"

"${as_root[@]}" rm -rf "$OUT"
mkdir -p "$OUT"

# Latency profile: 1s is the smallest OpAMP poll interval Agent Control accepts, so push to
# apply latencies include up to one interval of waiting.
"${as_root[@]}" "$ac_bench" run --binary "$ac_binary" --scenario all --agents "$AGENTS" \
    --runs "$RUNS" --poll-interval 1s --idle-secs 5 --churn-pushes "$CHURN_PUSHES" \
    --out "$OUT/latency" "${force[@]}"

# Idle profile: production default poll interval (30s), longer CPU window.
"${as_root[@]}" "$ac_bench" run --binary "$ac_binary" --scenario launch --agents "$AGENTS" \
    --runs "$IDLE_RUNS" --poll-interval 30s --idle-secs "$IDLE_SECS" \
    --out "$OUT/idle" "${force[@]}"

# The benchmark ran as root; give the results back to the current user.
"${as_root[@]}" chown -R "$(id -u):$(id -g)" "$OUT"

{
    echo "# Agent Control benchmark results"
    echo
    echo "## Latency profile"
    "$ac_bench" report --dir "$OUT/latency"
    echo
    echo "## Idle profile"
    "$ac_bench" report --dir "$OUT/idle"
} > "$OUT/report.md"

echo "Report written to $OUT/report.md"
