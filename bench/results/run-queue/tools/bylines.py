#!/usr/bin/env python3
"""bylines.py <callgrind.out> <ops> [min-ir-per-op] [fn-substring]: Ir/Dr/Dw/D1mr/D1mw/LLmr per source line,
per operation, straight from the callgrind file (lines of code inlined into
each function keep their own file and line)."""
import sys, re, collections
out, ops = sys.argv[1], float(sys.argv[2])
minir = float(sys.argv[3]) if len(sys.argv) > 3 else 1.0
want = sys.argv[4] if len(sys.argv) > 4 else None
names = {"fl": {}, "fi": {}, "fe": {}, "fn": {}, "cfn": {}, "cfi": {}, "ob": {}, "cob": {}}
def name(kind, s):
    m = re.match(r"\((\d+)\)(?: (.*))?$", s)
    if not m: return s
    if m.group(2) is not None: names[kind][m.group(1)] = m.group(2)
    return names[kind].get(m.group(1), "?")
events = []
cur_file = cur_fn = None
agg = collections.defaultdict(lambda: [0] * 9)
skip = 0
line_no = 0
for raw in open(out):
    raw = raw.rstrip("\n")
    if raw.startswith("events:"):
        events = raw.split()[1:]; continue
    if raw.startswith("fl="):
        cur_file = name("fl", raw[3:]); continue
    if raw.startswith(("fi=", "fe=")):
        cur_file = name("fl", raw[3:]); continue
    if raw.startswith("fn="):
        cur_fn = name("fn", raw[3:]); line_no = 0; continue
    if raw.startswith("cfn="):
        name("fn", raw[4:]); continue
    if raw.startswith(("cfi=", "cfl=")):
        name("fl", raw[4:]); continue
    if raw.startswith(("cob=", "ob=")):
        continue
    if raw.startswith("calls="):
        skip = 1; continue
    if not raw or not (raw[0].isdigit() or raw[0] in "+-*"):
        continue
    parts = raw.split()
    p = parts[0]
    if p == "*": pass
    elif p[0] in "+-": line_no += int(p)
    else: line_no = int(p)
    if skip:
        skip = 0; continue
    vals = [int(x) for x in parts[1:]]
    a = agg[(cur_fn, cur_file, line_no)]
    for i, v in enumerate(vals):
        if i < 9: a[i] += v
idx = {e: i for i, e in enumerate(events)}
cols = ["Ir", "Dr", "Dw", "D1mr", "D1mw", "DLmr", "DLmw"]
rows = [(k, v) for k, v in agg.items() if (want is None or (k[0] and want in k[0]))]
rows.sort(key=lambda kv: (kv[0][0] or "", kv[0][1] or "", kv[0][2]))
tot = collections.defaultdict(float)
last = None
for (fn, f, ln), v in rows:
    if v[idx["Ir"]] / ops < minir and (v[idx["D1mr"]] + v[idx["D1mw"]]) / ops < 0.02: continue
    if fn != last:
        print(f"== {fn[:140]}"); last = fn
    print("  " + " ".join(f"{v[idx[c]]/ops:7.2f}" for c in cols) + f"  {'/'.join((f or '?').split('/')[-2:])}:{ln}")
