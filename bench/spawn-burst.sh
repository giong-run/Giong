#!/usr/bin/env bash
# What a spawn costs when tasks come in bursts: bench/spawn-burst (see its
# src/main.rs), with the system allocator.
#
#   bench/spawn-burst.sh                      this checkout
#   BASE=/path/to/other/checkout bench/spawn-burst.sh
#                                             and the same benchmark built
#                                             against another checkout of giong
#                                             (main, say), side by side
#
# Instructions: callgrind, counted for 32,000 and 288,000 spawns and
# subtracted, so start-up cancels out; per spawn. Wall time: ROUNDS runs
# (default 15) of 4,096,000 spawns per burst size, alternating the builds,
# pinned to one CPU (CPU, default 2); min and median nanoseconds per spawn.
# Results: bench/results/task-blocks/
set -euo pipefail
cd "$(dirname "$0")"
ROUNDS=${ROUNDS:-15}
CPU=${CPU:-2}
BURSTS=${BURSTS:-"1 8 64 1024"}
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

build() { # build <name> <giong checkout>
    mkdir -p "$WORK/$1"
    cp -r spawn-burst/src spawn-burst/Cargo.toml "$WORK/$1/"
    sed -i "s#path = \"../..\"#path = \"$2\"#" "$WORK/$1/Cargo.toml"
    (cd "$WORK/$1" && cargo build --release -q)
    echo "$WORK/$1/target/release/bench-spawn-burst"
}

declare -A BIN
BIN[this]=$(build this "$(cd .. && pwd)")
NAMES="this"
if [ -n "${BASE:-}" ]; then
    BIN[base]=$(build base "$(cd "$BASE" && pwd)")
    NAMES="base this"
fi

echo "# instructions per spawn (callgrind)"
for burst in $BURSTS; do
    for name in $NAMES; do
        a=$(valgrind --tool=callgrind --callgrind-out-file=/dev/null "${BIN[$name]}" $((32000 / burst)) "$burst" 2>&1 | awk '/Collected/ {print $4}')
        b=$(valgrind --tool=callgrind --callgrind-out-file=/dev/null "${BIN[$name]}" $((288000 / burst)) "$burst" 2>&1 | awk '/Collected/ {print $4}')
        echo "instr,$name,$burst,$(( (b - a) / 256000 ))"
    done
done

echo "# wall time, nanoseconds per spawn (every run)"
for burst in $BURSTS; do
    for _ in $(seq "$ROUNDS"); do
        for name in $NAMES; do
            s=$(date +%s%N)
            taskset -c "$CPU" "${BIN[$name]}" $((4096000 / burst)) "$burst" > /dev/null
            e=$(date +%s%N)
            echo "wall,$name,$burst,$(( (e - s) / 4096000 ))"
        done
    done
done | tee "$WORK/wall.csv"

echo "# wall time summary: build, burst, min, median"
for burst in $BURSTS; do
    for name in $NAMES; do
        grep "^wall,$name,$burst," "$WORK/wall.csv" | cut -d, -f4 | sort -n \
            | awk -v n="$name" -v b="$burst" '{a[NR] = $1} END {print "summary," n "," b "," a[1] "," a[int((NR + 1) / 2)]}'
    done
done
