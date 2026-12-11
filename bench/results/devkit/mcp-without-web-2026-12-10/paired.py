#!/usr/bin/env python3
"""Per-round differences of an interleaved A/B run (ab_projects.sh output).

Each round of ab_projects.sh builds both sides back to back (A B, then B A),
so the two builds of a round ran at about the same load. Prints, per file and
for all files together: the median [min-max] of each side, and the median
[min-max] of (after - before) over the rounds.
Usage: paired.py <before-tag> <after-tag> file.csv [file.csv ...]
"""
import csv
import statistics
import sys

before, after = sys.argv[1], sys.argv[2]


def fmt(v):
    return f"{statistics.median(v):.2f} s [{min(v):.2f}-{max(v):.2f}]"


def rounds(path):
    rows = [r for r in csv.reader(open(path)) if r[2] == "clean"]
    out = []
    for i in range(0, len(rows) - 1, 2):
        pair = {rows[i][0]: rows[i], rows[i + 1][0]: rows[i + 1]}
        b, a = pair[before], pair[after]
        out.append((float(b[3]), float(a[3]), float(b[4]), float(a[4])))
    return out


everything = []
for path in sys.argv[3:]:
    rs = rounds(path)
    everything += rs
    for label, rs_ in ((path, rs),):
        loads = [x[2] for x in rs_] + [x[3] for x in rs_]
        print(f"{label}: {len(rs_)} rounds, load {min(loads):.2f}-{max(loads):.2f}")
        print(f"  {before:8} {fmt([x[0] for x in rs_])}")
        print(f"  {after:8} {fmt([x[1] for x in rs_])}")
        d = [x[1] - x[0] for x in rs_]
        print(f"  after - before, per round: {statistics.median(d):+.2f} s [{min(d):+.2f} to {max(d):+.2f}]")
if len(sys.argv) > 4:
    rs = everything
    print(f"all: {len(rs)} rounds")
    print(f"  {before:8} {fmt([x[0] for x in rs])}")
    print(f"  {after:8} {fmt([x[1] for x in rs])}")
    d = [x[1] - x[0] for x in rs]
    print(f"  after - before, per round: {statistics.median(d):+.2f} s [{min(d):+.2f} to {max(d):+.2f}]")
