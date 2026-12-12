#!/usr/bin/env bash
# Does telling the kernel "idle" change latency? Closed-loop 64-byte echoes against
# examples/echo with one worker on CPU 1 and the client on CPU 2, alternating the kernel's
# default accounting (GIONG_IOWAIT=on) with giong's. With 1 connection the worker sleeps
# between every two messages, so round trips per second = 1 / (round-trip time).
# Usage, from the repository root: bench/results/iowait/latency.sh [rounds]
set -euo pipefail
rounds="${1:-11}"
dir="$(dirname "$0")"
cargo build --release --example echo >/dev/null 2>&1
cc -O2 -pthread -o /tmp/giong-iowait-ping "$dir/ping.c"
port=7600
echo "accounting,connections,round_trips_per_s"
for _ in $(seq "$rounds"); do
    for mode in on default; do
        for conns in 1 8; do
            port=$((port + 1))
            if [ "$mode" = on ]; then export GIONG_IOWAIT=on; else unset GIONG_IOWAIT; fi
            taskset -c 1 ./target/release/examples/echo "127.0.0.1:$port" >/dev/null 2>&1 &
            pid=$!
            sleep 0.4
            rps="$(/tmp/giong-iowait-ping "$port" 1 "$conns" 2 2)"
            kill "$pid"; wait "$pid" 2>/dev/null || true
            echo "$([ "$mode" = on ] && echo iowait || echo idle),$conns,$rps"
        done
    done
done
