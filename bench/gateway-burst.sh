#!/usr/bin/env bash
# One API key sends 10,000 requests at once while five others go on as
# usual: what becomes of the five, with giong-gateway's queue first come,
# first served (QueueOrder::Fifo) and fair by key (QueueOrder::FairByKey),
# against the five alone. The queue is the default one (256 requests wait,
# at most 30 s), so the burst fills it.
#
#   bench/gateway-burst.sh MODEL.gguf
#
# Method
#   * One llama-server (ENGINE_CPUS, ENGINE_THREADS threads, SLOTS slots)
#     for the whole run; giong-gateway in front (GW_CPU), with six API keys
#     and nothing else configured, started fresh for each run.
#   * NORMAL clients (bench/gateway's streams, CLIENT_CPU), each with its
#     own key, open loop (Poisson) at NORMAL_RATE requests a second of
#     NORMAL_WORDS words asking for NORMAL_TOKENS tokens, every prompt its
#     own, measured for RUN_SECONDS after WARMUP.
#   * When the measured time starts, one more client (on ENGINE_CPUS, so
#     that its 10,000 connections do not take the other clients' CPU; the
#     engine loses some of its own for that moment) sends BURST requests at
#     once with a sixth key, each of BURST_WORDS words asking for
#     BURST_TOKENS tokens, on a connection each. Runs: alone (no burst),
#     fifo, fair_by_key; ROUNDS rounds, the order rotating.
#   * Reported for the five keys together: answers, requests refused or
#     timed out (errors), and time to first token and whole answer from
#     when each request was due (each percentile: the median of the five
#     keys, and the worst of them); for the burst key: answers and errors.
#
# Raw lines in raw.txt, the table in summary.md. Results:
# bench/results/gateway/<date>-burst.
set -euo pipefail
cd "$(dirname "$0")"

MODEL=$(realpath "$1")
LLAMA_SERVER=${LLAMA_SERVER:-llama-server}
OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-burst}
ROUNDS=${ROUNDS:-3}
SLOTS=${SLOTS:-4}
RUN_SECONDS=${RUN_SECONDS:-60}
WARMUP=${WARMUP:-15}
NORMAL=${NORMAL:-5}
NORMAL_RATE=${NORMAL_RATE:-0.5}
NORMAL_WORDS=${NORMAL_WORDS:-50}
NORMAL_TOKENS=${NORMAL_TOKENS:-32}
NORMAL_CONNS=${NORMAL_CONNS:-64}
BURST=${BURST:-10000}
BURST_WORDS=${BURST_WORDS:-600}
BURST_TOKENS=${BURST_TOKENS:-128}
ENGINE_CPUS=${ENGINE_CPUS:-0-1}
ENGINE_THREADS=${ENGINE_THREADS:-2}
GW_CPU=${GW_CPU:-2}
CLIENT_CPU=${CLIENT_CPU:-3}
ENGINE_PORT=${ENGINE_PORT:-18601}
GW_PORT=${GW_PORT:-18700}
mkdir -p "$OUT"
# A connection for each request of the burst.
ulimit -n "$((BURST + 4096))" 2>/dev/null || true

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
KEYS="\"$(digest sk-burst)\""
for n in $(seq 1 "$NORMAL"); do
  KEYS="$KEYS, \"$(digest "sk-normal-$n")\""
done
for order in fifo fair_by_key; do
  cat >"$WORK/$order.json" <<JSON
{"api_keys_sha256": [$KEYS],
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
  echo "giong=$(git rev-parse --short HEAD)"
  echo "llama_server=$("$LLAMA_SERVER" --version 2>&1 | grep -m1 version || true)"
  echo "model=$(basename "$MODEL") slots=$SLOTS run_seconds=$RUN_SECONDS warmup=$WARMUP"
  echo "normal keys=$NORMAL rate=$NORMAL_RATE words=$NORMAL_WORDS tokens=$NORMAL_TOKENS conns=$NORMAL_CONNS"
  echo "burst requests=$BURST words=$BURST_WORDS tokens=$BURST_TOKENS"
  echo "queue=default (max_waiting 256, max_wait 30 s) engine_cpus=$ENGINE_CPUS threads=$ENGINE_THREADS"
} >"$OUT/env.txt"

taskset -c "$ENGINE_CPUS" "$LLAMA_SERVER" -m "$MODEL" --host 127.0.0.1 --port "$ENGINE_PORT" \
  -t "$ENGINE_THREADS" --parallel "$SLOTS" -c $((SLOTS * (BURST_WORDS * 2 + BURST_TOKENS + 256))) \
  --metrics >"$OUT/engine.log" 2>&1 &
ENGINE_PID=$!
wait_ready "$ENGINE_PORT" none

RAW="$OUT/raw.txt"
: >"$RAW"
RUNS=(alone fifo fair_by_key)
for round in $(seq 1 "$ROUNDS"); do
  for k in 0 1 2; do
    run=${RUNS[$(((k + round) % 3))]}
    order=$run
    [ "$run" = alone ] && order=fifo
    taskset -c "$GW_CPU" "$GIONG_GATEWAY" --config "$WORK/$order.json" \
      --listen "127.0.0.1:$GW_PORT" >>"$OUT/giong.log" 2>&1 &
    GW_PID=$!
    wait_ready "$GW_PORT" sk-normal-1
    salt="r$round-$run-$RANDOM"
    clients=()
    for n in $(seq 1 "$NORMAL"); do
      taskset -c "$CLIENT_CPU" "$STREAMS" addr="127.0.0.1:$GW_PORT" seconds="$RUN_SECONDS" \
        warmup="$WARMUP" seed="$((round * 100 + n))" key="sk-normal-$n" rate="$NORMAL_RATE" \
        words="$NORMAL_WORDS" tokens="$NORMAL_TOKENS" conns="$NORMAL_CONNS" salt="n$n$salt" \
        >"$WORK/normal-$n.out" &
      clients+=($!)
    done
    if [ "$run" != alone ]; then
      sleep "$WARMUP"
      taskset -c "$ENGINE_CPUS" "$STREAMS" addr="127.0.0.1:$GW_PORT" count="$BURST" conns="$BURST" \
        seconds=1 warmup=0 seed="$round" key=sk-burst words="$BURST_WORDS" tokens="$BURST_TOKENS" \
        salt="b$salt" >"$WORK/burst.out" || true
      echo "round=$round run=$run key=burst $(tail -n 1 "$WORK/burst.out")" | tee -a "$RAW"
    fi
    for n in $(seq 1 "$NORMAL"); do
      wait "${clients[$((n - 1))]}" || true
      echo "round=$round run=$run key=normal-$n $(tail -n 1 "$WORK/normal-$n.out")" | tee -a "$RAW"
    done
    stop_gateway
  done
done

python3 - "$RAW" >"$OUT/summary.md" <<'PY'
import statistics, sys
rows = [dict(kv.split("=", 1) for kv in l.split()) for l in open(sys.argv[1]) if l.strip()]
rounds = sorted({r["round"] for r in rows})
times = ["ttft_p50", "ttft_p99", "e2e_p50", "e2e_p99"]
print("The five keys together, medians over rounds; times in ms, each the median of the five keys and (the worst of them).\n")
print("| run | answers | errors | " + " | ".join(times) + " | burst key: answers | errors |")
print("|---|---|---|" + "---|" * len(times) + "---|---|")
for run in ["alone", "fifo", "fair_by_key"]:
    per_round = []
    for rd in rounds:
        rs = [r for r in rows if r["run"] == run and r["round"] == rd]
        normal = [r for r in rs if r["key"].startswith("normal")]
        burst = [r for r in rs if r["key"] == "burst"]
        if not normal:
            continue
        got = [r for r in normal if int(r["ok"]) > 0]
        cell = {"ok": sum(int(r["ok"]) for r in normal), "errors": sum(int(r["errors"]) for r in normal)}
        for t in times:
            vals = [float(r[t]) for r in got] or [0.0]
            cell[t] = statistics.median(vals)
            cell[t + "_worst"] = max(vals)
        cell["burst_ok"] = sum(int(r["ok"]) for r in burst)
        cell["burst_errors"] = sum(int(r["errors"]) for r in burst)
        per_round.append(cell)
    if not per_round:
        continue
    med = lambda k: statistics.median(c[k] for c in per_round)
    cells = [f"{med('ok'):.0f}", f"{med('errors'):.0f}"]
    cells += [f"{med(t) / 1000:.0f} ({med(t + '_worst') / 1000:.0f})" for t in times]
    cells += ["" if run == "alone" else f"{med('burst_ok'):.0f}", "" if run == "alone" else f"{med('burst_errors'):.0f}"]
    print(f"| {run} | " + " | ".join(cells) + " |")
PY
cat "$OUT/summary.md"
