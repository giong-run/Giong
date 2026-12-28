#!/usr/bin/env bash
# What a capability grant costs the operations it checks: bench/grants (see
# its src/main.rs).
#
#   bench/grants.sh                   wall time and instruction counts
#   OFF=1 bench/grants.sh             also the plain modes built without the
#                                     grants feature (giong without
#                                     `unstable-grants`), to show the feature
#                                     costs nothing when compiled out
#   ROUNDS=0 bench/grants.sh          instruction counts only, for a machine
#                                     that has other work
#
# For each operation (connect-addr, connect-name, open, metadata, spawn) two
# modes: plain, and granted (inside Grant::scope with a grant of RULES rules,
# the matching one last). The grant's cost is granted minus plain.
# Wall time: ROUNDS runs (default 7) of N operations (default 20000) per
# mode, on io_uring; the median is reported. Loopback connects in a
# container are noisy: trust the instruction counts first.
# Instructions: callgrind, counted for CN and 2CN operations and subtracted,
# so start-up and warm-up cancel out; the median of RUNS (default 3).
# To measure another giong, build bench/grants against it and give the
# programs: BIN=... OFFBIN=... OUT=... bench/grants.sh
# Results: OUT (bench/results/grants/): summary.txt, and instructions.tsv
# with the total of every run under callgrind.
set -euo pipefail
cd "$(dirname "$0")"
N=${N:-20000}
ROUNDS=${ROUNDS:-7}
CN=${CN:-2000}
RUNS=${RUNS:-3}
RULES=${RULES:-1}
OUT=${OUT:-results/grants}
mkdir -p "$OUT"
if [ -z "${BIN:-}" ]; then
  (cd grants && cargo build --release -q)
  BIN=grants/target/release/bench-grants
  if [ -n "${OFF:-}" ]; then
    (cd grants && cargo build --release -q --no-default-features --target-dir target/off)
    OFFBIN=grants/target/off/release/bench-grants
  fi
fi

median() { sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }

total() { # bin label mode n: the instructions of one run
  local got
  got=$(valgrind --tool=callgrind --callgrind-out-file=/dev/null "$1" "$3" "$4" "$RULES" 2>&1 >/dev/null |
    awk '/Collected/ {print $4}')
  printf '%s\t%s\t%s\n' "$2" "$4" "$got" >>"$OUT/instructions.tsv"
  echo "$got"
}

instr() { # bin label mode: the instructions of one operation
  local a b
  for _ in $(seq "$RUNS"); do
    a=$(total "$1" "$2" "$3" "$CN")
    b=$(total "$1" "$2" "$3" $((2 * CN)))
    echo $(((b - a) / CN))
  done | median
}

row() { # bin label mode
  local ns=-
  if [ "$ROUNDS" -gt 0 ]; then
    ns=$(for _ in $(seq "$ROUNDS"); do "$1" "$3" "$N" "$RULES"; done | median)
  fi
  printf '%-24s %-10s %s\n' "$2" "$ns" "$(instr "$1" "$2" "$3")"
}

printf 'mode\toperations\tinstructions\n' >"$OUT/instructions.tsv"
{
  echo "# bench/grants.sh, $(date -u +%Y-%m-%dT%H:%MZ), $(uname -r), $(nproc) CPUs, $RULES rule(s)"
  echo "# $(rustc --version)"
  echo "# ns per operation (median of $ROUNDS runs of $N), instructions per operation (callgrind, $CN vs $((2 * CN)), median of $RUNS)"
  printf '%-24s %-10s %s\n' mode ns instr
  for op in connect-addr connect-name open metadata spawn; do
    row "$BIN" "$op" "$op"
    row "$BIN" "$op-granted" "$op-granted"
    if [ -n "${OFFBIN:-}" ]; then
      row "$OFFBIN" "$op (feature off)" "$op"
    fi
  done
} | tee "$OUT/summary.txt"
