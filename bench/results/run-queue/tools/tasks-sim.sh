#!/usr/bin/env bash
# tasks-sim.sh <label> <bench-prefetch binary> <out.csv> <runtime> <n...>
# The simulated cost of one wake-up and poll of bench/prefetch's `tasks`
# workload (cg.sh): a run of 12 rounds minus a run of 4 rounds, divided by the
# 8*n polls between them, so spawning the n tasks and start-up cancel out.
# Appends label,runtime,n,Ir,Dr,Dw,D1mr,D1mw,DLmr,DLmw to out.csv.
set -euo pipefail
label=$1; bin=$2; out=$3; rt=$4; shift 4
here=$(cd "$(dirname "$0")" && pwd)
work=${CG_WORK:-$(mktemp -d)}
[ -s "$out" ] || echo "build,runtime,tasks,Ir,Dr,Dw,D1mr,D1mw,DLmr,DLmw" >"$out"
for n in "$@"; do
    a=($(BENCH_PREFETCH_POLLS=$((4 * n)) "$here/cg.sh" "$work/$label.$rt.tasks$n.r4.out" "$bin" tasks "$rt" "$n"))
    b=($(BENCH_PREFETCH_POLLS=$((12 * n)) "$here/cg.sh" "$work/$label.$rt.tasks$n.r12.out" "$bin" tasks "$rt" "$n"))
    python3 - "$label" "$rt" "$n" "${a[*]}" "${b[*]}" >>"$out" <<'PY'
import sys
label, rt, n = sys.argv[1], sys.argv[2], int(sys.argv[3])
a = [int(x) for x in sys.argv[4].split()]; b = [int(x) for x in sys.argv[5].split()]
print(f"{label},{rt},{n}," + ",".join(f"{(y - x) / (8 * n):.3f}" for x, y in zip(a, b)))
PY
    tail -n 1 "$out"
done
