#!/usr/bin/env bash
# Runs bench/silent-socket built from two trees and writes waves.csv and
# shutdown.csv beside this script.
#
#   run.sh <before binary> <after binary> [rounds]
#
# Each binary: `cargo build --release` in bench/silent-socket of its tree
# (the crate copied into the tree that does not have it yet).
set -euo pipefail
before=$1
after=$2
rounds=${3:-3}
here=$(cd "$(dirname "$0")" && pwd)
cpu=${BENCH_CPU:-3}

# run <file> <build> <driver> <what> <round> <waves> <tasks>
run() {
    local file=$1 build=$2 driver=$3 what=$4 round=$5 waves=$6 tasks=$7 bin=$after
    [ "$build" = before ] && bin=$before
    local env=()
    [ "$driver" = epoll ] && env=(GIONG_DRIVER=epoll)
    env "${env[@]}" taskset -c "$cpu" "$bin" "$what" "$waves" "$tasks" |
        awk -F, -v p="$build,$driver,$what,$tasks,$round" 'NR > 1 { print p "," $0 }' >>"$file"
}

# Ten waves of 20,000 waits given up: memory and time after each wave.
waves=$here/waves.csv
echo "build,driver,what,tasks,round,wave,rss_kib,seconds" >"$waves"
for round in $(seq "$rounds"); do
    for what in recv_from accept read_from; do
        for driver in io_uring epoll; do
            builds=(before after)
            [ $((round % 2)) = 0 ] && builds=(after before)
            for build in "${builds[@]}"; do
                # Not run: the worker of this one takes the square of the
                # operations it ends with to shut down (shutdown.csv has
                # the sizes it does end at).
                [ "$build$driver$what" = beforeio_uringread_from ] && continue
                run "$waves" "$build" "$driver" "$what" "$round" 10 20000
            done
        done
    done
done

# One wave of receives given up, then the worker ends: the time between
# the wave's line and the `end` line.
shutdown=$here/shutdown.csv
echo "build,driver,what,tasks,round,wave,rss_kib,seconds" >"$shutdown"
for round in $(seq "$rounds"); do
    for tasks in 1000 2000 4000 8000 16000 64000 200000; do
        for driver in io_uring epoll; do
            for build in before after; do
                [ "$build$driver" = beforeio_uring ] && [ "$tasks" -gt 8000 ] && continue
                run "$shutdown" "$build" "$driver" read_from "$round" 1 "$tasks"
            done
        done
    done
done
