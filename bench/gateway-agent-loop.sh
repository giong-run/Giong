#!/usr/bin/env bash
# B5: what giong-gateway adds to a coding agent's session. An agent sends
# TURNS turns one after another, each with the system prompt, the tool
# definitions and the whole conversation so far (tool calls and their
# results), and waits for each streamed answer before the next
# (bench/gateway/src/bin/agent_loop.rs). The engine is the mock of
# bench/gateway.sh, answering at once, so the difference in a session's
# wall time is the gateway's.
#
#   bench/gateway-agent-loop.sh
#
# Method
#   * mock (1 worker) on MOCK_CPU, the gateway (1 worker) on GW_CPU, the agent
#     on AGENT_CPU; one session at a time.
#   * Targets: direct_openai, direct_anthropic (the mock), giong_openai,
#     giong_anthropic (passthrough to a llama.cpp backend) and
#     translated_anthropic (the backend is MLX, which speaks only OpenAI's
#     API: each request is translated and its answer back).
#   * SESSIONS sessions of TURNS turns per run; SYSTEM_KB KiB of system
#     prompt, RESULT_KB KiB per tool result, TOKENS events per answer sent
#     GAP_US apart. The targets run in an order that rotates each of ROUNDS
#     rounds, mock and gateway started fresh for each run.
#   * Besides wall time, the gateway's CPU time over the measured sessions
#     (every thread's run time from /proc/PID/task/*/schedstat), per turn:
#     one request at a time makes each hop wait for a CPU to wake up, which
#     on a VM moves wall time between runs far more than the gateway's work.
#     The mock's CPU per turn is there to compare: an HTTP server that reads
#     the same request and streams the same answer. On loopback, the kernel's
#     TCP work for what a process sends is mostly counted to that process.
#
# raw.txt holds every run as key=value, summary.md the medians.
# Results: bench/results/gateway/<date>-agent-loop.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-agent-loop}
ROUNDS=${ROUNDS:-9}
SESSIONS=${SESSIONS:-20}
TURNS=${TURNS:-30}
SYSTEM_KB=${SYSTEM_KB:-12}
RESULT_KB=${RESULT_KB:-2}
TOKENS=${TOKENS:-20}
GAP_US=${GAP_US:-0}
MOCK_CPU=${MOCK_CPU:-0}
GW_CPU=${GW_CPU:-1}
AGENT_CPU=${AGENT_CPU:-2}
MOCK_PORT=${MOCK_PORT:-18171}
GW_PORT=${GW_PORT:-18170}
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
  echo "giong=$(git -C .. rev-parse --short HEAD)"
  echo "sessions=$SESSIONS turns=$TURNS system_kb=$SYSTEM_KB result_kb=$RESULT_KB tokens=$TOKENS gap_us=$GAP_US rounds=$ROUNDS"
} >"$OUT/env.txt"

# Nanoseconds every thread of PID has run.
cpu_ns() {
  if [ -z "$1" ]; then echo 0; return; fi
  cat /proc/"$1"/task/*/schedstat 2>/dev/null | awk '{s += $1} END {print s + 0}'
}

wait_port() {
  for _ in $(seq 1 100); do
    (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0
    sleep 0.05
  done
  echo "port $1 never opened" >&2
  return 1
}

run() { # ROUND TARGET
  local round=$1 target=$2 port=$GW_PORT api=${2##*_} gw=""
  taskset -c "$MOCK_CPU" "$BIN/mock" "$MOCK_PORT" 1 "$TOKENS" "$GAP_US" >/dev/null 2>&1 &
  local mock=$!
  PIDS+=($!)
  case $target in
    direct_*) port=$MOCK_PORT ;;
    giong_*)
      taskset -c "$GW_CPU" "$BIN/gw" "$GW_PORT" 1 "http://127.0.0.1:$MOCK_PORT" 64 llama_cpp >/dev/null 2>&1 &
      gw=$!
      PIDS+=($!) ;;
    translated_*)
      taskset -c "$GW_CPU" "$BIN/gw" "$GW_PORT" 1 "http://127.0.0.1:$MOCK_PORT" 64 mlx >/dev/null 2>&1 &
      gw=$!
      PIDS+=($!) ;;
  esac
  wait_port "$MOCK_PORT"
  wait_port "$port"
  # One session first, not counted: connections, caches and page faults.
  taskset -c "$AGENT_CPU" "$BIN/agent_loop" "127.0.0.1:$port" "$api" 1 "$TURNS" "$SYSTEM_KB" "$RESULT_KB" >/dev/null
  local line before after mock_before mock_after
  before=$(cpu_ns "$gw")
  mock_before=$(cpu_ns "$mock")
  line=$(taskset -c "$AGENT_CPU" "$BIN/agent_loop" "127.0.0.1:$port" "$api" "$SESSIONS" "$TURNS" "$SYSTEM_KB" "$RESULT_KB")
  after=$(cpu_ns "$gw")
  mock_after=$(cpu_ns "$mock")
  stop
  echo "round=$round target=$target $line gw_cpu_us_per_turn=$(((after - before) / 1000 / SESSIONS / TURNS)) mock_cpu_us_per_turn=$(((mock_after - mock_before) / 1000 / SESSIONS / TURNS))" | tee -a "$RAW"
}

TARGETS=(direct_openai giong_openai direct_anthropic giong_anthropic translated_anthropic)
n=${#TARGETS[@]}
for round in $(seq 1 "$ROUNDS"); do
  for k in $(seq 0 $((n - 1))); do
    run "$round" "${TARGETS[$(((k + round) % n))]}"
  done
done

python3 - "$OUT" "$TURNS" <<'PY'
import statistics, sys
out, turns = sys.argv[1], int(sys.argv[2])
rows = [dict(kv.split("=", 1) for kv in l.split()) for l in open(f"{out}/raw.txt") if l.strip()]
env = open(f"{out}/env.txt").read().strip().replace("\n", "; ")
def med(t, k):
    v = [float(r[k]) for r in rows if r["target"] == t]
    return statistics.median(v), min(v), max(v)
s = open(f"{out}/summary.md", "w")
s.write(f"# B5: a {turns}-turn agent session through giong-gateway\n\n{env}\n\n")
s.write("Medians over rounds (range in brackets). Added = target minus direct on the same API.\n\n")
s.write("| target | session p50 | added per session | added per turn | turn p50 | turn p99 | gateway CPU per turn | engine (mock) CPU per turn | errors |\n|---|---|---|---|---|---|---|---|---|\n")
for t in ["direct_openai", "giong_openai", "direct_anthropic", "giong_anthropic", "translated_anthropic"]:
    if not any(r["target"] == t for r in rows):
        continue
    wall, lo, hi = med(t, "wall_p50")
    base = med("direct_" + t.rsplit("_", 1)[1], "wall_p50")[0]
    added = "" if t.startswith("direct") else f"{(wall - base) / 1000:+.2f} ms"
    per_turn = "" if t.startswith("direct") else f"{(wall - base) / turns:+.0f} us"
    errors = sum(int(r["errors"]) for r in rows if r["target"] == t)
    cpu = "" if t.startswith("direct") else f"{med(t, 'gw_cpu_us_per_turn')[0]:.0f} us"
    s.write(f"| {t} | {wall / 1000:.2f} ms [{lo / 1000:.2f}-{hi / 1000:.2f}] | {added} | {per_turn} | "
            f"{med(t, 'turn_p50')[0]:.0f} us | {med(t, 'turn_p99')[0]:.0f} us | {cpu} | {med(t, 'mock_cpu_us_per_turn')[0]:.0f} us | {errors} |\n")
s.close()
print(open(f"{out}/summary.md").read())
PY
