#!/usr/bin/env bash
# giong against Tokio on Windows: HTTP over loopback, UDP and files, with the
# CPU each operation costs. Run it in Git Bash on Windows; it needs cargo,
# python3 and at least three CPUs.
#
#   bench/windows.sh [rounds] [out-dir]
#
# BASE=<checkout of giong>: measure that one too, as `giong-base`, in turns
# with this one, to see what a change does. CORES="1 2": the server's CPUs.
# VARIANTS="KEY:VALUE ...": this checkout's servers once more for each, with
# that environment variable (GIONG_SPIN_WHEN_BUSY_US:20). MEMORY="100:16384 ...":
# the memory of that many idle connections that each sent that many bytes, in
# memory.csv.
# Writes raw.csv (one line per run) and summary.txt (medians; the cycles are
# the ones to compare on a shared machine). See bench/windows/src/main.rs.
set -euo pipefail
cd "$(dirname "$0")"
ROUNDS=${1:-5}
OUT=${2:-results/windows/local}
SECS=${SECS:-1}
CORES=${CORES:-1 2}
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
build() { (cd "$1" && cargo build --release --quiet --target-dir "$1/target"); }
exe() { cygpath -m "$1/target/release/$2.exe"; }
here=$PWD
pids=()
for dir in windows giong tokio-raw giong-http axum; do build "$here/$dir" & pids+=($!); done
for pid in "${pids[@]}"; do wait "$pid"; done
servers=("giong=3006=$(exe "$here/giong" bench-giong)")
locals=("giong|giong|$(exe "$here/windows" bench-windows)")
if [ -n "${BASE:-}" ]; then
    base=$(cd "$BASE/bench" && pwd)
    # The benchmark's own code is this checkout's: only giong differs.
    mkdir -p "$base/windows" && cp -r windows/src windows/Cargo.* "$base/windows/"
    for dir in windows giong giong-http; do build "$base/$dir"; done
    servers+=("giong-base=3006=$(exe "$base/giong" bench-giong)")
    locals+=("giong-base|giong|$(exe "$base/windows" bench-windows)")
fi
for v in ${VARIANTS:-}; do servers+=("giong+$v=3006=$(exe "$here/giong" bench-giong)"); done
servers+=("tokio=3005=$(exe "$here/tokio-raw" bench-tokio-raw)")
locals+=("tokio|tokio|$(exe "$here/windows" bench-windows)")
servers+=("giong-http=3009=$(exe "$here/giong-http" bench-giong-http)")
[ -n "${BASE:-}" ] && servers+=("giong-http-base=3009=$(exe "$base/giong-http" bench-giong-http)")
servers+=("axum=3003=$(exe "$here/axum" bench-axum)")
bench=$(exe "$here/windows" bench-windows)
raw=$OUT/raw.csv
echo "kind,workload,runtime,ops_per_s,cycles,kernel_ns,user_ns,p50_us,p99_us" >"$raw"
LOCAL=${LOCAL-"udp-echo:200000 read-small-1:10000 read-small-16:20000 write-small-16:4000 stat-16:40000 read-at-1:50000 read-at-16:100000 write-at-16:50000 append-4:4000"}
for round in $(seq "$ROUNDS"); do
    for w in $LOCAL; do
        for ((i = 0; i < ${#locals[@]}; i++)); do
            IFS='|' read -r name runtime path <<<"${locals[(i + round) % ${#locals[@]}]}"
            NAME=$name "$path" local "$runtime" "${w%:*}" "${w#*:}" | tr -d '\r' >>"$raw"
        done
    done
done
MEMORY=${MEMORY-"100:100 100:16384 2000:100 2000:16384"}
if [ -n "$MEMORY" ]; then
    mem=$OUT/memory.csv
    echo "connections,bytes,runtime,after,idle,committed" >"$mem"
    for round in $(seq "$ROUNDS"); do
        for w in $MEMORY; do
            for ((i = 0; i < ${#locals[@]}; i++)); do
                IFS='|' read -r name runtime path <<<"${locals[(i + round) % ${#locals[@]}]}"
                NAME=$name "$path" memory "$runtime" "${w%:*}" "${w#*:}" | tr -d '\r' >>"$mem"
            done
        done
    done
fi
[ -n "${LOADS-x}" ] || unset LOADS
for cores in $CORES; do
    "$bench" http "$(cygpath -m "$raw")" "$ROUNDS" "$SECS" "$cores" "${servers[@]}"
done
python3 "$here/windows/summary.py" "$raw" | tee "$OUT/summary.txt"
