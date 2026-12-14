#!/usr/bin/env bash
# Resident memory of idle keep-alive connections with `rescue_after`, two workers.
#
#   bench/results/rescue/idle.sh LABEL BIN [ROUNDS]
#
# BIN is bench/giong-http built with `--features rescue`. For rescue_after on (1 ms) and
# off, each driver (io_uring, epoll) and each count (1,000 and 10,000), ROUNDS times:
# start BIN with two workers on CPUs 0-1, open and close 64 connections with bench/hold
# (one GET /json each), read VmRSS ("warm"), open COUNT connections the same way and hold
# them idle, wait 5 s (they park after 1 s, and a burst's memory goes back within another),
# read VmRSS ("idle"). Prints one CSV row per run:
# label,rescue,driver,conns,round,warm_kib,idle_kib,open,bytes_per_conn
# where bytes_per_conn = (idle - warm) * 1024 / conns. Needs taskset, ss and bench/hold
# built (cargo build --release in bench/hold).
set -uo pipefail
LABEL=$1 BIN=$2 ROUNDS=${3:-3}
HOLD="$(cd "$(dirname "$0")/../.." && pwd)/hold/target/release/bench-hold"
PORT=3009
ulimit -n 65536 2>/dev/null || true
hold() { # count: opens them, prints the pid once they are all in place
  local log; log=$(mktemp)
  taskset -c 2-3 "$HOLD" 127.0.0.1:$PORT "$1" idle /json >"$log" 2>&1 &
  local c=$!
  for _ in $(seq 1200); do grep -q ready "$log" && break; sleep 0.1; done
  rm -f "$log"
  echo $c
}
for rescue in on off; do
  env=(GIONG_WORKERS=2)
  [ $rescue = on ] && env+=(GIONG_RESCUE_AFTER_US=1000)
  for driver in uring epoll; do
    for n in 1000 10000; do
      for r in $(seq "$ROUNDS"); do
        env "${env[@]}" GIONG_DRIVER=$driver taskset -c 0-1 "$BIN" >/dev/null 2>&1 &
        p=$!
        for _ in $(seq 50); do (echo >/dev/tcp/127.0.0.1/$PORT) 2>/dev/null && break; sleep 0.1; done
        c=$(hold 64); kill "$c"; wait "$c" 2>/dev/null
        sleep 3
        w=$(awk '/VmRSS/{print $2}' /proc/$p/status)
        c=$(hold "$n")
        sleep 5
        i=$(awk '/VmRSS/{print $2}' /proc/$p/status)
        o=$(ss -Htn state established "( sport = :$PORT )" | wc -l)
        kill "$c"; wait "$c" 2>/dev/null
        kill $p; wait $p 2>/dev/null
        echo "$LABEL,$rescue,$driver,$n,$r,$w,$i,$o,$(( (i - w) * 1024 / n ))"
      done
    done
  done
done
