#!/usr/bin/env bash
# B10 on a CPU: giong-gateway in front of real llama.cpp servers.
#
#   bench/gateway-real.sh MODEL.gguf [ROUTING_MODEL.gguf]
#
# LLAMA_SERVER names llama.cpp's llama-server (default: on PATH). PARTS picks
# the parts to run (default "1 2"). Where no model can be downloaded,
# bench/gateway/make_model.py writes one with Qwen3's architecture and random
# weights: the engine's work per token is that of the real shape, the text is
# not text.
#
# Part 1, what the gateway adds to one engine: one llama-server (ENGINE_CPUS,
# one slot) answers a client that streams REQUESTS answers one at a time, of
# MAX_TOKENS tokens each (ignore_eos) to prompts of PROMPT_WORDS words that no
# cache holds (bench/gateway/real_client.py), on OpenAI's and Anthropic's APIs,
# directly and through the gateway (bench/gateway's gw, one worker, GW_CPU),
# in an order that rotates each of ROUNDS rounds. Reported: time to the first
# token and tokens per second after it, medians, and the gateway's difference.
#
# Part 2, routing between two engines: two llama-servers on ROUTING_MODEL (one
# CPU each, SLOTS
# slots, llama.cpp's own prompt cache as it comes) behind the gateway, under
# AGENTS agents (bench/gateway's agents) that hold conversations of TURNS
# turns on a shared system prompt of SYSTEM_KB KiB, TURN_KB KiB per message,
# AGENT_TOKENS tokens per answer, THINK_MS between turns, for RUN_SECONDS after
# WARMUP. Policies prefix_affinity, least_loaded and round_robin in a rotating
# order, ROUNDS2 rounds, engines restarted (cold caches) for every run.
# Reported: answers, time to the first token, and the prompt tokens the
# engines had to read in the measured window (llama.cpp's
# llamacpp:prompt_tokens_total), per answer.
#
# raw-*.txt hold the measurements, summary.md the medians.
# Results: bench/results/gateway/<date>-real-engine.
set -euo pipefail
cd "$(dirname "$0")"

MODEL=$(realpath "$1")
ROUTING_MODEL=$(realpath "${2:-$1}")
PARTS=${PARTS:-1 2}
LLAMA_SERVER=${LLAMA_SERVER:-llama-server}
OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-real-engine}
ROUNDS=${ROUNDS:-5}
REQUESTS=${REQUESTS:-10}
MAX_TOKENS=${MAX_TOKENS:-64}
PROMPT_WORDS=${PROMPT_WORDS:-200}
ENGINE_CPUS=${ENGINE_CPUS:-0-2}
ENGINE_THREADS=${ENGINE_THREADS:-3}
GW_CPU=${GW_CPU:-3}
CLIENT_CPU=${CLIENT_CPU:-3}
ROUNDS2=${ROUNDS2:-2}
SLOTS=${SLOTS:-2}
AGENTS=${AGENTS:-4}
TURNS=${TURNS:-4}
SYSTEM_KB=${SYSTEM_KB:-2}
TURN_KB=${TURN_KB:-1}
AGENT_TOKENS=${AGENT_TOKENS:-8}
THINK_MS=${THINK_MS:-500}
RUN_SECONDS=${RUN_SECONDS:-150}
WARMUP=${WARMUP:-30}
GW_PORT=${GW_PORT:-18140}
ENGINE_PORT0=${ENGINE_PORT0:-18141}
mkdir -p "$OUT"

(cd gateway && cargo build -q --release)
BIN=gateway/target/release

PIDS=()
stop() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
  for p in "${PIDS[@]}"; do wait "$p" 2>/dev/null || true; done
  PIDS=()
}
trap stop EXIT

wait_ready() {
  for _ in $(seq 1 600); do
    curl -sf "http://127.0.0.1:$1/health" >/dev/null 2>&1 && return 0
    sleep 0.1
  done
  echo "port $1 never became ready" >&2
  return 1
}

engine() { # PORT CPUS THREADS SLOTS MODEL CONTEXT_PER_SLOT
  taskset -c "$2" "$LLAMA_SERVER" -m "$5" --host 127.0.0.1 --port "$1" \
    -t "$3" --parallel "$4" -c $(($6 * $4)) --metrics >"$OUT/engine-$1.log" 2>&1 &
  PIDS+=($!)
}

{
  echo "date=$(date -u +%Y-%m-%dT%H:%MZ) kernel=$(uname -r) cpus=$(nproc)"
  echo "cpu=$(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs)"
  echo "model=$(basename "$MODEL") bytes=$(stat -c %s "$MODEL")"
  echo "routing_model=$(basename "$ROUTING_MODEL") bytes=$(stat -c %s "$ROUTING_MODEL")"
  echo "llama_server=$("$LLAMA_SERVER" --version 2>&1 | grep -m1 version)"
  echo "giong=$(git -C .. rev-parse --short HEAD)"
} >"$OUT/env.txt"

# ---------------------------------------------------------------- part 1
RAW1="$OUT/raw-overhead.txt"
if [[ " $PARTS " == *" 1 "* ]]; then
: >"$RAW1"
engine "$ENGINE_PORT0" "$ENGINE_CPUS" "$ENGINE_THREADS" 1 "$MODEL" 4096
taskset -c "$GW_CPU" "$BIN/gw" "$GW_PORT" 1 "http://127.0.0.1:$ENGINE_PORT0" 1 &
PIDS+=($!)
wait_ready "$ENGINE_PORT0"
# A warm-up answer, not counted.
taskset -c "$CLIENT_CPU" python3 -I gateway/real_client.py "127.0.0.1:$ENGINE_PORT0" openai 1 8 20 1 >/dev/null
TARGETS=(direct gateway)
seed=100
for round in $(seq 1 "$ROUNDS"); do
  for k in 0 1; do
    target=${TARGETS[$(((k + round) % 2))]}
    port=$ENGINE_PORT0
    [ "$target" = gateway ] && port=$GW_PORT
    for api in openai anthropic; do
      seed=$((seed + 1))
      taskset -c "$CLIENT_CPU" python3 -I gateway/real_client.py "127.0.0.1:$port" "$api" \
        "$REQUESTS" "$MAX_TOKENS" "$PROMPT_WORDS" "$seed" |
        sed "s/^/target=$target api=$api round=$round /" | tee -a "$RAW1"
    done
  done
done
stop
fi

# ---------------------------------------------------------------- part 2
RAW2="$OUT/raw-routing.txt"
prompt_tokens() {
  curl -s "http://127.0.0.1:$1/metrics" | awk '/^llamacpp:prompt_tokens_total/ {print int($2)}'
}
run() {
  local policy=$1 round=$2
  local config="$OUT/gateway-$policy.json"
  engine "$ENGINE_PORT0" 0 1 "$SLOTS" "$ROUTING_MODEL" 16384
  engine $((ENGINE_PORT0 + 1)) 1 1 "$SLOTS" "$ROUTING_MODEL" 16384
  cat >"$config" <<JSON
{"max_body_bytes": 67108864, "queue": {"max_waiting": 10000, "max_wait_ms": 600000},
 "models": [{"name": "m", "policy": "$policy", "backends": [
   {"url": "http://127.0.0.1:$ENGINE_PORT0", "engine": "llama_cpp", "slots": $SLOTS},
   {"url": "http://127.0.0.1:$((ENGINE_PORT0 + 1))", "engine": "llama_cpp", "slots": $SLOTS}]}]}
JSON
  wait_ready "$ENGINE_PORT0"
  wait_ready $((ENGINE_PORT0 + 1))
  taskset -c "$GW_CPU" "$BIN/gw" --config "$config" "$GW_PORT" 1 &
  PIDS+=($!)
  sleep 0.5
  local line s0 s1 p0 p1
  taskset -c "$CLIENT_CPU" "$BIN/agents" "127.0.0.1:$GW_PORT" "$AGENTS" "$TURNS" \
    "$SYSTEM_KB" "$TURN_KB" "$THINK_MS" "$RUN_SECONDS" "$WARMUP" "$AGENT_TOKENS" >"$OUT/agents.out" &
  local agents=$!
  # Prompt tokens read during the measured window only.
  sleep "$WARMUP"
  s0=$(prompt_tokens "$ENGINE_PORT0")
  s1=$(prompt_tokens $((ENGINE_PORT0 + 1)))
  sleep "$RUN_SECONDS"
  p0=$(($(prompt_tokens "$ENGINE_PORT0") - s0))
  p1=$(($(prompt_tokens $((ENGINE_PORT0 + 1))) - s1))
  wait "$agents"
  line=$(cat "$OUT/agents.out")
  stop
  echo "policy=$policy round=$round $line prompt_tokens=$((p0 + p1)) prompt_tokens_0=$p0 prompt_tokens_1=$p1" | tee -a "$RAW2"
}
POLICIES=(prefix_affinity least_loaded round_robin)
if [[ " $PARTS " == *" 2 "* ]]; then
: >"$RAW2"
for round in $(seq 1 "$ROUNDS2"); do
  for k in 0 1 2; do
    run "${POLICIES[$(((k + round) % 3))]}" "$round"
  done
done
fi

python3 - "$OUT" <<'PY'
import statistics, sys
out = sys.argv[1]
env = open(f"{out}/env.txt").read().strip().replace("\n", "; ")
import os
rd = lambda n: [dict(kv.split("=", 1) for kv in l.split()) for l in open(f"{out}/{n}") if l.strip()] if os.path.exists(f"{out}/{n}") else []
rows = rd("raw-overhead.txt")
s = open(f"{out}/summary.md", "w")
s.write(f"# giong-gateway in front of llama.cpp (B10, CPU)\n\n{env}\n\n")
s.write("## What the gateway adds to one engine\n\nMedians over every answer; ttft in ms.\n\n")
s.write("| API | ttft direct | ttft gateway | difference | tokens/s direct | tokens/s gateway | difference |\n|---|---|---|---|---|---|---|\n")
for api in ["openai", "anthropic"] if rows else []:
    med = lambda t, k: statistics.median(float(r[k]) for r in rows if r["api"] == api and r["target"] == t)
    td, tg = med("direct", "ttft_us") / 1000, med("gateway", "ttft_us") / 1000
    sd, sg = med("direct", "tokens_per_s"), med("gateway", "tokens_per_s")
    s.write(f"| {api} | {td:.1f} | {tg:.1f} | {tg - td:+.1f} | {sd:.2f} | {sg:.2f} | {(sg / sd - 1) * 100:+.1f}% |\n")
runs = rd("raw-routing.txt")
s.write("\n## Routing between two engines\n\nMedians over rounds; times in ms.\n\n")
s.write("| policy | answers | errors | prompt tokens read per answer | ttft p50 | ttft p90 | ttft p99 | answer p50 |\n|---|---|---|---|---|---|---|---|\n")
for policy in ["prefix_affinity", "least_loaded", "round_robin"]:
    rs = [r for r in runs if r["policy"] == policy]
    if not rs:
        continue
    med = lambda k: statistics.median(float(r[k]) for r in rs)
    per = statistics.median(int(r["prompt_tokens"]) / max(1, int(r["ok"])) for r in rs)
    ms = lambda k: f"{med(k) / 1000:.0f}"
    s.write(f"| {policy} | {med('ok'):.0f} | {med('errors'):.0f} | {per:.0f} | {ms('ttft_p50')} | {ms('ttft_p90')} | {ms('ttft_p99')} | {ms('lat_p50')} |\n")
s.close()
print(open(f"{out}/summary.md").read())
PY
