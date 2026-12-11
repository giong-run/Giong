#!/usr/bin/env bash
# Builder::lifo_slot off and on, in wall-clock time (the instruction counts
# are scripts/instr.py's: see README.md here).
#
#   bench/results/lifo-slot/run.sh [rounds] [out-dir]
#
# Builds what it runs unless given (each in a target directory of its own):
#   INSTR   bench/instr's bench-instr built with `--features lanes`
#   CORE    bench/core's bench-core
#   HTTP    bench/giong-http's bench-giong-http
# PARTS (default "micro core http") picks the parts. The slot is turned on
# with GIONG_LIFO_SLOT=1, which every runtime whose builder does not set
# Builder::lifo_slot reads (all three programs build theirs that way).
#
#   micro   bench-instr's cases, timed: ns per operation, setup included,
#           pinned to one core (MICRO_CPU, default 2)
#   core    bench/core's Gióng workloads, pinned to CORE_CPUS (default 1-2)
#   http    one worker (pinned to SERVER_CPU, default 1) of
#           bench-giong-http: wrk (HTTP/1.1, 64 connections, /json) and h2load
#           (HTTP/2 with prior knowledge, 16 connections of 10 streams, and 2
#           connections of 100 streams) on LOAD_CPUS (default 2-3)
#
# Off and on alternate within each round, so that a change in the machine's
# load hits both alike.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
ROUNDS=${1:-5}
OUT=${2:-$ROOT/bench/results/lifo-slot}
PARTS=${PARTS:-"micro core http"}
T=${TARGET_BASE:-$ROOT/target/lifo-slot}
if [ -z "${INSTR:-}" ]; then
    (cd "$ROOT/bench/instr" && CARGO_TARGET_DIR=$T/instr cargo build --release --locked --features lanes --quiet)
    INSTR=$T/instr/release/bench-instr
fi
if [ -z "${CORE:-}" ]; then
    (cd "$ROOT/bench/core" && CARGO_TARGET_DIR=$T/core cargo build --release --quiet)
    CORE=$T/core/release/bench-core
fi
if [ -z "${HTTP:-}" ]; then
    (cd "$ROOT/bench/giong-http" && CARGO_TARGET_DIR=$T/http cargo build --release --quiet)
    HTTP=$T/http/release/bench-giong-http
fi
mkdir -p "$OUT"

if [[ " $PARTS " == *" micro "* ]]; then
    MICRO_CPU=${MICRO_CPU:-2}
    CASES=${CASES:-"rr-busy pingpong channel spawn yield tcp-echo http1 h2 h2-streams redis-get"}
    echo "round,case,lifo,ops,ns_per_op" >"$OUT/micro.csv"
    for round in $(seq "$ROUNDS"); do
        for c in $CASES; do
            case $c in
                rr-busy) n=20000 ;;
                h2-streams) n=5000 ;;
                h2 | http1 | tcp-echo | redis-get) n=50000 ;;
                *) n=1000000 ;;
            esac
            for lifo in 0 1; do
                s=$(date +%s%N)
                GIONG_LIFO_SLOT=$lifo taskset -c "$MICRO_CPU" "$INSTR" run "$c" "$n" 500 >/dev/null
                e=$(date +%s%N)
                echo "$round,$c,$lifo,$n,$(( (e - s) / n ))" >>"$OUT/micro.csv"
            done
        done
        echo "micro: round $round done" >&2
    done
fi

if [[ " $PARTS " == *" core "* ]]; then
    CORE_CPUS=${CORE_CPUS:-1-2}
    WORKLOADS=${WORKLOADS:-"spawn yield pingpong mpsc bounded oneshot chain timers timeout xthread tcp-rr"}
    echo "round,lifo,runtime,workload,ops,wall_ns,cpu_ns" >"$OUT/core.csv"
    for round in $(seq "$ROUNDS"); do
        for w in $WORKLOADS; do
            for lifo in 0 1; do
                GIONG_LIFO_SLOT=$lifo taskset -c "$CORE_CPUS" "$CORE" giong "$w" | tr -d '\r' |
                    sed "s/^/$round,$lifo,/" >>"$OUT/core.csv"
            done
        done
        echo "core: round $round done" >&2
    done
fi

if [[ " $PARTS " == *" http "* ]]; then
    SERVER_CPU=${SERVER_CPU:-1}
    LOAD_CPUS=${LOAD_CPUS:-2-3}
    SECS=${SECS:-10}
    echo "round,lifo,load,requests_per_s,mean_latency_us,server_cpu_s" >"$OUT/http.csv"
    for round in $(seq "$ROUNDS"); do
        for lifo in 0 1; do
            GIONG_LIFO_SLOT=$lifo GIONG_WORKERS=1 taskset -c "$SERVER_CPU" "$HTTP" &
            pid=$!
            sleep 1
            for load in wrk-64 h2-16x10 h2-2x100; do
                before=$(awk '{print $14 + $15}' /proc/$pid/stat)
                case $load in
                    wrk-64)
                        r=$(taskset -c "$LOAD_CPUS" wrk -t2 -c64 -d"${SECS}s" --latency http://127.0.0.1:3009/json)
                        rps=$(echo "$r" | awk '/Requests\/sec/ {print $2}')
                        lat=$(echo "$r" | awk '/^ +Latency +[0-9]/ {v=$2; if (v ~ /ms$/) {sub(/ms/,"",v); v*=1000} else if (v ~ /us$/) {sub(/us/,"",v)} else if (v ~ /s$/) {sub(/s/,"",v); v*=1000000}; print v}')
                        ;;
                    h2-16x10 | h2-2x100)
                        if [ $load = h2-16x10 ]; then c=16; m=10; else c=2; m=100; fi
                        r=$(taskset -c "$LOAD_CPUS" h2load -t2 -c$c -m$m -D"$SECS" http://127.0.0.1:3009/json)
                        rps=$(echo "$r" | awk '/^finished in/ {print $4}')
                        lat=$(echo "$r" | awk '/^time for request:/ {v=$6; if (v ~ /ms$/) {sub(/ms/,"",v); v*=1000} else if (v ~ /us$/) {sub(/us/,"",v)}; print v}')
                        ;;
                esac
                after=$(awk '{print $14 + $15}' /proc/$pid/stat)
                cpu=$(python3 -c "print(($after - $before) / $(getconf CLK_TCK))")
                echo "$round,$lifo,$load,$rps,$lat,$cpu" >>"$OUT/http.csv"
            done
            kill $pid
            wait $pid 2>/dev/null || true
        done
        echo "http: round $round done" >&2
    done
fi
python3 "$(dirname "$0")/summary.py" "$OUT" | tee "$OUT/summary.txt"
