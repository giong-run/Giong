#!/usr/bin/env bash
# cg-core.sh <label> <bench-core binary> <out.csv> <runtime> <workload...>
# One callgrind run (cg.sh) of each workload of bench/core; appends
#   label,runtime,workload,ops,Ir,Dr,Dw,D1mr,D1mw,DLmr,DLmw
# to out.csv, the counts per operation (the whole run, start-up included,
# divided by the workload's operations as bench-core reports them).
set -euo pipefail
label=$1; bin=$2; out=$3; rt=$4; shift 4
here=$(cd "$(dirname "$0")" && pwd)
work=${CG_WORK:-$(mktemp -d)}
[ -s "$out" ] || echo "build,runtime,workload,ops,Ir,Dr,Dw,D1mr,D1mw,DLmr,DLmw" >"$out"
for w in "$@"; do
    ops=$("$bin" "$rt" "$w" | cut -d, -f3)
    t=($("$here/cg.sh" "$work/$label.$rt.$w.out" "$bin" "$rt" "$w"))
    python3 - "$label" "$rt" "$w" "$ops" "${t[*]}" >>"$out" <<'PY'
import sys
label, rt, w, ops = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
print(f"{label},{rt},{w},{ops}," + ",".join(f"{int(x) / ops:.3f}" for x in sys.argv[5].split()))
PY
    tail -n 1 "$out"
done
