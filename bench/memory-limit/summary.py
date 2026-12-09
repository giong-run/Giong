#!/usr/bin/env python3
"""The table of bench/memory-limit.sh from its raw JSON lines."""
import json
import sys

rows = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
print("| Limit | Driver | Attack | Mode | Alive | OOM kills | Peak MiB | Solo 2xx/s | Under attack 2xx/s | Ratio | Stages reached | Cuts |")
print("|---:|---|---|---|---|---:|---:|---:|---:|---:|---|---:|")
order = {"off": 0, "on": 1}
for r in rows:
    stages = []
    for s in r.get("stages", []):
        if s not in stages:
            stages.append(s)
    print("| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |".format(
        r["limit_mib"], r["driver"], r["attack"], r["mode"],
        "yes" if r.get("alive") else "**no**", r.get("oom_kills", "?"), r.get("peak_mib", "?"),
        r.get("solo", {}).get("good_rps", "?"), r.get("under_attack", {}).get("good_rps", "?"),
        r.get("ratio", "?"), ", ".join(stages) or "-", r.get("cuts", 0)))
survived = {}
for r in rows:
    k = (r["mode"])
    a, n = survived.get(k, (0, 0))
    survived[k] = (a + (1 if r.get("alive") and r.get("oom_kills", 1) == 0 else 0), n + 1)
print()
for mode in sorted(survived, key=lambda m: order.get(m, 9)):
    a, n = survived[mode]
    print(f"- {mode}: survived {a} of {n} runs")
