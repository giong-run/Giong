#!/usr/bin/env bash
# ab-tasks.sh <before bench-prefetch> <after bench-prefetch> <rounds> <out.csv> <n...>
# Alternating runs of bench-prefetch's `tasks` workload (ns per wake-up and
# poll), before, after and Tokio, pinned to core 1 as bench/prefetch.sh pins
# them. BENCH_PREFETCH_POLLS shortens the runs; NO_TOKIO=1 leaves Tokio out.
# On a machine that other jobs share, run it under their common lock.
set -euo pipefail
before=$1; after=$2; rounds=$3; out=$4; shift 4
echo "build,n,ns_per_poll" >"$out"
for round in $(seq "$rounds"); do
    for n in "$@"; do
        echo "before,$n,$(taskset -c 1 "$before" tasks giong "$n" | cut -d, -f4)" >>"$out"
        echo "after,$n,$(taskset -c 1 "$after" tasks giong "$n" | cut -d, -f4)" >>"$out"
        [ -n "${NO_TOKIO:-}" ] || echo "tokio,$n,$(taskset -c 1 "$after" tasks tokio "$n" | cut -d, -f4)" >>"$out"
    done
done
python3 - "$out" <<'PY'
import csv, sys, statistics
rows = list(csv.DictReader(open(sys.argv[1])))
data = {}
for r in rows: data.setdefault((int(r["n"]), r["build"]), []).append(float(r["ns_per_poll"]))
print(f"{'tasks':>9} {'build':7} {'median':>8} {'min':>8} {'max':>8}   ns per wake-up and poll")
for n in sorted({k[0] for k in data}):
    for b in ("before", "after", "tokio"):
        if (n, b) not in data: continue
        v = data[(n, b)]
        print(f"{n:>9} {b:7} {statistics.median(v):8.1f} {min(v):8.1f} {max(v):8.1f}")
    a, b = statistics.median(data[(n, "after")]), statistics.median(data[(n, "before")])
    print(f"{n:>9} change  {100 * (a - b) / b:+7.1f}%  (min to min {100 * (min(data[(n, 'after')]) - min(data[(n, 'before')])) / min(data[(n, 'before')]):+.1f}%)")
    pairs = list(zip(data[(n, "before")], data[(n, "after")]))
    print(f"{n:>9} rounds in which after was faster than the before run just ahead of it: {sum(a < b for b, a in pairs)} of {len(pairs)}")
PY
