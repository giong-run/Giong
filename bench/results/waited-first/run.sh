#!/bin/bash
# run.sh <rounds> <seconds> <connections> <answer bytes>
#
# Rounds of bench/giong-http's /owned?n=<answer bytes> under bench/lab/loadgen
# (--spin, three threads), the server pinned to one CPU. Each round runs four
# servers, in an order that moves on by one every round: `main` on io_uring
# ("base"), the change on io_uring ("new"), `main` on io_uring again from a
# copy of its binary ("control": what two runs of one build differ by) and
# `main` on epoll. One line a run: name, requests a second, then p50, p90, p99
# and p99.9 in microseconds.
#
# BASE and NEW: the two bench-giong-http binaries. LOADGEN: lab-loadgen.
set -eu
: "${BASE:?the bench-giong-http of main}" "${NEW:?the bench-giong-http of the change}" "${LOADGEN:?lab-loadgen}"
rounds=$1; secs=$2; conns=$3; bytes=$4
control=$(mktemp); cp "$BASE" "$control"; chmod +x "$control"; trap 'rm -f "$control"' EXIT
one() { # <binary> <driver> <name>
    GIONG_DRIVER=$2 taskset -c 2 "$1" >/dev/null 2>&1 &
    local pid=$!
    sleep 0.4
    taskset -c 0,1,3 "$LOADGEN" --addr 127.0.0.1:3009 --conns "$conns" --threads 3 --duration "$secs" \
        --warmup 1 --mix "/owned?n=$bytes@1" --spin |
        python3 -c 'import json,sys; d=json.load(sys.stdin); l=d["latency"]; print(sys.argv[1],round(d["rps"]),l["p50_us"],l["p90_us"],l["p99_us"],l["p999_us"])' "$3"
    kill $pid; wait $pid 2>/dev/null || true
}
run() {
    case $1 in
        0) one "$BASE" io_uring base ;;
        1) one "$NEW" io_uring new ;;
        2) one "$control" io_uring control ;;
        3) one "$BASE" epoll epoll ;;
    esac
}
for r in $(seq 0 $((rounds - 1))); do
    for k in 0 1 2 3; do run $(((k + r) % 4)); done
done
