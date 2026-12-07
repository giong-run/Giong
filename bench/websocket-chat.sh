#!/usr/bin/env bash
# A chat room on one core: giong-http's WebSocket against Bun (uWebSockets
# underneath) and Node + ws, driven by the same raw-frame load generator.
# See websocket/ and `loadgen chat`.
#
#   bench/websocket-chat.sh [server ...]     (default: giong bun node)
#
# Method
#   * USERS (default 1000) connections to /chat; the server sends every
#     message to every user in the room (giong: one Frame queued on each,
#     Bun: its own publish, Node: ws.send in a loop). Messages are SIZE
#     (default 64) bytes, the first 8 the client's send time.
#   * The users together send RATE messages a second, each user evenly
#     spaced; RATES (default "200 500 1000 2000 4000 6000 8000 10000
#     12000 16000") is swept, one run each. A rate of R means R x USERS
#     deliveries a second offered.
#   * Each run: 2 s of warm-up, then SECS (default 6) measured. Printed:
#     messages sent/s, deliveries/s, the share of offered deliveries that
#     arrived, the time from a send to each delivery (p50/p99/p999 µs, one
#     delivery in 8 sampled), the server's CPU use (connect and warm-up
#     included) and its RSS (VmRSS) after the run.
#   * With SPLIT=1 the servers also write the time they handled each
#     message into it, and the latency is split into "to the server's
#     handler" and "from the handler on".
#   * Every server runs one thread on SERVER_CPU (default 0): giong with
#     one worker, Bun and Node as they are. The load generator runs on
#     LOAD_CPUS (default 1-3) with 3 Tokio threads. One server process
#     serves the whole sweep, so RSS is the high-water mark so far.
#
# Requires: cargo, bun, node (npm install in websocket/node first), taskset.
# Results: bench/results/websocket-chat/ (raw.txt, machine.txt).
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/websocket-chat}
SERVER_CPU=${SERVER_CPU:-0}
LOAD_CPUS=${LOAD_CPUS:-1-3}
USERS=${USERS:-1000}
SIZE=${SIZE:-64}
SECS=${SECS:-6}
RATES=${RATES:-"200 500 1000 2000 4000 6000 8000 10000 12000 16000"}
servers=("$@")
[ ${#servers[@]} -gt 0 ] || servers=(giong bun node)
mkdir -p "$OUT"
ulimit -n "$(ulimit -Hn)"

echo "building..." >&2
(cd websocket && cargo build --release -q)
bin=websocket/target/release

{
  echo "date: $(date -u +%Y-%m-%dT%H:%MZ)"
  echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
  echo "cores: $(nproc)"
  echo "kernel: $(uname -r)"
  echo "rustc: $(rustc --version)"
  echo "bun: $(bun --version 2>/dev/null || echo none)"
  echo "node: $(node --version 2>/dev/null || echo none), ws $(node -p "require('./websocket/node/node_modules/ws/package.json').version" 2>/dev/null || echo none)"
  echo "server cpu: $SERVER_CPU, load generator cpus: $LOAD_CPUS"
  echo "users: $USERS, size: $SIZE, secs: $SECS"
  echo "commit: $(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
} > "$OUT/machine.txt"

port=9300
for s in "${servers[@]}"; do
  port=$((port + 1))
  addr="127.0.0.1:$port"
  case $s in
    giong) WORKERS=1 taskset -c "$SERVER_CPU" "$bin/giong-ws" "$addr" & ;;
    bun) taskset -c "$SERVER_CPU" bun websocket/bun-ws.js "$port" & ;;
    node) taskset -c "$SERVER_CPU" node websocket/node/node-ws.js "$port" & ;;
    *) echo "unknown server $s" >&2; exit 1 ;;
  esac
  pid=$!
  for _ in $(seq 50); do
    (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null && break
    sleep 0.1
  done
  tck=$(getconf CLK_TCK)
  for r in $RATES; do
    c0=$(awk '{print $14+$15}' "/proc/$pid/stat"); t0=$(date +%s.%N)
    out=$(THREADS=3 taskset -c "$LOAD_CPUS" "$bin/loadgen" chat "$addr" "$USERS" "$r" "$SIZE" "$SECS")
    c1=$(awk '{print $14+$15}' "/proc/$pid/stat"); t1=$(date +%s.%N)
    rss=$(awk '/VmRSS/ {print $2}' "/proc/$pid/status")
    cpu=$(python3 -c "print(round(($c1-$c0)/$tck/($t1-$t0)*100))")
    first=$(head -1 <<< "$out")
    echo "$s $first cpu% $cpu rss_kb $rss" | tee -a "$OUT/raw.txt" >&2
    tail -n +2 <<< "$out" | sed "s/^/$s /" | tee -a "$OUT/raw.txt" >&2
  done
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
done
