#!/usr/bin/env python3
"""byfn.py <callgrind.out> <ops> [top]: per-function totals (summed over the
source files inlined into each function), per operation."""
import subprocess, sys, re, collections
out, ops = sys.argv[1], float(sys.argv[2])
top = int(sys.argv[3]) if len(sys.argv) > 3 else 14
txt = subprocess.run(["callgrind_annotate", "--show=Ir,Dr,Dw,D1mr,D1mw,DLmr,DLmw", "--threshold=100", "--auto=no", out],
                     capture_output=True, text=True).stdout
agg = collections.defaultdict(lambda: [0]*7)
byfile = collections.defaultdict(lambda: [0]*7)
for line in txt.splitlines():
    m = re.match(r"^\s*([\d,\.]+)(?: \([^)]*\))?\s+([\d,\.]+)(?: \([^)]*\))?\s+([\d,\.]+)(?: \([^)]*\))?\s+([\d,\.]+)(?: \([^)]*\))?\s+([\d,\.]+)(?: \([^)]*\))?\s+([\d,\.]+)(?: \([^)]*\))?\s+([\d,\.]+)(?: \([^)]*\))?\s+(\S+?):(.*)$", line)
    if not m: continue
    vals = [0 if v == "." else int(v.replace(",", "")) for v in m.groups()[:7]]
    fn = re.sub(r" \[[^\]]*\]$", "", m.group(9)).strip()
    f = m.group(8).split("/")[-1]
    for i, v in enumerate(vals):
        agg[fn][i] += v
        byfile[(fn, f)][i] += v
rows = sorted(agg.items(), key=lambda kv: -kv[1][0])[:top]
print(f"{'Ir':>8} {'Dr':>7} {'Dw':>7} {'D1mr':>6} {'D1mw':>6} {'LLmr':>6} {'LLmw':>6}  function (per op, ops={ops:.0f})")
for fn, v in rows:
    print(" ".join(f"{x/ops:{w}.2f}" for x, w in zip(v, (8, 7, 7, 6, 6, 6, 6))), "", fn[:150])
    if "-v" in sys.argv:
        for (g, f), fv in sorted(byfile.items(), key=lambda kv: -kv[1][0]):
            if g == fn and fv[0] / ops >= 0.5:
                print("     " + " ".join(f"{x/ops:{w}.2f}" for x, w in zip(fv, (8, 7, 7, 6, 6, 6, 6))), "   ", f)
