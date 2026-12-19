#!/usr/bin/env bash
# cg.sh <out-file> <command...>: callgrind with a cache simulation of the
# measuring host's core (Xeon @ 2.1 GHz: 32 KiB 8-way L1I, 48 KiB 12-way L1D,
# 2 MiB 16-way L2, given as "LL"). Prints the totals of the run:
#   Ir Dr Dw D1mr D1mw DLmr DLmw
# callgrind does not model prefetch instructions: every first touch of a line
# counts as a miss, whether a hint started loading it or not.
set -euo pipefail
out=$1; shift
valgrind --tool=callgrind --cache-sim=yes --I1=32768,8,64 --D1=49152,12,64 --LL=2097152,16,64 \
    --callgrind-out-file="$out" "$@" >/dev/null 2>"$out.log"
awk '/^events:/ {for(i=2;i<=NF;i++) n[i-1]=$i} /^totals:|^summary:/ {for(i=2;i<=NF;i++) v[n[i-1]]=$i} END {printf "%s %s %s %s %s %s %s\n", v["Ir"],v["Dr"],v["Dw"],v["D1mr"],v["D1mw"],v["DLmr"],v["DLmw"]}' "$out"
