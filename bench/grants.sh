#!/usr/bin/env bash
# What a capability grant costs the operations it checks: bench/grants (see
# its src/main.rs).
#
#   bench/grants.sh                   wall time and instruction counts
#   OFF=1 bench/grants.sh             also the plain modes built without the
#                                     grants feature (giong without
#                                     `unstable-grants`), to show the feature
#                                     costs nothing when compiled out
#
# For each operation (connect-addr, connect-name, open, spawn) three modes:
# plain (no scope), scoped (inside a Scope without a grant) and granted
# (inside Scope::grant with a grant of RULES rules, the matching one last).
# The grant's cost is granted minus scoped.
# Wall time: ROUNDS runs (default 7) of N operations (default 20000) per
# mode, on io_uring; the median is reported. Loopback connects in a
# container are noisy: trust the instruction counts first.
# Instructions: callgrind, counted for CN and 2CN operations and subtracted,
# so start-up and warm-up cancel out.
# Results: bench/results/grants/
set -euo pipefail
cd "$(dirname "$0")"
N=${N:-20000}
ROUNDS=${ROUNDS:-7}
CN=${CN:-2000}
RULES=${RULES:-1}
OUT=results/grants
mkdir -p "$OUT"
(cd grants && cargo build --release -q)
BIN=grants/target/release/bench-grants
if [ -n "${OFF:-}" ]; then
  (cd grants && cargo build --release -q --no-default-features --target-dir target/off)
  OFFBIN=grants/target/off/release/bench-grants
fi

median() { sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }

instr() { # bin mode n
  local f
  f=$(mktemp)
  valgrind --tool=callgrind --callgrind-out-file="$f" "$1" "$2" "$3" "$RULES" >/dev/null 2>&1
  callgrind_annotate "$f" 2>/dev/null | awk '/PROGRAM TOTALS/ {gsub(",","",$1); print $1}'
  rm -f "$f"
}

row() { # bin label mode
  local ns a b
  ns=$(for _ in $(seq "$ROUNDS"); do "$1" "$3" "$N" "$RULES"; done | median)
  a=$(instr "$1" "$3" "$CN")
  b=$(instr "$1" "$3" $((2 * CN)))
  printf '%-24s %-10s %s\n' "$2" "$ns" $(((b - a) / CN))
}

{
  echo "# bench/grants.sh, $(date -u +%Y-%m-%dT%H:%MZ), $(uname -r), $(nproc) CPUs, $RULES rule(s)"
  echo "# ns per operation (median of $ROUNDS runs of $N), instructions per operation (callgrind, $CN vs $((2 * CN)))"
  printf '%-24s %-10s %s\n' mode ns instr
  for op in connect-addr connect-name open spawn; do
    row "$BIN" "$op" "$op"
    row "$BIN" "$op-scoped" "$op-scoped"
    row "$BIN" "$op-granted" "$op-granted"
    if [ -n "${OFF:-}" ]; then
      row "$OFFBIN" "$op (feature off)" "$op"
    fi
  done
} | tee "$OUT/summary.txt"
