#!/usr/bin/env bash
# ab-core.sh <before bench-core> <after bench-core> <rounds> <out.csv> [workloads...]
# Alternating runs (before, after, before, after, ...) of bench-core's Gióng
# workloads, pinned as bench/core.sh pins them. For a machine that other
# jobs share: run it under their common lock (flock <lock> ab-core.sh ...).
set -euo pipefail
before=$1; after=$2; rounds=$3; out=$4; shift 4
workloads=${*:-"spawn yield pingpong chain oneshot"}
CORES=${CORES:-1-2}
echo "build,runtime,workload,ops,wall_ns,cpu_ns" >"$out"
for round in $(seq "$rounds"); do
    for w in $workloads; do
        echo "before,$(taskset -c "$CORES" "$before" giong "$w")" >>"$out"
        echo "after,$(taskset -c "$CORES" "$after" giong "$w")" >>"$out"
    done
done
python3 - "$out" <<'PY'
import csv, sys, statistics
rows = list(csv.DictReader(open(sys.argv[1])))
data = {}; order = []
for r in rows:
    if r["workload"] not in order: order.append(r["workload"])
    data.setdefault((r["workload"], r["build"]), []).append(int(r["wall_ns"]) / int(r["ops"]))
print(f"{'workload':10} {'build':7} {'median':>8} {'min':>8} {'max':>8}   ns per operation, wall clock")
for w in order:
    for b in ("before", "after"):
        v = data[(w, b)]
        print(f"{w:10} {b:7} {statistics.median(v):8.1f} {min(v):8.1f} {max(v):8.1f}")
    a, b = statistics.median(data[(w, "after")]), statistics.median(data[(w, "before")])
    print(f"{w:10} change  {100 * (a - b) / b:+7.1f}%  (min to min {100 * (min(data[(w, 'after')]) - min(data[(w, 'before')])) / min(data[(w, 'before')]):+.1f}%)")
PY
