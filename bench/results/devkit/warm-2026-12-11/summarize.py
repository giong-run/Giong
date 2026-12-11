#!/usr/bin/env python3
"""Medians [min-max] per variant and pause of a bench.py CSV."""
import csv
import statistics
import sys

rows = list(csv.DictReader(open(sys.argv[1])))
keys = ["wait_s", "check_s", "test_s", "check_cpu_s", "test_cpu_s", "runner_cpu_s"]
print("| pause | variant | n | " + " | ".join(keys) + " | total CPU s |")
print("|---|---|---|" + "---|" * (len(keys) + 1))
for pause in sorted({r["pause_s"] for r in rows}, key=int):
    for variant in ("off", "warm", "noyield"):
        sel = [r for r in rows if r["pause_s"] == pause and r["variant"] == variant]
        if not sel:
            continue
        cells = []
        for k in keys + ["total"]:
            if k == "total":
                vals = sorted(float(r["check_cpu_s"]) + float(r["test_cpu_s"]) + float(r["runner_cpu_s"]) for r in sel)
            else:
                vals = sorted(float(r[k]) for r in sel)
            cells.append(f"{statistics.median(vals):.2f} [{vals[0]:.2f}-{vals[-1]:.2f}]")
        print(f"| {pause} | {variant} | {len(sel)} | " + " | ".join(cells) + " |")
