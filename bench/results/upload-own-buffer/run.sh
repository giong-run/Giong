#!/usr/bin/env bash
# Uploads to bench/giong before and after its connections keep reading into
# their own buffer while their requests are large, and to bench/tokio-raw.
# Writes runs.csv beside this script (again.csv: the 64-connection row once more, by hand).
#
#   run.sh <before bench-giong> <after bench-giong> <bench-tokio-raw> [rounds] [seconds]
#
# Each binary: `cargo build --release` in bench/giong of its tree and in
# bench/tokio-raw; the load generator in bench/lab/loadgen. The server runs
# on SERVER_CPU (2), the load generator's three threads, which never sleep
# (`--spin`), on LOAD_CPUS (0,1,3).
set -euo pipefail
before=$1
after=$2
tokio=$3
rounds=${4:-5}
secs=${5:-5}
here=$(cd "$(dirname "$0")" && pwd)
loadgen=$here/../../lab/loadgen/target/release/lab-loadgen
(cd "$here/../../lab/loadgen" && cargo build --release -q)
server_cpu=${SERVER_CPU:-2}
load_cpus=${LOAD_CPUS:-0,1,3}
out=$here/runs.csv
echo "server,driver,body,conns,round,rps,p50_us,p99_us" >"$out"
variants=("before io_uring" "after io_uring" "before epoll" "after epoll" "tokio epoll")
for round in $(seq "$rounds"); do
    for shape in "65536 16" "65536 64" "1048576 16"; do
        set -- $shape
        body=$1 conns=$2
        for i in 0 1 2 3 4; do
            # The order moves on by one every round.
            set -- ${variants[$(((i + round) % 5))]}
            port=3006
            case $1 in
                before) cmd=("$before" 3006) ;;
                after) cmd=("$after" 3006) ;;
                tokio) cmd=("$tokio" 3005) port=3005 ;;
            esac
            [ "$1" != tokio ] && [ "$2" = epoll ] && cmd=(env GIONG_DRIVER=epoll "${cmd[@]}")
            taskset -c "$server_cpu" "${cmd[@]}" >/dev/null 2>&1 &
            pid=$!
            sleep 0.5
            json=$(taskset -c "$load_cpus" "$loadgen" --addr "127.0.0.1:$port" --conns "$conns" \
                --threads 3 --duration "$secs" --warmup 2 --mix /upload@1 --body "$body" --spin)
            kill "$pid"
            wait "$pid" 2>/dev/null || true
            echo "$1,$2,$body,$conns,$round,$(python3 -c '
import json, sys
d = json.loads(sys.argv[1])
print(d["rps"], d["latency"]["p50_us"], d["latency"]["p99_us"], sep=",")' "$json")" >>"$out"
        done
    done
done
