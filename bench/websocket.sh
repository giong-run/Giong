#!/usr/bin/env bash
# giong-http's WebSocket server against Bun (uWebSockets underneath),
# fastwebsockets (hyper), tokio-tungstenite and Go's gorilla/websocket, all
# driven by the same raw-frame load generator. See websocket/.
#
#   bench/websocket.sh [server ...]     (default: all five)
#
# Method
#   * Every server runs one thread on SERVER_CPU (default 0): giong with
#     one worker, Tokio current-thread, Bun as it is, Go with
#     GOMAXPROCS=1. The load generator runs on LOAD_CPUS (default 1-3) with
#     3 Tokio threads. Compression off everywhere.
#   * echo: CONNS connections (1, 100) each with one binary message of
#     20 B, 1 KiB or 16 KiB in flight; messages/s and round-trip latency
#     (µs). Then 100 connections with 16 messages in flight each.
#   * broadcast: 1000 and 10000 subscribers, one publisher of 20 B (and
#     1 KiB) messages, one message in flight (deliveries/s and the time to
#     the last delivery) and 16 in flight (deliveries/s).
#   * idle: 10000 open connections that send nothing; the server's RSS
#     (VmRSS) before and after, per connection.
#   * Each case runs SECS seconds (default 10) after a warm-up; the best of
#     ROUNDS (default 3) rounds, servers alternated each round.
#
# Requires: cargo, bun, go, taskset. Results: bench/results/websocket/
# (raw.txt every line of every round, summary.txt, machine.txt).
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/websocket}
SERVER_CPU=${SERVER_CPU:-0}
LOAD_CPUS=${LOAD_CPUS:-1-3}
SECS=${SECS:-10}
ROUNDS=${ROUNDS:-3}
IDLE=${IDLE:-10000}
servers=("$@")
[ ${#servers[@]} -gt 0 ] || servers=(giong bun fastwebsockets tungstenite gorilla)
mkdir -p "$OUT"
ulimit -n "$(ulimit -Hn)"

echo "building..." >&2
(cd websocket && cargo build --release -q)
(cd websocket/go && go build -o gorilla-ws .)
bin=websocket/target/release

{
  echo "date: $(date -u +%Y-%m-%dT%H:%MZ)"
  echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
  echo "cores: $(nproc)"
  echo "kernel: $(uname -r)"
  echo "rustc: $(rustc --version)"
  echo "bun: $(bun --version)"
  echo "go: $(go version)"
  echo "server cpu: $SERVER_CPU, load generator cpus: $LOAD_CPUS"
  echo "commit: $(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
  echo "versions: $(cd websocket && cargo tree -e normal --depth 1 2>/dev/null \
    | grep -E 'fastwebsockets|tokio-tungstenite|tokio v|hyper v' | sed 's/^[^a-z]*//' | tr '\n' ' ')"
  echo "gorilla: $(grep gorilla websocket/go/go.mod | tr -s ' \t' ' ')"
} > "$OUT/machine.txt"

port=9200
start() {
  port=$((port + 1))
  local addr="127.0.0.1:$port"
  case $1 in
    giong) WORKERS=1 taskset -c "$SERVER_CPU" "$bin/giong-ws" "$addr" & ;;
    bun) taskset -c "$SERVER_CPU" bun websocket/bun-ws.js "$port" & ;;
    fastwebsockets) taskset -c "$SERVER_CPU" "$bin/fastws" "$addr" & ;;
    tungstenite) taskset -c "$SERVER_CPU" "$bin/tungstenite-ws" "$addr" & ;;
    gorilla) GOMAXPROCS=1 taskset -c "$SERVER_CPU" websocket/go/gorilla-ws "$addr" & ;;
  esac
  pid=$!
  addr_now=$addr
  for _ in $(seq 50); do
    (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null && return
    sleep 0.1
  done
  echo "$1 did not start" >&2
  exit 1
}
stop() { kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; }
load() { THREADS=3 taskset -c "$LOAD_CPUS" "$bin/loadgen" "$@"; }
rss() { awk '/VmRSS/ {print $2}' "/proc/$pid/status"; }

: > "$OUT/raw.txt"
for round in $(seq "$ROUNDS"); do
  for s in "${servers[@]}"; do
    echo "round $round: $s" >&2
    start "$s"
    {
      for c in 1 100; do
        for size in 20 1024 16384; do
          echo "$s $(load echo "$addr_now" $c $size "$SECS" 1)"
        done
      done
      echo "$s $(load echo "$addr_now" 100 1024 "$SECS" 16)"
      for subs in 1000 10000; do
        echo "$s $(load broadcast "$addr_now" $subs 20 "$SECS" 1)"
        echo "$s $(load broadcast "$addr_now" $subs 20 "$SECS" 16)"
      done
      echo "$s $(load broadcast "$addr_now" 1000 1024 "$SECS" 16)"
    } | tee -a "$OUT/raw.txt" >&2
    stop
    # Idle memory on a fresh server.
    start "$s"
    load echo "$addr_now" 1 20 1 1 > /dev/null
    before=$(rss)
    fifo=$(mktemp -u)
    mkfifo "$fifo"
    load idle "$addr_now" "$IDLE" 8 > "$fifo" &
    lg=$!
    read -r _ < "$fifo"
    sleep 3
    after=$(rss)
    read -r line < "$fifo"
    wait "$lg"
    rm -f "$fifo"
    echo "$s idle conns $IDLE rss_before_kb $before rss_after_kb $after bytes_per_conn $(( (after - before) * 1024 / IDLE )) $line" \
      | tee -a "$OUT/raw.txt" >&2
    stop
  done
done

# Best of the rounds per server and case: the highest msgs/s or
# deliveries/s (its latency with it), the lowest bytes per idle connection.
python3 - "$OUT/raw.txt" > "$OUT/summary.txt" <<'PY'
import re, sys, collections
best = collections.OrderedDict()
for line in open(sys.argv[1]):
    w = line.split()
    if len(w) < 3:
        continue
    server, kind = w[0], w[1]
    kv = dict(zip(w[2::2], w[3::2]))
    if kind == "idle":
        case = f"idle {kv['conns']} conns"
        score = -int(kv["bytes_per_conn"])
        value = f"{kv['bytes_per_conn']} B/conn (RSS {kv['rss_before_kb']} -> {kv['rss_after_kb']} KiB)"
    elif kind == "echo":
        case = f"echo conns {kv['conns']} size {kv['size']} pipeline {kv['pipeline']}"
        score = float(kv["msgs/s"])
        value = f"{float(kv['msgs/s']):,.0f} msg/s  p50 {kv['p50']} p99 {kv['p99']} µs"
    else:
        case = f"broadcast subs {kv['subs']} size {kv['size']} window {kv['window']}"
        score = float(kv["deliveries/s"])
        value = f"{float(kv['deliveries/s']):,.0f} deliveries/s  p50 {kv['p50']} p99 {kv['p99']} µs"
    key = (case, server)
    if key not in best or score > best[key][0]:
        best[key] = (score, value)
cases = list(dict.fromkeys(c for c, _ in best))
for c in cases:
    print(c)
    rows = [(s, v) for (cc, s), v in best.items() if cc == c]
    top = max(v[0] for _, v in rows)
    for s, (score, value) in sorted(rows, key=lambda r: -r[1][0]):
        rel = score / top if top else 1
        print(f"  {s:15} {value}   ({rel:.2f}x the best)")
    print()
PY
cat "$OUT/summary.txt"
