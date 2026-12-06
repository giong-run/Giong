#!/usr/bin/env bash
# Resident memory after load, and how it settles once the load stops.
#
#   bench/rss-settle.sh [rounds]
#
#   BINS="main=/path/to/bench-giong change=giong/target/release/bench-giong" \
#     OUT=results/quiet-release bench/rss-settle.sh 5
#       measures those builds of bench/giong (port 3006) beside tokio-raw.
#
# Each round starts every server afresh, pinned to SERVER_CPU, and drives it
# with bench/run.sh's load from LOAD_CPU (json, users and compute?n=25 for
# SECS seconds each, then the pipelined json): then reads its RSS right
# away, as bench/run.sh does, and again 0.5, 1.5 and 3 s later with no load.
# Servers run in interleaved rounds. Two cores:
#   SERVER_CPU=2,3 LOAD_CPU=0,1 WRK_THREADS=2 CONNS=100 bench/rss-settle.sh
#
# The requests per second of each load go in the same row.
#
# Requires: wrk, cargo, python3. Results: $OUT/raw.csv and $OUT/summary.txt.
set -euo pipefail
cd "$(dirname "$0")"

ROUNDS=${1:-5}
SECS=${SECS:-3}
SERVER_CPU=${SERVER_CPU:-1}
LOAD_CPU=${LOAD_CPU:-0}
CONNS=${CONNS:-50}
WRK_THREADS=${WRK_THREADS:-1}
OUT=${OUT:-results/rss-settle}
mkdir -p "$OUT"
CSV="$OUT/raw.csv"

declare -A CMD PORT
NAMES=()
if [[ -n "${BINS:-}" ]]; then
  for pair in $BINS; do
    NAMES+=("${pair%%=*}")
    CMD[${pair%%=*}]="${pair#*=}"
    PORT[${pair%%=*}]=3006
  done
else
  echo "building..." >&2
  (cd giong && cargo build --release -q)
  NAMES+=(giong)
  CMD[giong]=giong/target/release/bench-giong
  PORT[giong]=3006
fi
echo "building..." >&2
(cd tokio-raw && cargo build --release -q)
NAMES+=(tokio-raw)
CMD[tokio-raw]=tokio-raw/target/release/bench-tokio-raw
PORT[tokio-raw]=3005

rss() { ps -o rss= -p "$1" | tr -d ' '; }

echo "server,round,rss_kb_0s,rss_kb_0.5s,rss_kb_1.5s,rss_kb_3s,rps_json,rps_users,rps_compute,rps_pipelined" > "$CSV"
for round in $(seq 1 "$ROUNDS"); do
  for s in "${NAMES[@]}"; do
    taskset -c "$SERVER_CPU" ${CMD[$s]} >/dev/null 2>&1 &
    pid=$!
    sleep 1.2
    base="http://127.0.0.1:${PORT[$s]}"
    rps=()
    for ep in json users "compute?n=25"; do
      rps+=("$(taskset -c "$LOAD_CPU" wrk -t"$WRK_THREADS" -c"$CONNS" -d"${SECS}s" "$base/$ep" 2>&1 \
        | awk '/Requests\/sec/ {print $2}')")
    done
    rps+=("$(taskset -c "$LOAD_CPU" wrk -t"$WRK_THREADS" -c"$CONNS" -d"${SECS}s" -s pipeline.lua "$base" 2>&1 \
      | awk '/Requests\/sec/ {print $2}')")
    a=$(rss $pid); sleep 0.5; b=$(rss $pid); sleep 1; c=$(rss $pid); sleep 1.5; d=$(rss $pid)
    echo "$s,$round,$a,$b,$c,$d,${rps[0]},${rps[1]},${rps[2]},${rps[3]}" >> "$CSV"
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    sleep 0.5
    echo "round $round/$ROUNDS: $s done" >&2
  done
done

python3 - "$CSV" <<'PY' | tee "$OUT/summary.txt"
import csv, statistics, sys
rows = list(csv.DictReader(open(sys.argv[1])))
cols = ["rss_kb_0s", "rss_kb_0.5s", "rss_kb_1.5s", "rss_kb_3s"]
servers = []
for r in rows:
    if r["server"] not in servers: servers.append(r["server"])
print("RSS after load, MB: median (min-max)")
print(f"{'server':<12}" + "".join(f"{c[7:]:>20}" for c in cols))
for s in servers:
    sel = [r for r in rows if r["server"] == s]
    cells = []
    for c in cols:
        v = [int(r[c]) / 1024 for r in sel]
        cells.append(f"{statistics.median(v):.2f} ({min(v):.2f}-{max(v):.2f})")
    print(f"{s:<12}" + "".join(f"{x:>20}" for x in cells))
rcols = ["rps_json", "rps_users", "rps_compute", "rps_pipelined"]
print()
print("Requests per second of the load: median (min-max)")
print(f"{'server':<12}" + "".join(f"{c[4:]:>26}" for c in rcols))
for s in servers:
    sel = [r for r in rows if r["server"] == s]
    cells = []
    for c in rcols:
        v = [float(r[c]) for r in sel]
        cells.append(f"{statistics.median(v):.0f} ({min(v):.0f}-{max(v):.0f})")
    print(f"{s:<12}" + "".join(f"{x:>26}" for x in cells))
PY
