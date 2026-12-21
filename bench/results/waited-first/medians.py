#!/usr/bin/env python3
"""medians.py <rounds file>: the median of each column of run.sh's output for
each server, the ratio p99/p50 a round, and in how many rounds "new" is below
both runs of main."""
import collections
import statistics
import sys

runs = collections.defaultdict(list)
for line in open(sys.argv[1]):
    name, *values = line.split()
    runs[name].append([float(v) for v in values])
for name in ("base", "control", "new", "epoll"):
    rows = runs[name]
    med = [statistics.median(r[i] for r in rows) for i in range(5)]
    ratio = statistics.median(r[3] / r[1] for r in rows)
    print(f"{name:8} rounds {len(rows):2}  req/s {med[0]:7.0f}  p50 {med[1]:5.0f}  p90 {med[2]:5.0f}"
          f"  p99 {med[3]:5.0f}  p99.9 {med[4]:5.0f}  p99/p50 {ratio:.2f}")
n = len(runs["new"])
below = sum(
    1 for i in range(n)
    if runs["new"][i][3] / runs["new"][i][1]
    < min(runs["base"][i][3] / runs["base"][i][1], runs["control"][i][3] / runs["control"][i][1])
)
print(f"p99/p50 of new below both runs of main in {below} of {n} rounds")
spread = [runs["control"][i][0] / runs["base"][i][0] for i in range(n)]
print(f"req/s, control over base, a round: {min(spread):.2f} to {max(spread):.2f}")
