#!/usr/bin/env bash
# giong::sync against tokio::sync: Mutex, RwLock, Semaphore, Notify, watch
# and broadcast, uncontended, contended on one worker and across two threads.
#
#   bench/sync.sh [rounds] [out-dir]
#
# Every run is pinned to two cores (CORES, default 1-2): one worker, and the
# second thread of the `-xthread` workloads. Prints and writes raw.csv (one
# line per run) and summary.txt (median, min and max ns per operation, wall
# clock and CPU, and Tokio's median over giong's).
set -euo pipefail
cd "$(dirname "$0")/sync"
ROUNDS=${1:-5}
OUT=${2:-../results/sync/vm}
CORES=${CORES:-1-2}
RUNTIMES=${RUNTIMES:-"giong tokio"}
WORKLOADS=${WORKLOADS:-"mutex mutex-contended mutex-xthread rwlock-read semaphore semaphore-contended notify-pingpong notify-xthread watch broadcast"}
cargo build --release --quiet
mkdir -p "$OUT"
echo "runtime,workload,ops,wall_ns,cpu_ns" >"$OUT/raw.csv"
for round in $(seq "$ROUNDS"); do
    for w in $WORKLOADS; do
        for r in $RUNTIMES; do
            taskset -c "$CORES" target/release/bench-sync "$r" "$w" >>"$OUT/raw.csv"
        done
    done
    echo "round $round done" >&2
done
python3 - "$OUT/raw.csv" <<'PY' | tee "$OUT/summary.txt"
import csv, sys, statistics
rows = list(csv.DictReader(open(sys.argv[1])))
order_w, order_r, data = [], [], {}
for r in rows:
    k = (r["workload"], r["runtime"])
    if r["workload"] not in order_w: order_w.append(r["workload"])
    if r["runtime"] not in order_r: order_r.append(r["runtime"])
    ops = int(r["ops"])
    data.setdefault(k, []).append((int(r["wall_ns"]) / ops, int(r["cpu_ns"]) / ops))
print(f"{len(rows) // max(1, len(data))} rounds; ns per operation, median [min-max]")
print(f"{'workload':20} {'runtime':8} {'wall':>8} {'min':>8} {'max':>8} {'cpu':>8} {'tokio/giong':>12}")
for w in order_w:
    base = data.get((w, "giong"))
    for r in order_r:
        v = data.get((w, r))
        if not v: continue
        wall = [a for a, _ in v]; cpu = [b for _, b in v]
        ratio = ""
        if r != "giong" and base:
            ratio = f"{statistics.median(wall) / statistics.median([a for a, _ in base]):.2f}x"
        print(f"{w:20} {r:8} {statistics.median(wall):8.1f} {min(wall):8.1f} {max(wall):8.1f} {statistics.median(cpu):8.1f} {ratio:>12}")
PY
