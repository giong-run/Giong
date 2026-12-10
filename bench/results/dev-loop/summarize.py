"""Tables of the raw output of devloop.py and load.py (median, min, max per giong).

usage: summarize.py FILE...
"""
import json, statistics, sys, collections

for path in sys.argv[1:]:
    rows, loads = [], collections.defaultdict(list)
    for line in open(path):
        name, _, rest = line.partition(" ")
        for text, tag in ((line, None), (rest, name)):
            try:
                v = json.loads(text)
            except ValueError:
                continue
            if tag is None and "block" in v:
                rows.append(v)
            elif tag is not None and "failed" in v:
                loads[tag].append(v)
    print(f"## {path}\n")
    if rows:
        keys = ["save_to_serve_ms", "serve_minus_build_ms", "build_ms", "detect_ms",
                "change_to_ready_ms", "save_to_ready_ms"]
        print("| giong | n | " + " | ".join(keys) + " |")
        print("|---|---|" + "---|" * len(keys))
        for g in dict.fromkeys(r["giong"] for r in rows):
            mine = [r for r in rows if r["giong"] == g]
            cells = []
            for k in keys:
                vals = sorted(r[k] for r in mine if r.get(k) is not None)
                cells.append(f"{statistics.median(vals):.0f} ({vals[0]:.0f}-{vals[-1]:.0f})" if vals else "-")
            print(f"| {g} | {len(mine)} | " + " | ".join(cells) + " |")
    if loads:
        print("| giong | saves | requests | failed | stale after fresh | saves with stale | save_to_serve median (min-max) |")
        print("|---|---|---|---|---|---|---|")
        for g, runs in loads.items():
            req = sum(r["requests"] for r in runs)
            failed = sum(r["failed"] for r in runs)
            stale = sum(r["stale_after_fresh_total"] for r in runs)
            with_stale = sum(r["saves_with_stale"] for r in runs)
            saves = sum(r["saves"] for r in runs)
            med = ", ".join(f"{r['save_to_serve_ms']['median']:.0f} ({r['save_to_serve_ms']['min']:.0f}-{r['save_to_serve_ms']['max']:.0f})" for r in runs)
            print(f"| {g} | {saves} | {req} | {failed} | {stale} | {with_stale} | {med} |")
    print()
