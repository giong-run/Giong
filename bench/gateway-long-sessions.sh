#!/usr/bin/env bash
# Long agent sessions on two engines: how much of each turn's prompt the
# engines compute again, by routing policy, when conversations run for many
# turns with tool calls.
#
#   bench/gateway-long-sessions.sh MODEL.gguf
#
# MODEL is a Qwen-family GGUF whose vocabulary has the token <tool_call>
# (gateway/make_model.py writes one of random weights). LLAMA_CPP is a
# llama.cpp checkout (for its gguf-py, to write the logit bias).
#
# Method
#   * Two llama-servers (one vCPU and one thread each, SLOTS slots each,
#     --jinja with gateway/qwen3-tools.jinja for tools, --metrics), started
#     again for every run, so no run finds what an earlier one left in a
#     cache. CACHE_RAM "default" leaves llama.cpp's host-memory prompt cache
#     as it is; a number is passed as --cache-ram MiB (0 turns it off).
#   * AGENTS agents (bench/gateway's tool_agents) of TURNS turns each, all at
#     once, sharing one SYSTEM_KB system prompt (system=shared): each turn
#     sends the whole conversation with "tool_choice":"required" and the
#     logit bias of gateway/tool_bias.py, so the answer is a tool call (the
#     summary counts those that were); the agent "runs the tool" for
#     TOOL_MS and sends the next turn with a RESULT_KB result. A conversation's prompt grows by
#     about RESULT_KB every turn, so by the last turn it is TURNS times that.
#   * Targets, in an order that rotates each of ROUNDS rounds, giong-gateway
#     with:
#       prefix        "policy": "prefix_affinity" (the default)
#       least_loaded  "policy": "least_loaded"
#       round_robin   "policy": "round_robin"
#   * Reported per run: prompt tokens the two engines computed
#     (llamacpp:prompt_tokens_total of both, before and after: tokens read
#     from a cache are not counted) per answer, the time to first token of
#     turns after the first (ttft_*), and the agents' job completion time
#     (jct_*).
#
# Raw lines in raw.txt, medians in summary.md. Results:
# bench/results/gateway/<date>-long-sessions.
set -euo pipefail
cd "$(dirname "$0")"

MODEL=$(realpath "$1")
LLAMA_SERVER=${LLAMA_SERVER:-llama-server}
LLAMA_CPP=${LLAMA_CPP:?LLAMA_CPP is a llama.cpp checkout}
OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-long-sessions}
ROUNDS=${ROUNDS:-3}
SLOTS=${SLOTS:-2}
AGENTS=${AGENTS:-8}
TURNS=${TURNS:-30}
SYSTEM_KB=${SYSTEM_KB:-2}
RESULT_KB=${RESULT_KB:-1}
TOOL_MS=${TOOL_MS:-500-5000}
TOKENS=${TOKENS:-96}
CTX_PER_SLOT=${CTX_PER_SLOT:-24576}
CACHE_RAM=${CACHE_RAM:-default}
TARGETS=(${TARGETS:-prefix least_loaded round_robin})
GW_CPU=${GW_CPU:-2}
CLIENT_CPU=${CLIENT_CPU:-3}
ENGINE_PORT0=${ENGINE_PORT0:-18601}
GW_PORT=${GW_PORT:-18700}
mkdir -p "$OUT"

(cd gateway && cargo build -q --release --bin tool_agents)
AGENTS_BIN=${AGENTS_BIN:-gateway/target/release/tool_agents}
if [ -z "${GIONG_GATEWAY:-}" ]; then
  (cd .. && cargo build -q --release -p giong-gateway --bin giong-gateway)
  GIONG_GATEWAY=$(cd .. && cargo metadata --format-version 1 --no-deps |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/release/giong-gateway
fi

WORK=$(mktemp -d)
TEMPLATE=$(realpath gateway/qwen3-tools.jinja)
python3 gateway/tool_bias.py "$LLAMA_CPP" "$MODEL" >"$WORK/bias.json"
PIDS=()
stop_all() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
  for p in "${PIDS[@]}"; do wait "$p" 2>/dev/null || true; done
  PIDS=()
}
trap 'stop_all; rm -rf "$WORK"' EXIT

for target in "${TARGETS[@]}"; do
  case $target in
    prefix) extra='"policy": "prefix_affinity"' ;;
    least_loaded) extra='"policy": "least_loaded"' ;;
    round_robin) extra='"policy": "round_robin"' ;;
    *) echo "unknown target $target" >&2; exit 2 ;;
  esac
  cat >"$WORK/$target.json" <<JSON
{"queue": {"max_waiting": 10000, "max_wait_ms": 600000},
 "models": [{"name": "m", $extra, "backends": [
   {"url": "http://127.0.0.1:$ENGINE_PORT0", "engine": "llama_cpp", "slots": $SLOTS},
   {"url": "http://127.0.0.1:$((ENGINE_PORT0 + 1))", "engine": "llama_cpp", "slots": $SLOTS}]}]}
JSON
done

wait_ready() { # PORT
  for _ in $(seq 1 1200); do
    curl -sf -m 30 -o /dev/null -H 'content-type: application/json' \
      -d '{"model":"m","max_tokens":2,"messages":[{"role":"user","content":"hi"}]}' \
      "http://127.0.0.1:$1/v1/chat/completions" && return 0
    sleep 0.1
  done
  echo "port $1 never answered" >&2
  return 1
}
prompt_tokens() { # the two engines' sum
  for port in "$ENGINE_PORT0" $((ENGINE_PORT0 + 1)); do
    curl -sf "http://127.0.0.1:$port/metrics" | awk '/^llamacpp:prompt_tokens_total/ {print $2}'
  done | awk '{s += $1} END {printf "%d", s}'
}

{
  echo "date=$(date -u +%FT%TZ) kernel=$(uname -r) cpus=$(nproc)"
  echo "cpu=$(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | sed 's/^ //')"
  echo "llama_server=$("$LLAMA_SERVER" --version 2>&1 | grep -m1 version || true)"
  echo "model=$(basename "$MODEL") bytes=$(stat -c %s "$MODEL") engines=2 slots_each=$SLOTS"
  echo "agents=$AGENTS turns=$TURNS system_kb=$SYSTEM_KB shared result_kb=$RESULT_KB"
  echo "tool_ms=$TOOL_MS tokens=$TOKENS ctx_per_slot=$CTX_PER_SLOT cache_ram=$CACHE_RAM"
  echo "giong_gateway=$("$GIONG_GATEWAY" --version 2>&1 || true)"
} >"$OUT/env.txt"

cache_arg=()
[ "$CACHE_RAM" != default ] && cache_arg=(--cache-ram "$CACHE_RAM")
RAW="$OUT/raw.txt"
: >"$RAW"
n=${#TARGETS[@]}
for round in $(seq 1 "$ROUNDS"); do
  for k in $(seq 0 $((n - 1))); do
    target=${TARGETS[$(((k + round) % n))]}
    for i in 0 1; do
      taskset -c "$i" "$LLAMA_SERVER" -m "$MODEL" --host 127.0.0.1 --port $((ENGINE_PORT0 + i)) \
        -t 1 --parallel "$SLOTS" -c $((SLOTS * CTX_PER_SLOT)) --jinja --chat-template-file "$TEMPLATE" --metrics \
        "${cache_arg[@]}" >>"$OUT/engine-$i.log" 2>&1 &
      PIDS+=($!)
    done
    wait_ready "$ENGINE_PORT0"
    wait_ready $((ENGINE_PORT0 + 1))
    taskset -c "$GW_CPU" "$GIONG_GATEWAY" --config "$WORK/$target.json" \
      --listen "127.0.0.1:$GW_PORT" >>"$OUT/giong.log" 2>&1 &
    PIDS+=($!)
    wait_ready "$GW_PORT"
    before=$(prompt_tokens)
    line=$(taskset -c "$CLIENT_CPU" "$AGENTS_BIN" addr="127.0.0.1:$GW_PORT" agents="$AGENTS" \
      turns="$TURNS" system_kb="$SYSTEM_KB" result_kb="$RESULT_KB" tool_ms="$TOOL_MS" \
      tokens="$TOKENS" seed="$round" salt="r$round-$target-$RANDOM" system=shared logit_bias="$WORK/bias.json")
    after=$(prompt_tokens)
    echo "round=$round target=$target $line prompt_tokens=$((after - before))" | tee -a "$RAW"
    stop_all
  done
done

python3 - "$RAW" >"$OUT/summary.md" <<'PY'
import statistics, sys
rows = [dict(kv.split("=", 1) for kv in l.split()) for l in open(sys.argv[1]) if l.strip()]
print("Medians over rounds; times in ms; prompt tokens = tokens the two engines computed.\n")
print("| target | answers | tool calls | prompt tokens per answer | ttft p50 | ttft p90 | ttft p99 | jct p50 | jct p99 | errors |")
print("|---|---|---|---|---|---|---|---|---|---|")
for t in dict.fromkeys(r["target"] for r in rows):
    rs = [r for r in rows if r["target"] == t]
    med = lambda k: statistics.median(float(r.get(k, 0)) for r in rs)
    per = statistics.median(float(r["prompt_tokens"]) / max(1, int(r["turns"])) for r in rs)
    print(f"| {t} | {med('turns'):.0f} | {med('tool_turns'):.0f} | {per:.0f} | {med('ttft_p50') / 1000:.0f} | {med('ttft_p90') / 1000:.0f} | "
          f"{med('ttft_p99') / 1000:.0f} | {med('jct_p50') / 1000:.0f} | {med('jct_p99') / 1000:.0f} | {med('errors'):.0f} |")
print("\nEvery round:\n")
for r in rows:
    print(f"- round {r['round']} {r['target']}: {float(r['prompt_tokens']) / max(1, int(r['turns'])):.0f} prompt tokens per answer, "
          f"ttft p50/p99 {float(r.get('ttft_p50', 0)) / 1000:.0f}/{float(r.get('ttft_p99', 0)) / 1000:.0f} ms, "
          f"jct p50 {float(r.get('jct_p50', 0)) / 1000:.0f} ms, {r['tool_turns']} tool calls, {r['errors']} errors")
PY
cat "$OUT/summary.md"
