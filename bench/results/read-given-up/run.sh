#!/usr/bin/env bash
# What handing a cancel to the kernel at once costs on an io_uring without
# deferred task work: bench/silent-socket's `read_from` waves (ten waves of
# 20,000 receives given up under a timeout on a silent UDP socket), built
# from two trees, on each ring tier.
#
#   run.sh <before binary> <after binary> [rounds]
#
# Each binary: `cargo build --release` in bench/silent-socket of its tree.
# Writes waves.csv beside this script: the seconds and resident memory at
# the end of each run.
set -euo pipefail
before=$1
after=$2
rounds=${3:-5}
here=$(cd "$(dirname "$0")" && pwd)
cpu=${BENCH_CPU:-3}
out=$here/waves.csv
echo "build,tier,round,rss_kib,seconds" >"$out"
for round in $(seq "$rounds"); do
    for tier in basic coop defer; do
        builds=(before after)
        [ $((round % 2)) = 0 ] && builds=(after before)
        for build in "${builds[@]}"; do
            bin=$after
            [ "$build" = before ] && bin=$before
            GIONG_RING_TIER=$tier taskset -c "$cpu" "$bin" read_from 10 20000 |
                awk -F, -v p="$build,$tier,$round" '$1 == "end" { print p "," $2 "," $3 }' >>"$out"
        done
    done
done
