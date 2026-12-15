#!/usr/bin/env bash
# What giong-gateway adds on top of talking to an engine directly: latency,
# CPU, throughput, streaming time to first token and gaps between tokens, and
# memory. The engine is a mock (bench/gateway/src/bin/mock.rs) that answers at
# once or streams TOKENS events GAP_US apart, so what is measured is the
# gateway, not a model.
#
#   bench/gateway.sh
#
# Method
#   * mock (1 worker) on MOCK_CPU (default 0), the gateway (1 worker, one
#     backend with 4096 slots so nothing queues) on GW_CPU (default 1), the
#     load generator on LOAD_CPUS (default 2-3). The load generator is open
#     loop: latency counts from when a request was due.
#   * Every scenario runs against the mock directly and through the gateway,
#     in an order that rotates each round (direct first in odd rounds), for
#     ROUNDS rounds (default 5). Mock and gateway are started fresh each
#     round.
#   * Scenarios (OpenAI /v1/chat/completions unless noted):
#       small_fixed     84-byte request, 1000 req/s over 50 connections
#       agent_fixed     ~31 KB agent request (system prompt, 20 tools, 6
#                       turns), 1000 req/s over 50 connections
#       small_max       small request, as fast as answers come, 32 connections
#       agent_max       agent request, as fast as answers come, 32 connections
#       openai_stream   streamed answer of TOKENS events GAP_US apart, 100
#                       connections, one stream after another
#       anthropic_stream the same on /v1/messages (passed through as it is)
#       streams_1000    1000 streams at once (memory under load)
#     each RUN_SECONDS (default 10) after WARMUP (default 2) seconds.
#   * The gateway's CPU time over the measured window (user + system ticks
#     from /proc/<pid>/stat) divided by the answers in that window gives
#     `gw_cpu_us` per request. `gw_rss_idle_kb` is VmRSS one second after
#     start; `gw_hwm_kb` is VmHWM after the round.
#
# raw.txt holds every run as one line of key=value; summary.md the medians.
# Requires: cargo, python3, taskset, awk. Results: bench/results/gateway/.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)}
ROUNDS=${ROUNDS:-5}
SECONDS_RUN=${RUN_SECONDS:-10}
WARMUP=${WARMUP:-2}
TOKENS=${TOKENS:-50}
GAP_US=${GAP_US:-20000}
MOCK_CPU=${MOCK_CPU:-0}
GW_CPU=${GW_CPU:-1}
LOAD_CPUS=${LOAD_CPUS:-2-3}
MOCK_PORT=${MOCK_PORT:-18101}
GW_PORT=${GW_PORT:-18102}
mkdir -p "$OUT"
RAW="$OUT/raw.txt"
: >"$RAW"

(cd gateway && cargo build --release --quiet)
BIN=gateway/target/release
WORK=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$WORK"' EXIT

python3 - "$WORK" <<'EOF'
import json, sys
out = sys.argv[1]
def write(name, body):
    with open(f"{out}/{name}.json", "w") as f:
        f.write(json.dumps(body, separators=(",", ":")))
small = {"model": "m", "messages": [{"role": "user", "content": "Say hello."}], "max_tokens": 64}
tools = [{"type": "function", "function": {
    "name": f"tool_{i}",
    "description": "Does a thing with a path and returns its output. " * 4,
    "parameters": {"type": "object", "properties": {"path": {"type": "string"},
                   "limit": {"type": "integer"}}, "required": ["path"]}}} for i in range(20)]
messages = [{"role": "system", "content": "You are a coding agent. Follow the repository rules. " * 300}]
for i in range(6):
    messages.append({"role": "user", "content": f"Step {i}: read src/lib.rs and fix the \"error\" path.\n" * 10})
    messages.append({"role": "assistant", "content": "Looking at it now. " * 40})
agent = {"model": "m", "messages": messages, "tools": tools, "max_tokens": 1024}
write("small", small)
write("agent", agent)
write("small_stream", dict(small, stream=True))
write("anthropic_stream", {"model": "m", "max_tokens": 64, "stream": True,
                           "messages": [{"role": "user", "content": "Say hello."}]})
EOF

ticks() { awk '{ sub(/.*\) /, ""); print $12 + $13 }' "/proc/$1/stat"; }
status_kb() { awk -v k="$2:" '$1 == k {print $2}' "/proc/$1/status"; }
HZ=$(getconf CLK_TCK)

start_servers() {
  taskset -c "$MOCK_CPU" "$BIN/mock" "$MOCK_PORT" 1 "$TOKENS" "$GAP_US" >/dev/null 2>&1 &
  MOCK_PID=$!
  taskset -c "$GW_CPU" "$BIN/gw" "$GW_PORT" 1 "http://127.0.0.1:$MOCK_PORT" 4096 >/dev/null 2>&1 &
  GW_PID=$!
  sleep 1
  GW_IDLE=$(status_kb "$GW_PID" VmRSS)
}

stop_servers() {
  kill "$MOCK_PID" "$GW_PID" 2>/dev/null || true
  wait "$MOCK_PID" "$GW_PID" 2>/dev/null || true
}

# run ROUND SCENARIO TARGET PATH BODY RATE CONNS
run() {
  local round=$1 scenario=$2 target=$3 path=$4 body=$5 rate=$6 conns=$7 port
  port=$([[ $target == gateway ]] && echo "$GW_PORT" || echo "$MOCK_PORT")
  local log="$WORK/load.out"
  taskset -c "$LOAD_CPUS" "$BIN/load" "127.0.0.1:$port" "$path" "$WORK/$body.json" \
    "$rate" "$conns" "$SECONDS_RUN" "$WARMUP" >"$log" &
  local load=$!
  sleep "$(awk -v w="$WARMUP" 'BEGIN { print w + 0.2 }')"
  local t0 m0
  t0=$(ticks "$GW_PID")
  m0=$(ticks "$MOCK_PID")
  sleep "$SECONDS_RUN"
  local t1 m1
  t1=$(ticks "$GW_PID")
  m1=$(ticks "$MOCK_PID")
  wait "$load"
  local line ok
  line=$(tail -n 1 "$log")
  ok=$(sed -n 's/^ok=\([0-9]*\).*/\1/p' <<<"$line")
  local gw_cpu=0 mock_cpu=0
  if [[ ${ok:-0} -gt 0 ]]; then
    gw_cpu=$(awk -v d=$((t1 - t0)) -v n="$ok" -v hz="$HZ" 'BEGIN { printf "%.1f", d * 1e6 / hz / n }')
    mock_cpu=$(awk -v d=$((m1 - m0)) -v n="$ok" -v hz="$HZ" 'BEGIN { printf "%.1f", d * 1e6 / hz / n }')
  fi
  [[ $target == gateway ]] || gw_cpu=0
  echo "round=$round scenario=$scenario target=$target $line gw_cpu_us=$gw_cpu mock_cpu_us=$mock_cpu" | tee -a "$RAW"
}

SCENARIOS=(
  "small_fixed /v1/chat/completions small 1000 50"
  "agent_fixed /v1/chat/completions agent 1000 50"
  "small_max /v1/chat/completions small 0 32"
  "agent_max /v1/chat/completions agent 0 32"
  "openai_stream /v1/chat/completions small_stream 0 100"
  "anthropic_stream /v1/messages anthropic_stream 0 100"
  "streams_1000 /v1/chat/completions small_stream 0 1000"
)

for round in $(seq 1 "$ROUNDS"); do
  start_servers
  if ((round % 2)); then order=(direct gateway); else order=(gateway direct); fi
  for s in "${SCENARIOS[@]}"; do
    read -r name path body rate conns <<<"$s"
    for target in "${order[@]}"; do
      run "$round" "$name" "$target" "$path" "$body" "$rate" "$conns"
    done
  done
  echo "round=$round scenario=memory target=gateway gw_rss_idle_kb=$GW_IDLE gw_hwm_kb=$(status_kb "$GW_PID" VmHWM)" | tee -a "$RAW"
  stop_servers
done

{
  echo "# giong-gateway overhead, $(date -u +%Y-%m-%dT%H:%MZ)"
  echo
  echo "$(nproc) CPUs ($(awk -F': ' '/model name/ {print $2; exit}' /proc/cpuinfo)), kernel $(uname -r)."
  echo "Mock on CPU $MOCK_CPU, gateway on CPU $GW_CPU (1 worker each), load on CPUs $LOAD_CPUS."
  echo "$ROUNDS rounds, ${SECONDS_RUN} s per run after ${WARMUP} s warm-up; streams are $TOKENS events ${GAP_US} µs apart."
  echo "Medians over rounds; latency in µs."
  echo
  python3 - "$RAW" <<'EOF'
import statistics, sys
rows = [dict(kv.split("=", 1) for kv in line.split()) for line in open(sys.argv[1]) if line.strip()]
med = lambda xs: statistics.median(xs) if xs else float("nan")
def get(scenario, target, key):
    return med([float(r[key]) for r in rows
                if r["scenario"] == scenario and r["target"] == target and key in r])
cols = [("rate", "req/s"), ("errors", "errors"), ("svc_p50", "p50"), ("svc_p99", "p99"),
        ("svc_p999", "p99.9"), ("ttfb_p50", "first p50"), ("ttfb_p99", "first p99"),
        ("gap_p50", "gap p50"), ("gap_p99", "gap p99"), ("gw_cpu_us", "gateway CPU µs/req")]
print("| scenario | target | " + " | ".join(c[1] for c in cols) + " |")
print("|---|---|" + "---|" * len(cols))
scenarios = []
for r in rows:
    if r["scenario"] != "memory" and r["scenario"] not in scenarios:
        scenarios.append(r["scenario"])
for s in scenarios:
    for t in ("direct", "gateway"):
        cells = []
        for key, _ in cols:
            v = get(s, t, key)
            cells.append("" if v != v or (key == "gw_cpu_us" and t == "direct") else f"{v:.0f}" if key != "gw_cpu_us" else f"{v:.1f}")
        print(f"| {s} | {t} | " + " | ".join(cells) + " |")
print()
print("Added by the gateway (median of gateway minus median of direct):")
print()
for s in scenarios:
    d = lambda k: get(s, "gateway", k) - get(s, "direct", k)
    parts = [f"p50 {d('svc_p50'):+.0f} µs", f"p99 {d('svc_p99'):+.0f} µs"]
    if get(s, "direct", "ttfb_p50") == get(s, "direct", "ttfb_p50"):
        parts += [f"first piece p50 {d('ttfb_p50'):+.0f} µs", f"p99 {d('ttfb_p99'):+.0f} µs",
                  f"gap p99 {d('gap_p99'):+.0f} µs"]
    if s.endswith("_max"):
        parts.append(f"throughput {get(s, 'gateway', 'rate') / get(s, 'direct', 'rate'):.2f}x of direct")
    print(f"- {s}: " + ", ".join(parts))
print()
idle = med([float(r["gw_rss_idle_kb"]) for r in rows if r["scenario"] == "memory"])
hwm = med([float(r["gw_hwm_kb"]) for r in rows if r["scenario"] == "memory"])
print(f"Gateway memory: {idle / 1024:.1f} MiB resident idle, {hwm / 1024:.1f} MiB peak after a round (VmHWM).")
EOF
} >"$OUT/summary.md"
cat "$OUT/summary.md"
