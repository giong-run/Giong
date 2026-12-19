#!/usr/bin/env python3
"""diffln.py <short.out> <long.out> <ops> [min] [--lines]: (long - short) / ops per function (and per
source line with --lines), from two callgrind cache-sim outputs of the same binary."""
import sys, re, collections
def load(out):
    names = {"fl": {}, "fn": {}}
    def name(kind, s):
        m = re.match(r"\((\d+)\)(?: (.*))?$", s)
        if not m: return s
        if m.group(2) is not None: names[kind][m.group(1)] = m.group(2)
        return names[kind].get(m.group(1), "?")
    events = []; cur_file = cur_fn = None; skip = 0; line_no = 0
    agg = collections.defaultdict(lambda: [0] * 9)
    for raw in open(out):
        raw = raw.rstrip("\n")
        if raw.startswith("events:"): events = raw.split()[1:]; continue
        if raw.startswith(("fl=", "fi=", "fe=")): cur_file = name("fl", raw[3:]); continue
        if raw.startswith("fn="): cur_fn = name("fn", raw[3:]); continue
        if raw.startswith("cfn="): name("fn", raw[4:]); continue
        if raw.startswith(("cfi=", "cfl=")): name("fl", raw[4:]); continue
        if raw.startswith("calls="): skip = 1; continue
        if not raw or not (raw[0].isdigit() or raw[0] in "+-*"): continue
        parts = raw.split(); p = parts[0]
        if p == "*": pass
        elif p[0] in "+-": line_no += int(p)
        else: line_no = int(p)
        if skip: skip = 0; continue
        a = agg[(cur_fn, "/".join((cur_file or "?").split("/")[-2:]), line_no)]
        for i, v in enumerate(parts[1:]):
            if i < 9: a[i] += int(v)
    return events, agg
ev, a = load(sys.argv[1]); _, b = load(sys.argv[2]); ops = float(sys.argv[3])
minv = float(sys.argv[4]) if len(sys.argv) > 4 and not sys.argv[4].startswith("--") else 0.02
lines = "--lines" in sys.argv
idx = {e: i for i, e in enumerate(ev)}
cols = ["Ir", "Dr", "Dw", "D1mr", "D1mw", "DLmr", "DLmw"]
d = collections.defaultdict(lambda: [0.0] * 7)
for k in set(a) | set(b):
    key = k if lines else (k[0],)
    for j, c in enumerate(cols):
        d[key][j] += (b.get(k, [0] * 9)[idx[c]] - a.get(k, [0] * 9)[idx[c]]) / ops
print("      Ir      Dr      Dw    D1mr    D1mw    LLmr    LLmw")
tot = [0.0] * 7
for k, v in sorted(d.items(), key=lambda kv: (kv[0][0] or "") + (f"{kv[0][1]}:{kv[0][2]:06d}" if lines else "") if lines else -kv[1][0]):
    for j in range(7): tot[j] += v[j]
    if abs(v[0]) < (1.0 if not lines else 2.0) and abs(v[3]) + abs(v[4]) + abs(v[5]) + abs(v[6]) < minv: continue
    label = (k[0] or "?")[:110] + (f"  {k[1]}:{k[2]}" if lines else "")
    print(" ".join(f"{x:7.2f}" for x in v), "", label)
print(" ".join(f"{x:7.2f}" for x in tot), "", "TOTAL")
