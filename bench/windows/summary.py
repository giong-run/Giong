#!/usr/bin/env python3
"""The medians of bench/windows.sh's raw.csv, each runtime beside the others."""
import csv
import statistics
import sys

rows = {}
for r in csv.DictReader(open(sys.argv[1])):
    rows.setdefault((r["kind"], r["workload"]), {}).setdefault(r["runtime"], []).append(r)
print("medians; cycles, kernel and user time of the server for each operation; [min-max] of the cycles")
print(f"{'workload':24} {'runtime':16} {'ops/s':>9} {'cycles':>9} {'[min-max]':>19} "
      f"{'kernel us':>9} {'user us':>8} {'p50 us':>8} {'p99 us':>8}")
for (kind, workload), runtimes in rows.items():
    for name, runs in runtimes.items():
        def mid(key, scale=1.0):
            values = [float(r[key]) for r in runs if r[key]]
            return statistics.median(values) / scale if values else None
        def show(value, width, digits):
            return f"{value:{width}.{digits}f}" if value is not None else " " * width
        cycles = [float(r["cycles"]) for r in runs]
        span = f"[{min(cycles):.0f}-{max(cycles):.0f}]"
        one = workload == "json-1"
        print(f"{kind + ' ' + workload:24} {name:16} {show(mid('ops_per_s'), 9, 0)} {show(mid('cycles'), 9, 0)} "
              f"{span:>19} {show(mid('kernel_ns', 1000), 9, 2)} {show(mid('user_ns', 1000), 8, 2)} "
              f"{show(mid('p50_us') if one else None, 8, 1)} {show(mid('p99_us') if one else None, 8, 1)}")
    print()
