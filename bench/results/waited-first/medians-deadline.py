#!/usr/bin/env python3
"""medians-deadline.py <rounds file>: the median of each column of
run-own-read-deadline.sh's output for each server, in how many rounds the
p99 and the p99.9 of `drain` and of `both` are below both runs of main, and
their requests a second over the mean of main's two runs, a round."""
import collections
import statistics
import sys

runs = collections.defaultdict(list)
for line in open(sys.argv[1]):
    name, *values = line.split()
    runs[name].append([float(v) for v in values])
for name in ("base", "control", "drain", "both", "epoll"):
    rows = runs[name]
    med = [statistics.median(r[i] for r in rows) for i in range(5)]
    print(f"{name:8} rounds {len(rows):2}  req/s {med[0]:7.0f}  p50 {med[1]:5.0f}  p90 {med[2]:5.0f}"
          f"  p99 {med[3]:5.0f}  p99.9 {med[4]:6.0f}")
n = len(runs["both"])
for name in ("drain", "both"):
    for column, what in ((3, "p99"), (4, "p99.9")):
        below = sum(
            1 for i in range(n)
            if runs[name][i][column] < min(runs["base"][i][column], runs["control"][i][column])
        )
        print(f"{what} of {name} below both runs of main in {below} of {n} rounds")
    ratio = statistics.median(
        runs[name][i][0] / ((runs["base"][i][0] + runs["control"][i][0]) / 2) for i in range(n)
    )
    print(f"req/s of {name} over main, a round: median {ratio:.3f}")
