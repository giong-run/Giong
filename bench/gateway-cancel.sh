#!/usr/bin/env bash
# B8: how soon a real engine stops generating, and frees its slot, after a
# client goes away mid-stream, directly and through giong-gateway.
#
#   bench/gateway-cancel.sh MODEL.gguf
#
# One llama-server (LLAMA_SERVER, default on PATH; ENGINE_CPUS, one slot) and
# the gateway in front of it (bench/gateway's gw, one worker, GW_CPU). The
# client (bench/gateway/cancel_client.py) asks for a 4,000-token answer,
# reads until the first text, resets the connection, then asks the engine's
# `GET /slots` every millisecond until its slot is idle. REQUESTS such
# requests per API and path, ROUNDS rounds in rotating order.
#
# raw.txt holds one line per request, summary.md the medians.
# Results: bench/results/gateway/<date>-cancel.
set -euo pipefail
cd "$(dirname "$0")"

MODEL=$(realpath "$1")
LLAMA_SERVER=${LLAMA_SERVER:-llama-server}
OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-cancel}
ROUNDS=${ROUNDS:-3}
REQUESTS=${REQUESTS:-10}
ENGINE_CPUS=${ENGINE_CPUS:-0-2}
ENGINE_THREADS=${ENGINE_THREADS:-3}
GW_CPU=${GW_CPU:-3}
CLIENT_CPU=${CLIENT_CPU:-3}
GW_PORT=${GW_PORT:-18150}
ENGINE_PORT=${ENGINE_PORT:-18151}
mkdir -p "$OUT"
RAW="$OUT/raw.txt"
: >"$RAW"

(cd gateway && cargo build -q --release)
BIN=gateway/target/release

PIDS=()
stop() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
  for p in "${PIDS[@]}"; do wait "$p" 2>/dev/null || true; done
  PIDS=()
}
trap stop EXIT

{
  echo "date=$(date -u +%Y-%m-%dT%H:%MZ) kernel=$(uname -r) cpus=$(nproc)"
  echo "cpu=$(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs)"
  echo "model=$(basename "$MODEL") bytes=$(stat -c %s "$MODEL")"
  echo "llama_server=$("$LLAMA_SERVER" --version 2>&1 | grep -m1 version)"
  echo "giong=$(git -C .. rev-parse --short HEAD)"
} >"$OUT/env.txt"

taskset -c "$ENGINE_CPUS" "$LLAMA_SERVER" -m "$MODEL" --host 127.0.0.1 --port "$ENGINE_PORT" \
  -t "$ENGINE_THREADS" --parallel 1 -c 8192 >"$OUT/engine.log" 2>&1 &
PIDS+=($!)
taskset -c "$GW_CPU" "$BIN/gw" "$GW_PORT" 1 "http://127.0.0.1:$ENGINE_PORT" 1 &
PIDS+=($!)
for _ in $(seq 1 600); do
  curl -sf "http://127.0.0.1:$ENGINE_PORT/health" >/dev/null 2>&1 && break
  sleep 0.1
done

TARGETS=(direct gateway)
for round in $(seq 1 "$ROUNDS"); do
  for k in 0 1; do
    target=${TARGETS[$(((k + round) % 2))]}
    port=$ENGINE_PORT
    [ "$target" = gateway ] && port=$GW_PORT
    for api in openai anthropic; do
      taskset -c "$CLIENT_CPU" python3 -I gateway/cancel_client.py "127.0.0.1:$port" \
        "127.0.0.1:$ENGINE_PORT" "$api" "$REQUESTS" |
        sed "s/^/target=$target api=$api round=$round /" | tee -a "$RAW"
    done
  done
done
stop

python3 - "$OUT" <<'PY'
import statistics, sys
out = sys.argv[1]
rows = [dict(kv.split("=", 1) for kv in l.split()) for l in open(f"{out}/raw.txt") if l.strip()]
env = open(f"{out}/env.txt").read().strip().replace("\n", "; ")
s = open(f"{out}/summary.md", "w")
s.write(f"# Slot freed after a client goes away (B8)\n\n{env}\n\nTimes in ms, over every request.\n\n")
s.write("| API | path | requests | still busy after 30 s | p50 | p90 | max |\n|---|---|---|---|---|---|---|\n")
for api in ["openai", "anthropic"]:
    for t in ["direct", "gateway"]:
        r = [x for x in rows if x["api"] == api and x["target"] == t]
        done = sorted(float(x["freed_us"]) / 1000 for x in r if x["timed_out"] == "0")
        stuck = sum(x["timed_out"] == "1" for x in r)
        if done:
            s.write(f"| {api} | {t} | {len(r)} | {stuck} | {statistics.median(done):.1f} | "
                    f"{done[int(len(done) * 0.9) - 1 if len(done) > 1 else 0]:.1f} | {done[-1]:.1f} |\n")
        else:
            s.write(f"| {api} | {t} | {len(r)} | {stuck} | - | - | - |\n")
s.close()
print(open(f"{out}/summary.md").read())
PY
