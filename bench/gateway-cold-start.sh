#!/usr/bin/env bash
# B9: how long the first request for a model waits when the front starts its
# engine (cold start), and when it must stop another model's engine first
# (swap), with giong-gateway (giong serve's gateway) and llama-swap.
#
#   bench/gateway-cold-start.sh
#
# Method
#   * The engine is bench/gateway's mock acting as llama.cpp's server: it
#     listens at once and answers 503 "Loading model" (/health too) for
#     LOAD_MS, then answers. Each LOAD_MS in LOADS is a model that loads in
#     that time; what a front adds on top of it is the measure.
#   * direct: the mock alone, /health asked every 5 ms (the floor: process
#     start plus LOAD_MS plus one request).
#   * giong: the giong-gateway command with two models "a" and "b" in one
#     exclusive group, each a launch of the mock on {port}.
#   * llama-swap (built from its main branch, LLAMA_SWAP): the same two
#     models; it runs one model at a time by default.
#   * Per run (bench/gateway/cold_start.py): the front started fresh, a
#     request for "a" (cold), "a" again (warm), "b" (swap: "a" stopped, then
#     "b" started and loaded), the front's RSS idle and after, then SIGTERM
#     and a count of engines left running.
#   * Targets in an order that rotates each round, ROUNDS rounds; fronts
#     and engines on FRONT_CPUS, the client on CLIENT_CPU.
#
# raw.txt holds one line of key=value per run; summary.md the medians.
# Results: bench/results/gateway/<date>-cold-start.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-cold-start}
ROUNDS=${ROUNDS:-5}
LOADS=${LOADS:-"0 500 2000"}
FRONT_CPUS=${FRONT_CPUS:-0-1}
CLIENT_CPU=${CLIENT_CPU:-3}
PORT=${PORT:-18150}
DIRECT_PORT=${DIRECT_PORT:-18151}
LLAMA_SWAP=${LLAMA_SWAP:?build it: GOBIN=\$PWD go install github.com/mostlygeek/llama-swap@main}
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
RAW="$OUT/raw.txt"
: > "$RAW"
export LOG_DIR="$OUT"

(cd gateway && cargo build -q --release)
(cd .. && cargo build -q --release -p giong-gateway --bin giong-gateway)
MOCK=$(pwd)/gateway/target/release/mock
GW=$(cd .. && pwd)/target/release/giong-gateway
export MOCK

{
    echo "date: $(date -u +%FT%TZ)"
    echo "commit: $(git rev-parse HEAD)"
    echo "kernel: $(uname -r)"
    echo "cpus: $(nproc)"
    echo "llama-swap: $LLAMA_SWAP ($("$LLAMA_SWAP" -version 2>&1 | head -1))"
    echo "llama-swap module: ${LLAMA_SWAP_VERSION:-unknown}"
} > "$OUT/env.txt"

gateway_config() { # LOAD_MS
    local model launch=""
    for model in a b; do
        [ -n "$launch" ] && launch+=","
        launch+="{\"name\":\"$model\",\"backends\":[{\"url\":\"http://127.0.0.1:{port}\",\"engine\":\"llama_cpp\",\"slots\":4,"
        launch+="\"launch\":{\"command\":\"$MOCK\",\"args\":[\"{port}\",\"1\",\"16\",\"0\"],"
        launch+="\"env\":{\"MOCK_LOAD_MS\":\"$1\"},\"exclusive_group\":\"gpu\"}}]}"
    done
    echo "{\"models\":[$launch]}" > "$OUT/gateway-$1.json"
}

swap_config() { # LOAD_MS
    {
        echo "healthCheckTimeout: 60"
        echo "logLevel: warn"
        echo "startPort: 21100"
        echo "models:"
        for model in a b; do
            echo "  $model:"
            echo "    cmd: $MOCK \${PORT} 1 16 0"
            echo "    env: [\"MOCK_LOAD_MS=$1\"]"
            echo "    proxy: http://127.0.0.1:\${PORT}"
        done
    } > "$OUT/llama-swap-$1.yaml"
}

run() { # TARGET LOAD_MS
    local line
    case $1 in
        direct)
            line=$(taskset -c "$CLIENT_CPU" python3 gateway/cold_start.py direct "$MOCK" "$2" "$DIRECT_PORT") ;;
        giong)
            line=$(LOAD_MS=$2 taskset -c "$CLIENT_CPU" python3 gateway/cold_start.py front giong "$PORT" -- \
                taskset -c "$FRONT_CPUS" "$GW" --config "$OUT/gateway-$2.json" --listen "127.0.0.1:$PORT") ;;
        llama-swap)
            line=$(LOAD_MS=$2 taskset -c "$CLIENT_CPU" python3 gateway/cold_start.py front llama-swap "$PORT" -- \
                taskset -c "$FRONT_CPUS" "$LLAMA_SWAP" -config "$OUT/llama-swap-$2.yaml" -listen "127.0.0.1:$PORT") ;;
    esac
    echo "round=$3 $line" | tee -a "$RAW"
}

TARGETS=(direct giong llama-swap)
for load in $LOADS; do
    gateway_config "$load"
    swap_config "$load"
done
for round in $(seq 1 "$ROUNDS"); do
    for load in $LOADS; do
        for i in 0 1 2; do
            run "${TARGETS[$(((i + round) % 3))]}" "$load" "$round"
        done
    done
done

python3 - "$RAW" > "$OUT/summary.md" <<'PY'
import statistics, sys
rows = [dict(kv.split("=", 1) for kv in line.split()) for line in open(sys.argv[1]) if line.strip()]
keys = ["cold_ms", "warm_ms", "swap_ms", "idle_rss_kb", "rss_kb", "engines_left"]
print("| target | load ms | " + " | ".join(keys) + " | runs |")
print("|---|---:|" + "---:|" * len(keys) + "---:|")
seen = []
for r in rows:
    k = (r["target"], int(r["load_ms"]))
    if k not in seen:
        seen.append(k)
for t, load in sorted(seen, key=lambda k: (k[1], k[0])):
    rs = [r for r in rows if r["target"] == t and int(r["load_ms"]) == load]
    cells = []
    for key in keys:
        vals = [float(r[key]) for r in rs if key in r]
        cells.append(f"{statistics.median(vals):.1f}" if vals else "")
    print(f"| {t} | {load} | " + " | ".join(cells) + f" | {len(rs)} |")
PY
cat "$OUT/summary.md"
