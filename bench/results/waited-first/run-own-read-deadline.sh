#!/bin/bash
# run-own-read-deadline.sh <rounds> <seconds> <connections> <answer bytes>
#
# run-own-read.sh with every request and its answer in a `Scope` that has a
# deadline (`OWN_READ_DEADLINE=30`), so that each read and write goes to the
# kernel with a timeout linked to it. Five runs a round, in a moving order:
# main, the change without the order of service (`drain`), the change
# (`both`), main again (`control`) and main on epoll.
#
# BASE, DRAIN and BOTH: the three bench-own-read binaries. LOADGEN: lab-loadgen.
set -eu
: "${BASE:?the bench-own-read of main}" "${DRAIN:?the bench-own-read of the change without the order rule}"
: "${BOTH:?the bench-own-read of the change}" "${LOADGEN:?lab-loadgen}"
rounds=$1; secs=$2; conns=$3; bytes=$4
control=$(mktemp); cp "$BASE" "$control"; chmod +x "$control"; trap 'rm -f "$control"' EXIT
one() { # <binary> <driver> <name>
    OWN_READ_DEADLINE=30 GIONG_DRIVER=$2 taskset -c 2 "$1" "$bytes" >/dev/null 2>&1 &
    local pid=$!
    sleep 0.8
    taskset -c 0,1,3 "$LOADGEN" --addr 127.0.0.1:3009 --conns "$conns" --threads 3 --duration "$secs" \
        --warmup 1 --mix "/owned?n=$bytes@1" --spin |
        python3 -c 'import json,sys; d=json.load(sys.stdin); l=d["latency"]; print(sys.argv[1],round(d["rps"]),l["p50_us"],l["p90_us"],l["p99_us"],l["p999_us"])' "$3"
    kill $pid; wait $pid 2>/dev/null || true
}
run() {
    case $1 in
        0) one "$BASE" io_uring base ;;
        1) one "$DRAIN" io_uring drain ;;
        2) one "$BOTH" io_uring both ;;
        3) one "$control" io_uring control ;;
        4) one "$BASE" epoll epoll ;;
    esac
}
for r in $(seq 0 $((rounds - 1))); do
    for k in 0 1 2 3 4; do run $(((k + r) % 5)); done
done
