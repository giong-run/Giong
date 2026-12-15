#!/usr/bin/env bash
# How giong-gateway's routing policies serve agents on several engines that
# each keep a prompt cache: time to the first token, and how much of each
# prompt an engine already held.
#
#   bench/gateway-routing.sh
#
# Method
#   * ENGINES mock engines with a prompt cache (bench/gateway/src/bin/kvengine.rs,
#     SLOTS slots each, as llama.cpp's slots): an engine "reads" the part of a
#     prompt past the longest start it shares with one of the last CACHE
#     prompts it read (a prefix cache, as vLLM, SGLang and llama.cpp's
#     --cache-ram keep), PREFILL_US_PER_KB per KiB, one read at a time per
#     engine, then streams TOKENS events GAP_US apart.
#     The defaults stand for a local engine about a hundred times faster than
#     a real one, so a run takes seconds: what matters is the ratio of
#     reading to answering, not the absolute times.
#   * AGENTS agents (bench/gateway/src/bin/agents.rs) share a system prompt
#     of SYSTEM_KB KiB; each holds conversations of TURNS turns, adding
#     TURN_KB KiB of question and TURN_KB of answer per turn, sending the
#     whole conversation every turn, thinking THINK_MS (0.5x-1.5x) between
#     turns. Measured for RUN_SECONDS after WARMUP seconds.
#   * Policies: prefix_affinity (the default), least_loaded, round_robin, in
#     an order that rotates each round, ROUNDS rounds; engines and gateway
#     are started fresh for every run, so every run starts with cold caches.
#   * Engines on ENGINE_CPU, the gateway (1 worker) on GW_CPU, the agents on
#     LOAD_CPUS.
#
# raw.txt holds one line of key=value per run; summary.md the medians.
# Results: bench/results/gateway/<date>-routing.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-routing}
ROUNDS=${ROUNDS:-3}
RUN_SECONDS=${RUN_SECONDS:-30}
WARMUP=${WARMUP:-5}
ENGINES=${ENGINES:-4}
SLOTS=${SLOTS:-4}
CACHE=${CACHE:-16}
PREFILL_US_PER_KB=${PREFILL_US_PER_KB:-2500}
TOKENS=${TOKENS:-20}
GAP_US=${GAP_US:-5000}
AGENTS=${AGENTS:-24}
TURNS=${TURNS:-8}
SYSTEM_KB=${SYSTEM_KB:-24}
TURN_KB=${TURN_KB:-4}
THINK_MS=${THINK_MS:-200}
ENGINE_CPU=${ENGINE_CPU:-0}
GW_CPU=${GW_CPU:-1}
LOAD_CPUS=${LOAD_CPUS:-2-3}
GW_PORT=${GW_PORT:-18120}
ENGINE_PORT0=${ENGINE_PORT0:-18121}
mkdir -p "$OUT"
RAW="$OUT/raw.txt"
: > "$RAW"

(cd gateway && cargo build -q --release)
BIN=gateway/target/release

PIDS=()
stop() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
  for p in "${PIDS[@]}"; do wait "$p" 2>/dev/null || true; done
  PIDS=()
}
trap stop EXIT

wait_port() {
  for _ in $(seq 1 100); do
    (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0
    sleep 0.05
  done
  echo "port $1 did not open" >&2
  return 1
}

run() {
  local policy=$1 round=$2
  local config="$OUT/gateway-$policy.json"
  local backends=""
  for i in $(seq 0 $((ENGINES - 1))); do
    local port=$((ENGINE_PORT0 + i))
    taskset -c "$ENGINE_CPU" "$BIN/kvengine" "$port" "$SLOTS" "$PREFILL_US_PER_KB" "$TOKENS" "$GAP_US" "$CACHE" &
    PIDS+=($!)
    backends+="${backends:+,}{\"url\":\"http://127.0.0.1:$port\",\"engine\":\"llama_cpp\",\"slots\":$SLOTS}"
  done
  cat > "$config" <<JSON
{"max_body_bytes": 67108864, "queue": {"max_waiting": 10000, "max_wait_ms": 60000},
 "models": [{"name": "m", "policy": "$policy", "backends": [$backends]}]}
JSON
  for i in $(seq 0 $((ENGINES - 1))); do wait_port $((ENGINE_PORT0 + i)); done
  taskset -c "$GW_CPU" "$BIN/gw" --config "$config" "$GW_PORT" 1 &
  PIDS+=($!)
  wait_port "$GW_PORT"
  local line
  line=$(taskset -c "$LOAD_CPUS" "$BIN/agents" "127.0.0.1:$GW_PORT" "$AGENTS" "$TURNS" \
    "$SYSTEM_KB" "$TURN_KB" "$THINK_MS" "$RUN_SECONDS" "$WARMUP")
  local prompt=0 cached=0 over=0
  for i in $(seq 0 $((ENGINES - 1))); do
    local stats
    stats=$(curl -s "http://127.0.0.1:$((ENGINE_PORT0 + i))/stats")
    prompt=$((prompt + $(sed 's/.*prompt_bytes=\([0-9]*\).*/\1/' <<<"$stats")))
    cached=$((cached + $(sed 's/.*cached_bytes=\([0-9]*\).*/\1/' <<<"$stats")))
    over=$((over + $(sed 's/.*over=\([0-9]*\).*/\1/' <<<"$stats")))
  done
  stop
  echo "policy=$policy round=$round $line prompt_bytes=$prompt cached_bytes=$cached over_slots=$over" | tee -a "$RAW"
}

POLICIES=(prefix_affinity least_loaded round_robin)
for round in $(seq 1 "$ROUNDS"); do
  for k in 0 1 2; do
    run "${POLICIES[$(((k + round) % 3))]}" "$round"
  done
done

python3 - "$RAW" "$OUT/summary.md" <<PY
import statistics, sys
runs = [dict(kv.split("=", 1) for kv in line.split()) for line in open(sys.argv[1]) if line.strip()]
out = open(sys.argv[2], "w")
out.write("# giong-gateway routing, $(date -u +%Y-%m-%dT%H:%MZ)\n\n")
out.write("$(nproc) CPUs ($(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs)), kernel $(uname -r).\n")
out.write("$ENGINES engines x $SLOTS slots keeping $CACHE prompts each, prefill $PREFILL_US_PER_KB us/KiB one at a time per engine, "
          "$TOKENS tokens $GAP_US us apart; $AGENTS agents, $TURNS turns, system prompt $SYSTEM_KB KiB, "
          "$TURN_KB KiB per message, think $THINK_MS ms; $ROUNDS rounds of $RUN_SECONDS s after $WARMUP s.\n")
out.write("Medians over rounds; times in ms.\n\n")
out.write("| policy | answers | errors | cache hit | ttft mean | ttft p50 | ttft p90 | ttft p99 | answer p50 | answer p99 |\n")
out.write("|---|---|---|---|---|---|---|---|---|---|\n")
for policy in ["prefix_affinity", "least_loaded", "round_robin"]:
    rs = [r for r in runs if r["policy"] == policy]
    if not rs:
        continue
    med = lambda k: statistics.median(float(r[k]) for r in rs)
    hit = statistics.median(int(r["cached_bytes"]) / max(1, int(r["prompt_bytes"])) for r in rs)
    ms = lambda k: f"{med(k) / 1000:.1f}"
    out.write(f"| {policy} | {med('ok'):.0f} | {med('errors'):.0f} | {hit:.1%} | {ms('ttft_mean')} | "
              f"{ms('ttft_p50')} | {ms('ttft_p90')} | {ms('ttft_p99')} | {ms('lat_p50')} | {ms('lat_p99')} |\n")
out.close()
print(open(sys.argv[2]).read())
PY
