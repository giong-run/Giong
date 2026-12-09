#!/usr/bin/env bash
# More requests than the server can serve: how many does it still answer in
# time? Compares giong-http without and with `Server::max_queue_delay`, and
# axum (Tokio) without and with tower's ConcurrencyLimit behind LoadShed, the
# usual protection on Tokio.
#
#   bench/overload.sh [rounds] [seconds]
#
# Method
#   * One server thread pinned to CPU 0 (giong: GIONG_WORKERS=1; axum:
#     TOKIO_WORKER_THREADS=1); the load generator (bench/lab/loadgen, raw
#     epoll, no runtime) on CPUs 2-3.
#   * Every request is `/compute?n=24` (about 115 us of CPU): one core serves
#     about 8,400 a second, closed loop, on either server (measured before
#     each run set, line `capacity`).
#   * Open loop at RATES requests/s (default 0.8x, 1.5x and 2x of 8,500) over
#     CONNS connections (1,000), one request at a time per connection. A
#     request's latency counts from when it fell due, not from when it was
#     sent (no coordinated omission): a server that falls behind is charged
#     for the wait.
#   * In time = a 2xx answered within SLO_MS (100 ms) of its due time.
#     `in_slo_rps` is the goodput that matters; `non_2xx` are refusals
#     (503); `p99_2xx_ms` is the latency of the answers that were served.
#   * giong `on`: max_queue_delay = DELAY_MS (20). axum `shed`:
#     ConcurrencyLimit(LIMIT) behind LoadShed, LIMIT = 128 (about 15 ms of
#     queued work at 115 us each: a limit has to be tuned to the work, the
#     delay target does not).
#
# Requires: cargo, python3, taskset, 4 CPUs.
# Results: bench/results/overload/ (raw JSON per run, and a summary table).
set -euo pipefail
cd "$(dirname "$0")"
ROUNDS=${1:-3}
SECS=${2:-15}
CONNS=${CONNS:-1000}
SLO_MS=${SLO_MS:-100}
DELAY_MS=${DELAY_MS:-20}
LIMIT=${LIMIT:-128}
RATES=${RATES:-"6800 12750 17000"}
PATH_Q='/compute?n=24'
OUT=results/overload
mkdir -p "$OUT"
STAMP=$(date -u +%Y%m%dT%H%MZ)
RAW="$OUT/raw-$STAMP.jsonl"

(cd lab/loadgen && cargo build --release -q)
(cd giong-http && cargo build --release -q)
(cd axum && cargo build --release -q)
LG=lab/loadgen/target/release/lab-loadgen
GIONG=giong-http/target/release/bench-giong-http
AXUM=axum/target/release/bench-axum

wait_port() {
  for _ in $(seq 100); do
    if (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; then return 0; fi
    sleep 0.1
  done
  echo "server on port $1 did not start" >&2
  exit 1
}

# server name, port, env...; starts it pinned to CPU 0
start() {
  local port=$1
  shift
  env "$@" taskset -c 0 "${SERVER_BIN}" >/dev/null 2>"$OUT/server-stderr.log" &
  SERVER_PID=$!
  wait_port "$port"
}

stop() {
  kill "$SERVER_PID" 2>/dev/null || true
  wait "$SERVER_PID" 2>/dev/null || true
  sleep 1
}

load() { # port rate label
  local json
  json=$(taskset -c 2,3 "$LG" --addr "127.0.0.1:$1" --conns "$CONNS" --threads 2 \
    --duration "$SECS" --warmup 3 --rate "$2" --slo-ms "$SLO_MS" --mix "$PATH_Q@1")
  echo "{\"label\":\"$3\",\"round\":$ROUND,\"run\":$json}" >>"$RAW"
}

capacity() { # port label
  local json
  json=$(taskset -c 2,3 "$LG" --addr "127.0.0.1:$1" --conns 64 --threads 2 \
    --duration 5 --warmup 1 --mix "$PATH_Q@1")
  echo "{\"label\":\"$2\",\"round\":$ROUND,\"capacity\":$json}" >>"$RAW"
}

# Every run starts a fresh server, so that no run inherits the share of
# requests the last one left the server admitting.
for ROUND in $(seq "$ROUNDS"); do
  for driver in io_uring epoll; do
    SERVER_BIN=$GIONG
    start 3009 GIONG_WORKERS=1 GIONG_DRIVER=$driver
    capacity 3009 "giong-$driver"
    stop
    for mode in off on; do
      envs=(GIONG_WORKERS=1 GIONG_DRIVER=$driver)
      [ "$mode" = on ] && envs+=(GIONG_MAX_QUEUE_DELAY_MS=$DELAY_MS)
      for rate in $RATES; do
        start 3009 "${envs[@]}"
        load 3009 "$rate" "giong-$driver-$mode"
        stop
      done
    done
  done
  SERVER_BIN=$AXUM
  start 3003 TOKIO_WORKER_THREADS=1
  capacity 3003 "axum"
  stop
  for mode in off shed; do
    envs=(TOKIO_WORKER_THREADS=1)
    [ "$mode" = shed ] && envs+=(LOAD_SHED=$LIMIT)
    for rate in $RATES; do
      start 3003 "${envs[@]}"
      load 3003 "$rate" "axum-$mode"
      stop
    done
  done
done

python3 - "$RAW" "$SLO_MS" <<'EOF' | tee "$OUT/summary-$STAMP.md"
import json, sys, statistics
from collections import defaultdict
rows = [json.loads(l) for l in open(sys.argv[1])]
cap = defaultdict(list)
runs = defaultdict(list)
for r in rows:
    if "capacity" in r:
        cap[r["label"]].append(r["capacity"]["rps"])
    else:
        runs[(r["label"], r["run"]["rate"])].append(r["run"])
med = statistics.median
print(f"# bench/overload.sh: median of {max(len(v) for v in runs.values())} rounds; in time = 2xx within {sys.argv[2]} ms of due")
print()
print("| server | capacity req/s (closed loop) |")
print("|---|---:|")
for k, v in sorted(cap.items()):
    print(f"| {k} | {med(v):.0f} |")
print()
print("| server | offered req/s | in time req/s | served 2xx req/s | refused req/s | p50 2xx ms | p99 2xx ms | errors |")
print("|---|---:|---:|---:|---:|---:|---:|---:|")
for (label, rate), v in sorted(runs.items(), key=lambda kv: (kv[0][1], kv[0][0])):
    d = v[0]["duration_s"]
    print(f"| {label} | {rate:.0f} | {med([x['in_slo_rps'] for x in v]):.0f} | "
          f"{med([x['ok_2xx'] / d for x in v]):.0f} | {med([x['non_2xx_measured'] / d for x in v]):.0f} | "
          f"{med([x['latency_2xx']['p50_us'] for x in v]) / 1000:.1f} | "
          f"{med([x['latency_2xx']['p99_us'] for x in v]) / 1000:.1f} | "
          f"{med([x['errors'] + x['connect_errors'] for x in v]):.0f} |")
EOF
