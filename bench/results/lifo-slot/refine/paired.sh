#!/usr/bin/env bash
# Wall-clock time of bench-instr's cases, Builder::lifo_slot off and on, for two
# builds side by side (#873's slot and the refined one), alternating in every
# round so that a change in the machine's load hits all four alike.
#
#   BASE=/path/bench-instr NEW=/path/bench-instr bench/results/lifo-slot/refine/paired.sh [rounds] [out.csv]
#
# Each binary is bench/instr built with `--features lanes` (see ../README.md).
# Pinned to one core (CPU, default 2). Prints the medians at the end.
set -euo pipefail
R=${1:-20}
OUT=${2:-paired.csv}
CPU=${CPU:-2}
echo "round,binary,case,lifo,ops,ns_per_op" >"$OUT"
for r in $(seq "$R"); do
    for c in rr-busy pingpong channel spawn yield tcp-echo http1 h2-streams redis-get; do
        case $c in
            rr-busy) n=20000 ;;
            h2-streams) n=5000 ;;
            tcp-echo | http1 | redis-get) n=50000 ;;
            *) n=1000000 ;;
        esac
        for b in base new; do
            if [ $b = base ]; then bin=$BASE; else bin=$NEW; fi
            for lifo in 0 1; do
                s=$(date +%s%N)
                GIONG_LIFO_SLOT=$lifo taskset -c "$CPU" "$bin" run "$c" "$n" 500 >/dev/null
                e=$(date +%s%N)
                echo "$r,$b,$c,$lifo,$n,$(((e - s) / n))" >>"$OUT"
            done
        done
    done
done
python3 - "$OUT" <<'PY'
import collections, csv, statistics, sys
d = collections.defaultdict(list)
for r in csv.DictReader(open(sys.argv[1])):
    d[(r["case"], r["binary"], r["lifo"])].append(int(r["ns_per_op"]))
print(f"{'case':12} {'base off':>9} {'base on':>9} {'on/off':>7} | {'new off':>9} {'new on':>9} {'on/off':>7}")
for c in dict.fromkeys(k[0] for k in d):
    m = lambda b, l: statistics.median(d[(c, b, l)])
    a0, a1, b0, b1 = m("base", "0"), m("base", "1"), m("new", "0"), m("new", "1")
    print(f"{c:12} {a0:9.0f} {a1:9.0f} {100*(a1/a0-1):+6.1f}% | {b0:9.0f} {b1:9.0f} {100*(b1/b0-1):+6.1f}%")
PY
