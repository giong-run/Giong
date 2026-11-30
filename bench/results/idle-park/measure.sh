#!/usr/bin/env bash
# Resident memory of idle keep-alive connections on bench/giong-web, one worker.
#
#   bench/results/idle-park/measure.sh LABEL BIN [ROUNDS]
#
# For each driver (io_uring, epoll) and each count (1,000 and 10,000), ROUNDS times: start
# BIN on CPUs 0-1, warm it with wrk (8 connections, 5 s, GET /users), read VmRSS
# ("warm"), open COUNT connections with bench/hold (one GET /json each, then they stay
# open and silent), wait 3 s, read VmRSS ("idle"). Prints one CSV row per run:
# label,driver,conns,round,warm_kib,idle_kib,open,bytes_per_conn
# where bytes_per_conn = (idle - warm) * 1024 / conns. Needs wrk, taskset and
# bench/hold built (cargo build --release in bench/hold).
set -uo pipefail
LABEL=$1 BIN=$2 ROUNDS=${3:-3}
HOLD="$(cd "$(dirname "$0")/../.." && pwd)/hold/target/release/bench-hold"
PORT=3011
ulimit -n 65536 2>/dev/null || true
for driver in uring epoll; do
  for n in 1000 10000; do
    for r in $(seq "$ROUNDS"); do
      env GIONG_WORKERS=1 GIONG_DRIVER=$driver taskset -c 0-1 "$BIN" >/dev/null 2>&1 &
      p=$!
      for _ in $(seq 50); do (echo >/dev/tcp/127.0.0.1/$PORT) 2>/dev/null && break; sleep 0.1; done
      taskset -c 2-3 wrk -t1 -c8 -d5s http://127.0.0.1:$PORT/users >/dev/null 2>&1
      sleep 2
      w=$(awk '/VmRSS/{print $2}' /proc/$p/status)
      log=$(mktemp)
      taskset -c 2-3 "$HOLD" 127.0.0.1:$PORT "$n" idle /json >"$log" 2>&1 &
      c=$!
      for _ in $(seq 1200); do grep -q ready "$log" && break; sleep 0.1; done
      sleep 3
      i=$(awk '/VmRSS/{print $2}' /proc/$p/status)
      o=$(ss -Htn state established "( sport = :$PORT )" | wc -l)
      kill $c; wait $c 2>/dev/null
      kill $p; wait $p 2>/dev/null
      rm -f "$log"
      echo "$LABEL,$driver,$n,$r,$w,$i,$o,$(( (i - w) * 1024 / n ))"
    done
  done
done
