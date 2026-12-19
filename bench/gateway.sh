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
#   * Targets: `direct` (the mock), `gateway` (passthrough: the backend is
#     llama.cpp, which speaks both APIs) and, for Anthropic requests,
#     `translated` (a second gateway on the same CPU whose backend is MLX,
#     which speaks only OpenAI's API: the request is translated to Chat
#     Completions and the answer back). `gateway` routes by prompt prefix (the
#     default policy, which hashes every prompt); `least_loaded`, a third
#     gateway on the same CPU with Policy::LeastLoaded, which does not, shows
#     what that hashing costs; `receipts`, a fourth with signed receipts on
#     (Builder::receipts, giong-tls's test ML-DSA-65 key, a log folder in a
#     temporary directory), what they cost; `keyed`, a fifth that sends the
#     engine a key from its configuration (Backend::api_key), and `sealed`, a
#     sixth with that key in a file (Backend::api_key_file, read into the
#     worker's key vault) and its process sealed (Builder::seal), so that
#     sealed against keyed is what the seal and the vault cost. Only one
#     target has load at a time. ONLY (a regular expression) runs only the scenarios it matches.
#   * Every scenario runs against its targets in an order that rotates each
#     round, for ROUNDS rounds (default 5). Mock and gateways are started
#     fresh each round.
#   * Scenarios (OpenAI /v1/chat/completions unless noted):
#       small_fixed     84-byte request, 1000 req/s over 50 connections
#       agent_fixed     ~31 KB agent request (system prompt, 20 tools, 6
#                       turns), 1000 req/s over 50 connections
#       small_max       small request, as fast as answers come, 32 connections
#       agent_max       agent request, as fast as answers come, 32 connections
#       openai_stream   streamed answer of TOKENS events GAP_US apart, 100
#                       connections, one stream after another
#       anthropic_stream the same on /v1/messages
#       streams_1000    1000 streams at once (memory under load)
#       msg_fixed       small /v1/messages request, 1000 req/s, 50 connections
#       msg_agent_max   ~31 KB /v1/messages agent request (tools, tool use and
#                       results), as fast as answers come, 32 connections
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
TR_PORT=${TR_PORT:-18103}
LL_PORT=${LL_PORT:-18104}
RC_PORT=${RC_PORT:-18105}
KY_PORT=${KY_PORT:-18106}
SL_PORT=${SL_PORT:-18107}
ONLY=${ONLY:-.}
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
write("msg_small", {"model": "m", "max_tokens": 64,
                    "messages": [{"role": "user", "content": "Say hello."}]})
msg_tools = [{"name": f"tool_{i}",
              "description": "Does a thing with a path and returns its output. " * 4,
              "input_schema": {"type": "object", "properties": {"path": {"type": "string"},
                               "limit": {"type": "integer"}}, "required": ["path"]}} for i in range(20)]
turns = []
for i in range(6):
    turns.append({"role": "user", "content": ([{"type": "tool_result", "tool_use_id": f"t{i - 1}",
                  "content": "fn main() {}\n" * 20}] if i else []) +
                  [{"type": "text", "text": f"Step {i}: read src/lib.rs and fix the \"error\" path.\n" * 10}]})
    turns.append({"role": "assistant", "content": [{"type": "text", "text": "Looking at it now. " * 40},
                  {"type": "tool_use", "id": f"t{i}", "name": "tool_1", "input": {"path": "src/lib.rs"}}]})
turns.append({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t5", "content": "ok"}]})
write("msg_agent", {"model": "m", "max_tokens": 1024,
                    "system": [{"type": "text", "text": "You are a coding agent. Follow the repository rules. " * 300,
                                "cache_control": {"type": "ephemeral"}}],
                    "tools": msg_tools, "messages": turns})
EOF

ticks() { awk '{ sub(/.*\) /, ""); print $12 + $13 }' "/proc/$1/stat"; }
status_kb() { awk -v k="$2:" '$1 == k {print $2}' "/proc/$1/status"; }
HZ=$(getconf CLK_TCK)

start_servers() {
  taskset -c "$MOCK_CPU" "$BIN/mock" "$MOCK_PORT" 1 "$TOKENS" "$GAP_US" >/dev/null 2>&1 &
  MOCK_PID=$!
  taskset -c "$GW_CPU" "$BIN/gw" "$GW_PORT" 1 "http://127.0.0.1:$MOCK_PORT" 4096 >/dev/null 2>&1 &
  GW_PID=$!
  taskset -c "$GW_CPU" "$BIN/gw" "$TR_PORT" 1 "http://127.0.0.1:$MOCK_PORT" 4096 mlx >/dev/null 2>&1 &
  TR_PID=$!
  GW_POLICY=least_loaded taskset -c "$GW_CPU" "$BIN/gw" "$LL_PORT" 1 "http://127.0.0.1:$MOCK_PORT" 4096 >/dev/null 2>&1 &
  LL_PID=$!
  rm -rf "$WORK/receipts"
  GW_RECEIPTS="$PWD/../giong-tls/tests/data/mldsa/client.key,$WORK/receipts" taskset -c "$GW_CPU" \
    "$BIN/gw" "$RC_PORT" 1 "http://127.0.0.1:$MOCK_PORT" 4096 >/dev/null 2>&1 &
  RC_PID=$!
  GW_API_KEY=sk-bench-engine-key-0123456789abcdef taskset -c "$GW_CPU" \
    "$BIN/gw" "$KY_PORT" 1 "http://127.0.0.1:$MOCK_PORT" 4096 >/dev/null 2>&1 &
  KY_PID=$!
  echo sk-bench-engine-key-0123456789abcdef >"$WORK/engine-key"
  GW_SEAL="$WORK/engine-key" taskset -c "$GW_CPU" \
    "$BIN/gw" "$SL_PORT" 1 "http://127.0.0.1:$MOCK_PORT" 4096 >/dev/null 2>"$WORK/sealed.err" &
  SL_PID=$!
  sleep 1
  # A gateway that cannot seal does not serve: say why instead of measuring
  # refused connections. What the sandbox said is kept with the results.
  if ! kill -0 "$SL_PID" 2>/dev/null; then
    echo "the sealed gateway did not start:" >&2
    cat "$WORK/sealed.err" >&2
    exit 1
  fi
  cp "$WORK/sealed.err" "$OUT/sealed-stderr.txt"
  GW_IDLE=$(status_kb "$GW_PID" VmRSS)
}

stop_servers() {
  kill "$MOCK_PID" "$GW_PID" "$TR_PID" "$LL_PID" "$RC_PID" "$KY_PID" "$SL_PID" 2>/dev/null || true
  wait "$MOCK_PID" "$GW_PID" "$TR_PID" "$LL_PID" "$RC_PID" "$KY_PID" "$SL_PID" 2>/dev/null || true
}

# run ROUND SCENARIO TARGET PATH BODY RATE CONNS
run() {
  local round=$1 scenario=$2 target=$3 path=$4 body=$5 rate=$6 conns=$7 port pid
  case $target in
    gateway) port=$GW_PORT pid=$GW_PID ;;
    translated) port=$TR_PORT pid=$TR_PID ;;
    least_loaded) port=$LL_PORT pid=$LL_PID ;;
    receipts) port=$RC_PORT pid=$RC_PID ;;
    keyed) port=$KY_PORT pid=$KY_PID ;;
    sealed) port=$SL_PORT pid=$SL_PID ;;
    *) port=$MOCK_PORT pid=$GW_PID ;;
  esac
  local log="$WORK/load.out"
  taskset -c "$LOAD_CPUS" "$BIN/load" "127.0.0.1:$port" "$path" "$WORK/$body.json" \
    "$rate" "$conns" "$SECONDS_RUN" "$WARMUP" >"$log" &
  local load=$!
  sleep "$(awk -v w="$WARMUP" 'BEGIN { print w + 0.2 }')"
  local t0 m0
  t0=$(ticks "$pid")
  m0=$(ticks "$MOCK_PID")
  sleep "$SECONDS_RUN"
  local t1 m1
  t1=$(ticks "$pid")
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
  [[ $target != direct ]] || gw_cpu=0
  echo "round=$round scenario=$scenario target=$target $line gw_cpu_us=$gw_cpu mock_cpu_us=$mock_cpu" | tee -a "$RAW"
}

SCENARIOS=(
  "small_fixed /v1/chat/completions small 1000 50 direct,gateway,receipts,keyed,sealed"
  "agent_fixed /v1/chat/completions agent 1000 50 direct,gateway,receipts"
  "small_max /v1/chat/completions small 0 32 direct,gateway,least_loaded,receipts,keyed,sealed"
  "agent_max /v1/chat/completions agent 0 32 direct,gateway,least_loaded,receipts,keyed,sealed"
  "openai_stream /v1/chat/completions small_stream 0 100 direct,gateway,receipts,keyed,sealed"
  "anthropic_stream /v1/messages anthropic_stream 0 100 direct,gateway,translated"
  "streams_1000 /v1/chat/completions small_stream 0 1000 direct,gateway"
  "msg_fixed /v1/messages msg_small 1000 50 direct,gateway,translated"
  "msg_agent_max /v1/messages msg_agent 0 32 direct,gateway,translated,least_loaded"
)

for round in $(seq 1 "$ROUNDS"); do
  start_servers
  for s in "${SCENARIOS[@]}"; do
    read -r name path body rate conns targets <<<"$s"
    [[ $name =~ $ONLY ]] || continue
    IFS=, read -r -a order <<<"$targets"
    # Rotate the order by the round.
    shift_by=$(((round - 1) % ${#order[@]}))
    order=("${order[@]:shift_by}" "${order[@]:0:shift_by}")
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
    for t in ("direct", "gateway", "translated", "least_loaded", "receipts", "keyed", "sealed"):
        if not any(r["scenario"] == s and r["target"] == t for r in rows):
            continue
        cells = []
        for key, _ in cols:
            v = get(s, t, key)
            cells.append("" if v != v or (key == "gw_cpu_us" and t == "direct") else f"{v:.0f}" if key != "gw_cpu_us" else f"{v:.1f}")
        print(f"| {s} | {t} | " + " | ".join(cells) + " |")
print()
print("Added by the gateway (median of gateway minus median of direct), by translation (translated minus gateway), by prefix routing (gateway minus least_loaded), by signed receipts (receipts minus gateway), and by the seal and the key vault (sealed minus keyed):")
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
    if any(r["scenario"] == s and r["target"] == "translated" for r in rows):
        t = lambda k: get(s, "translated", k) - get(s, "gateway", k)
        parts = [f"p50 {t('svc_p50'):+.0f} µs", f"p99 {t('svc_p99'):+.0f} µs",
                 f"CPU {t('gw_cpu_us'):+.1f} µs/request"]
        if get(s, "gateway", "ttfb_p50") == get(s, "gateway", "ttfb_p50"):
            parts += [f"first piece p50 {t('ttfb_p50'):+.0f} µs", f"gap p99 {t('gap_p99'):+.0f} µs"]
        if s.endswith("_max"):
            parts.append(f"throughput {get(s, 'translated', 'rate') / get(s, 'gateway', 'rate'):.2f}x of passthrough")
        print(f"- {s}, translated rather than passed through: " + ", ".join(parts))
    if any(r["scenario"] == s and r["target"] == "least_loaded" for r in rows):
        t = lambda k: get(s, "gateway", k) - get(s, "least_loaded", k)
        parts = [f"p50 {t('svc_p50'):+.0f} µs", f"p99 {t('svc_p99'):+.0f} µs",
                 f"CPU {t('gw_cpu_us'):+.1f} µs/request",
                 f"throughput {get(s, 'gateway', 'rate') / get(s, 'least_loaded', 'rate'):.2f}x of least_loaded"]
        print(f"- {s}, routed by prompt prefix rather than least loaded: " + ", ".join(parts))
    if any(r["scenario"] == s and r["target"] == "receipts" for r in rows):
        t = lambda k: get(s, "receipts", k) - get(s, "gateway", k)
        parts = [f"p50 {t('svc_p50'):+.0f} µs", f"p99 {t('svc_p99'):+.0f} µs",
                 f"CPU {t('gw_cpu_us'):+.1f} µs/request"]
        if s.endswith("_max"):
            parts.append(f"throughput {get(s, 'receipts', 'rate') / get(s, 'gateway', 'rate'):.2f}x of no receipts")
        print(f"- {s}, with signed receipts: " + ", ".join(parts))
    if any(r["scenario"] == s and r["target"] == "sealed" for r in rows):
        t = lambda k: get(s, "sealed", k) - get(s, "keyed", k)
        parts = [f"p50 {t('svc_p50'):+.0f} µs", f"p99 {t('svc_p99'):+.0f} µs",
                 f"CPU {t('gw_cpu_us'):+.1f} µs/request"]
        if get(s, "keyed", "ttfb_p50") == get(s, "keyed", "ttfb_p50"):
            parts += [f"first piece p50 {t('ttfb_p50'):+.0f} µs", f"gap p99 {t('gap_p99'):+.0f} µs"]
        if s.endswith("_max"):
            parts.append(f"throughput {get(s, 'sealed', 'rate') / get(s, 'keyed', 'rate'):.2f}x of unsealed")
        print(f"- {s}, sealed with the engine's key in the vault rather than unsealed with it in the configuration: " + ", ".join(parts))
print()
idle = med([float(r["gw_rss_idle_kb"]) for r in rows if r["scenario"] == "memory"])
hwm = med([float(r["gw_hwm_kb"]) for r in rows if r["scenario"] == "memory"])
print(f"Gateway memory: {idle / 1024:.1f} MiB resident idle, {hwm / 1024:.1f} MiB peak after a round (VmHWM).")
EOF
} >"$OUT/summary.md"
cat "$OUT/summary.md"
