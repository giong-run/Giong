#!/usr/bin/env bash
# What pinned workers cost spawn_blocking jobs (bench/helper-cpus, see its
# src/main.rs; issue #647): one busy worker hands 20 CPU-heavy jobs to
# spawn_blocking, one after another; reported are how long they took and
# how much of its own work the worker got through meanwhile.
#
#   bench/helper-cpus.sh                 this checkout, ROUNDS runs (default 3)
#   BASE=/path/to/bench-helper-cpus bench/helper-cpus.sh
#                                        also another build (one from before
#                                        the fix), run alternately
#
# Results: bench/results/helper-cpus/
set -euo pipefail
cd "$(dirname "$0")"
ROUNDS=${ROUNDS:-3}
OUT=results/helper-cpus
mkdir -p "$OUT"
(cd helper-cpus && cargo build -q --release)
BIN=helper-cpus/target/release/bench-helper-cpus
for round in $(seq "$ROUNDS"); do
  if [ -n "${BASE:-}" ]; then
    echo -n "before: "
    "$BASE"
  fi
  echo -n "after:  "
  "$BIN"
done | tee "$OUT/results.txt"
echo "# Machine: $(nproc) vCPUs, $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs), Linux $(uname -r)" >> "$OUT/results.txt"
