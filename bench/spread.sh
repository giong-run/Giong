#!/usr/bin/env bash
# Does a service come back after a slow spell, when its clients reuse the
# connection they used last? With and without Server::spread_connections.
#
#   bench/spread.sh            3 rounds, about 14 minutes
#   ROUNDS=1 bench/spread.sh
#
# Two workers (bench/spread/server), one client (bench/spread/load) that
# sends requests at random times whatever becomes of the others, and waits a
# second for each. 15 s of warm-up and normal load, 10 s in which queries take
# three times as long (computations 1.6 times), then 30 s of normal load again.
#
#   db    each worker has 4 places of 10 ms (a pool of 4 connections and a
#         query of 10 ms), for which a request waits 300 ms at most and then
#         gets a 503; 530 requests/s, two thirds of what both can do; up to 3
#         attempts
#   cpu   a handler that computes for 2 ms, 670 requests/s: two thirds; one
#         attempt (with more, the attempts alone keep both workers full for
#         good, on or off: what Server::max_queue_delay is for)
#   even  as db, without the slow spell: what the option does when nothing
#         is wrong
#
# With and without the option, the same requests at the same moments. The db
# and even cases run all at once (8 services and their clients, which take
# little of the machine), the cpu ones one after the other.
#
# Raw data (a line per second and run) and the table: bench/results/spread/
set -euo pipefail
cd "$(dirname "$0")"
ROUNDS=${ROUNDS:-3}
OUT=${OUT:-results/spread}
PORT=${PORT:-24300}
mkdir -p "$OUT"
rm -f "$OUT"/*-r[0-9]*.csv
(cd spread/server && cargo build --release -q)
(cd spread/load && cargo build --release -q)
SERVER=${SERVER:-spread/server/target/release/bench-spread-server}
LOAD=spread/load/target/release/bench-spread-load

pids=()
trap 'kill "${pids[@]}" 2>/dev/null || true' EXIT

run() { # case driver spread round port
  local name=$1-$2-$3-r$4 path=/db rate=530 attempts=3 slow=(15 25) server load
  case $1 in
    cpu) path=/cpu rate=670 attempts=1 ;;
    even) slow=(0 0) ;;
  esac
  GIONG_DRIVER=$2 "$SERVER" "$5" 2 "$([ "$3" = on ] && echo 1 || echo 0)" "${slow[@]}" \
    >"$OUT/$name.workers.csv" &
  server=$!
  pids+=("$server")
  sleep 0.5
  "$LOAD" "$5" "$path" "$rate" 55 "$attempts" "$4" "$OUT/$name.csv" &
  load=$!
  pids+=("$load")
  wait "$load"
  kill "$server"
  wait "$server" || true
}

for round in $(seq "$ROUNDS"); do
  # The services that wait take little of the machine: all at once.
  i=0
  running=()
  for case in db even; do
    for driver in io_uring epoll; do
      for spread in off on; do
        run "$case" "$driver" "$spread" "$round" $((PORT + i)) &
        running+=($!)
        i=$((i + 1))
      done
    done
  done
  wait "${running[@]}"
  # The one that computes needs its two processors: one after the other, in
  # turns of the order.
  for driver in io_uring epoll; do
    order=(off on)
    [ $((round % 2)) = 0 ] && order=(on off)
    for spread in "${order[@]}"; do
      run cpu "$driver" "$spread" "$round" "$PORT"
    done
  done
done
python3 spread/summary.py "$OUT" | tee "$OUT/summary.md"
