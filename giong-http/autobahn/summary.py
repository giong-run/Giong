"""Summarises Autobahn reports (index.json files): counts per behaviour,
and fails on any case that did not pass."""
import collections
import json
import sys

mode, paths = sys.argv[1], sys.argv[2:]
cases = {}
for path in paths:
    for agent, got in json.load(open(path)).items():
        cases.update(got)
ok = {"OK", "NON-STRICT", "INFORMATIONAL"}
allowed = ok | ({"UNIMPLEMENTED"} if mode == "off" else set())
counts = collections.Counter()
bad = []
for case, r in sorted(cases.items(), key=lambda kv: [int(x) for x in kv[0].split(".")]):
    b, c = r["behavior"], r["behaviorClose"]
    counts[b] += 1
    if b not in allowed or c not in ok | {"UNIMPLEMENTED"}:
        bad.append((case, b, c))
print(f"giong ({mode}): {len(cases)} cases: " + ", ".join(f"{k} {v}" for k, v in sorted(counts.items())))
for case, b, c in bad:
    print(f"  FAILED {case}: behavior {b}, close {c}")
sys.exit(1 if bad else 0)
