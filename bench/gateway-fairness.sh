#!/usr/bin/env bash
# Two API keys share one engine, one sending far more than it can serve:
# how long the other waits, with giong-gateway's queue first come, first
# served (QueueOrder::Fifo) and fair by key (QueueOrder::FairByKey).
#
#   bench/gateway-fairness.sh MODEL.gguf
#
# Method
#   * One llama-server (ENGINE_CPUS, ENGINE_THREADS threads, SLOTS slots)
#     for the whole run; giong-gateway in front (GW_CPU), with two API keys,
#     started fresh for each run with the queue order of that run.
#   * Two clients at once (bench/gateway's streams, CLIENT_CPU), each with
#     its own key, open loop (Poisson), every prompt its own:
#       heavy  HEAVY_RATE requests a second of HEAVY_WORDS words asking for
#              HEAVY_TOKENS tokens: more than the engine serves, so a queue
#              builds up;
#       light  LIGHT_RATE requests a second of LIGHT_WORDS words asking for
#              LIGHT_TOKENS tokens: what an interactive user sends.
#     RUN_SECONDS measured after WARMUP, ROUNDS rounds, the order of the two
#     queue orders rotating. Each client may have more requests in flight
#     (HEAVY_CONNS, LIGHT_CONNS) than ever wait, so every wait measured is
#     the gateway's queue, never a client holding a request back. A run
#     ends when every request due in it is answered, the backlog included.
#   * Reported per run and key: answers, time to first token and whole
#     answer (p50, p99), from when each request was due.
#
# Raw lines in raw.txt, medians in summary.md. Results:
# bench/results/gateway/<date>-fairness.
set -euo pipefail
cd "$(dirname "$0")"

MODEL=$(realpath "$1")
LLAMA_SERVER=${LLAMA_SERVER:-llama-server}
OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-fairness}
ROUNDS=${ROUNDS:-3}
SLOTS=${SLOTS:-4}
RUN_SECONDS=${RUN_SECONDS:-90}
WARMUP=${WARMUP:-15}
HEAVY_RATE=${HEAVY_RATE:-4}
HEAVY_WORDS=${HEAVY_WORDS:-600}
HEAVY_TOKENS=${HEAVY_TOKENS:-128}
LIGHT_RATE=${LIGHT_RATE:-0.5}
LIGHT_WORDS=${LIGHT_WORDS:-50}
LIGHT_TOKENS=${LIGHT_TOKENS:-32}
HEAVY_CONNS=${HEAVY_CONNS:-1024}
LIGHT_CONNS=${LIGHT_CONNS:-256}
ENGINE_CPUS=${ENGINE_CPUS:-0-1}
ENGINE_THREADS=${ENGINE_THREADS:-2}
GW_CPU=${GW_CPU:-2}
CLIENT_CPU=${CLIENT_CPU:-3}
ENGINE_PORT=${ENGINE_PORT:-18601}
GW_PORT=${GW_PORT:-18700}
mkdir -p "$OUT"

(cd gateway && cargo build -q --release --bin streams)
STREAMS=gateway/target/release/streams
if [ -z "${GIONG_GATEWAY:-}" ]; then
  (cd .. && cargo build -q --release -p giong-gateway --bin giong-gateway)
  GIONG_GATEWAY=$(cd .. && cargo metadata --format-version 1 --no-deps |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/release/giong-gateway
fi

WORK=$(mktemp -d)
ENGINE_PID=""
GW_PID=""
stop_gateway() {
  [ -n "$GW_PID" ] && { kill "$GW_PID" 2>/dev/null || true; wait "$GW_PID" 2>/dev/null || true; }
  GW_PID=""
}
trap 'stop_gateway; [ -n "$ENGINE_PID" ] && kill "$ENGINE_PID" 2>/dev/null; rm -rf "$WORK"' EXIT

digest() { printf %s "$1" | sha256sum | cut -d' ' -f1; }
for order in fifo fair_by_key; do
  cat >"$WORK/$order.json" <<JSON
{"queue": {"max_waiting": 100000, "max_wait_ms": 600000},
 "api_keys_sha256": ["$(digest sk-heavy)", "$(digest sk-light)"],
 "models": [{"name": "m", "queue_order": "$order", "backends": [
   {"url": "http://127.0.0.1:$ENGINE_PORT", "engine": "llama_cpp", "slots": $SLOTS}]}]}
JSON
done

wait_ready() { # PORT KEY
  for _ in $(seq 1 1200); do
    curl -sf -m 30 -o /dev/null -H 'content-type: application/json' -H "authorization: Bearer $2" \
      -d '{"model":"m","max_tokens":2,"messages":[{"role":"user","content":"hi"}]}' \
      "http://127.0.0.1:$1/v1/chat/completions" && return 0
    sleep 0.1
  done
  echo "port $1 never answered" >&2
  return 1
}

{
  echo "date=$(date -u +%FT%TZ) kernel=$(uname -r) cpus=$(nproc)"
  echo "cpu=$(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | sed 's/^ //')"
  echo "llama_server=$("$LLAMA_SERVER" --version 2>&1 | grep -m1 version || true)"
  echo "model=$(basename "$MODEL") slots=$SLOTS run_seconds=$RUN_SECONDS warmup=$WARMUP"
  echo "heavy rate=$HEAVY_RATE words=$HEAVY_WORDS tokens=$HEAVY_TOKENS"
  echo "light rate=$LIGHT_RATE words=$LIGHT_WORDS tokens=$LIGHT_TOKENS"
  echo "conns heavy=$HEAVY_CONNS light=$LIGHT_CONNS engine_cpus=$ENGINE_CPUS threads=$ENGINE_THREADS"
} >"$OUT/env.txt"

taskset -c "$ENGINE_CPUS" "$LLAMA_SERVER" -m "$MODEL" --host 127.0.0.1 --port "$ENGINE_PORT" \
  -t "$ENGINE_THREADS" --parallel "$SLOTS" -c $((SLOTS * (HEAVY_WORDS * 2 + HEAVY_TOKENS + 256))) \
  --metrics >"$OUT/engine.log" 2>&1 &
ENGINE_PID=$!
wait_ready "$ENGINE_PORT" none

RAW="$OUT/raw.txt"
: >"$RAW"
ORDERS=(fifo fair_by_key)
for round in $(seq 1 "$ROUNDS"); do
  for k in 0 1; do
    order=${ORDERS[$(((k + round) % 2))]}
    taskset -c "$GW_CPU" "$GIONG_GATEWAY" --config "$WORK/$order.json" \
      --listen "127.0.0.1:$GW_PORT" >>"$OUT/giong.log" 2>&1 &
    GW_PID=$!
    wait_ready "$GW_PORT" sk-light
    salt="r$round-$order-$RANDOM"
    common=(addr="127.0.0.1:$GW_PORT" seconds="$RUN_SECONDS" warmup="$WARMUP" seed="$round")
    taskset -c "$CLIENT_CPU" "$STREAMS" "${common[@]}" key=sk-heavy rate="$HEAVY_RATE" \
      words="$HEAVY_WORDS" tokens="$HEAVY_TOKENS" conns="$HEAVY_CONNS" salt="h$salt" >"$WORK/heavy.out" &
    heavy=$!
    taskset -c "$CLIENT_CPU" "$STREAMS" "${common[@]}" key=sk-light rate="$LIGHT_RATE" \
      words="$LIGHT_WORDS" tokens="$LIGHT_TOKENS" conns="$LIGHT_CONNS" salt="l$salt" >"$WORK/light.out"
    # The heavy key's backlog is not waited out: its client stops at the
    # end of its schedule plus what it has in flight.
    wait "$heavy" || true
    for who in heavy light; do
      echo "round=$round order=$order key=$who $(tail -n 1 "$WORK/$who.out")" | tee -a "$RAW"
    done
    stop_gateway
  done
done

python3 - "$RAW" >"$OUT/summary.md" <<'PY'
import statistics, sys
rows = [dict(kv.split("=", 1) for kv in l.split()) for l in open(sys.argv[1]) if l.strip()]
keys = ["ok", "errors", "ttft_p50", "ttft_p90", "ttft_p99", "e2e_p50", "e2e_p99"]
print("Medians over rounds; times in ms.\n")
print("| queue order | key | " + " | ".join(keys) + " |")
print("|---|---|" + "---|" * len(keys))
for order in ["fifo", "fair_by_key"]:
    for who in ["light", "heavy"]:
        rs = [r for r in rows if r["order"] == order and r["key"] == who]
        if not rs:
            continue
        cells = []
        for k in keys:
            v = statistics.median(float(r.get(k, 0)) for r in rs)
            cells.append(f"{v / 1000:.0f}" if k.startswith(("ttft", "e2e")) else f"{v:.0f}")
        print(f"| {order} | {who} | " + " | ".join(cells) + " |")
PY
cat "$OUT/summary.md"
