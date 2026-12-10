#!/usr/bin/env python3
"""Median (min-max) per tag, project and kind of measure.sh's CSV lines.
Usage: summarize.py file.csv [file.csv ...]"""
import csv
import statistics
import sys
from collections import defaultdict

rows = defaultdict(list)
size = defaultdict(list)
load = defaultdict(list)
for path in sys.argv[1:]:
    for tag, proj, kind, secs, l1, nbytes in csv.reader(open(path)):
        rows[(proj, kind, tag)].append(float(secs))
        load[(proj, kind, tag)].append(float(l1))
        if nbytes:
            size[(proj, kind, tag)].append(int(nbytes))
print(f"{'project':16} {'kind':8} {'tag':24} {'n':>2} {'median':>8} {'min':>8} {'max':>8} {'load':>5} {'MB':>6}")
for key in sorted(rows):
    v = rows[key]
    unit = 1000 if key[1] in ("noop", "lib", "main") else 1
    fmt = (lambda x: f"{x*1000:7.0f}ms") if unit == 1000 else (lambda x: f"{x:7.2f}s")
    mb = f"{statistics.median(size[key])/1e6:6.0f}" if size[key] else ""
    print(f"{key[0]:16} {key[1]:8} {key[2]:24} {len(v):2} {fmt(statistics.median(v))} "
          f"{fmt(min(v))} {fmt(max(v))} {statistics.median(load[key]):5.2f} {mb}")
