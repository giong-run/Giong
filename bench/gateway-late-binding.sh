#!/usr/bin/env bash
# Why the gateway keeps one queue per model and hands a request to an engine
# only when the engine has a slot free (late binding), against a balancer
# that sends each request on at once and lets every engine queue its own:
# time to the first token with one engine slower than the others.
#
#   bench/gateway-late-binding.sh
#
# Method
#   * ENGINES mock engines (bench/gateway/src/bin/kvengine.rs, SLOTS slots
#     each, PREFILL_US_PER_KB per KiB read one at a time, TOKENS tokens
#     GAP_US apart); the first one SLOW times slower at both, as a smaller
#     GPU or a machine busy with something else. No prompt cache (CACHE 0),
#     so routing by prompt plays no part.
#   * AGENTS agents (bench/gateway/src/bin/agents.rs) send conversations of
#     TURNS turns with no shared system prompt, thinking THINK_MS between
#     turns: more requests than all the slots together, so requests wait.
#   * Modes, through the same gateway (1 worker):
#       late_binding  the gateway as it is meant to run: each engine's real
#                     slots, least_loaded, the queue in the gateway;
#       engine_queue_least_conn  every engine said to have 1000 slots, so
#                     the gateway sends at once to the engine with the
#                     fewest requests (a least-connections balancer), and
#                     the engines queue (kvengine QUEUE 1, as llama.cpp's
#                     server queues its tasks);
#       engine_queue_round_robin  the same, each engine in turn.
#     In an order that rotates each round, ROUNDS rounds, engines and
#     gateway started fresh for every run.
#   * Engines on ENGINE_CPU, the gateway on GW_CPU, the agents on LOAD_CPUS.
#
# raw.txt holds one line of key=value per run; summary.md the medians.
# Results: bench/results/gateway/<date>-late-binding.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-late-binding}
ROUNDS=${ROUNDS:-3}
RUN_SECONDS=${RUN_SECONDS:-30}
WARMUP=${WARMUP:-5}
ENGINES=${ENGINES:-3}
SLOTS=${SLOTS:-4}
SLOW=${SLOW:-4}
PREFILL_US_PER_KB=${PREFILL_US_PER_KB:-1000}
TOKENS=${TOKENS:-20}
GAP_US=${GAP_US:-5000}
AGENTS=${AGENTS:-24}
TURNS=${TURNS:-4}
TURN_KB=${TURN_KB:-2}
THINK_MS=${THINK_MS:-20}
ENGINE_CPU=${ENGINE_CPU:-0}
GW_CPU=${GW_CPU:-1}
LOAD_CPUS=${LOAD_CPUS:-2-3}
GW_PORT=${GW_PORT:-18140}
ENGINE_PORT0=${ENGINE_PORT0:-18141}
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
  local mode=$1 round=$2
  local policy=least_loaded gw_slots=$SLOTS queue=0
  case $mode in
    engine_queue_least_conn) gw_slots=1000 queue=1 ;;
    engine_queue_round_robin) gw_slots=1000 queue=1 policy=round_robin ;;
  esac
  local config="$OUT/gateway-$mode.json"
  local backends=""
  for i in $(seq 0 $((ENGINES - 1))); do
    local port=$((ENGINE_PORT0 + i)) prefill=$PREFILL_US_PER_KB gap=$GAP_US
    if [ "$i" = 0 ]; then
      prefill=$((PREFILL_US_PER_KB * SLOW))
      gap=$((GAP_US * SLOW))
    fi
    taskset -c "$ENGINE_CPU" "$BIN/kvengine" "$port" "$SLOTS" "$prefill" "$TOKENS" "$gap" 0 "$queue" &
    PIDS+=($!)
    backends+="${backends:+,}{\"url\":\"http://127.0.0.1:$port\",\"engine\":\"llama_cpp\",\"slots\":$gw_slots}"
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
    0 "$TURN_KB" "$THINK_MS" "$RUN_SECONDS" "$WARMUP")
  local requests=""
  for i in $(seq 0 $((ENGINES - 1))); do
    local stats
    stats=$(curl -s "http://127.0.0.1:$((ENGINE_PORT0 + i))/stats")
    requests+="${requests:+/}$(sed 's/.*requests=\([0-9]*\).*/\1/' <<<"$stats")"
  done
  stop
  echo "mode=$mode round=$round $line per_engine=$requests" | tee -a "$RAW"
}

MODES=(late_binding engine_queue_least_conn engine_queue_round_robin)
for round in $(seq 1 "$ROUNDS"); do
  for k in 0 1 2; do
    run "${MODES[$(((k + round) % 3))]}" "$round"
  done
done

python3 - "$RAW" "$OUT/summary.md" <<PY
import statistics, sys
runs = [dict(kv.split("=", 1) for kv in line.split()) for line in open(sys.argv[1]) if line.strip()]
out = open(sys.argv[2], "w")
out.write("# giong-gateway late binding, $(date -u +%Y-%m-%dT%H:%MZ)\n\n")
out.write("$(nproc) CPUs ($(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs)), kernel $(uname -r).\n")
out.write("$ENGINES engines x $SLOTS slots, the first $SLOW times slower; prefill $PREFILL_US_PER_KB us/KiB, "
          "$TOKENS tokens $GAP_US us apart; $AGENTS agents, $TURNS turns of $TURN_KB KiB, think $THINK_MS ms; "
          "$ROUNDS rounds of $RUN_SECONDS s after $WARMUP s.\n")
out.write("Medians over rounds; times in ms. per engine: requests each engine got in the last round (slow one first).\n\n")
out.write("| mode | answers | errors | ttft p50 | ttft p90 | ttft p99 | answer p50 | answer p99 | per engine |\n")
out.write("|---|---|---|---|---|---|---|---|---|\n")
for mode in ["late_binding", "engine_queue_least_conn", "engine_queue_round_robin"]:
    rs = [r for r in runs if r["mode"] == mode]
    if not rs:
        continue
    med = lambda k: statistics.median(float(r[k]) for r in rs)
    ms = lambda k: f"{med(k) / 1000:.1f}"
    out.write(f"| {mode} | {med('ok'):.0f} | {med('errors'):.0f} | {ms('ttft_p50')} | {ms('ttft_p90')} | "
              f"{ms('ttft_p99')} | {ms('lat_p50')} | {ms('lat_p99')} | {rs[-1]['per_engine']} |\n")
out.close()
print(open(sys.argv[2]).read())
PY
