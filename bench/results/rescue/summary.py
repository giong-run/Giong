#!/usr/bin/env python3
"""Prints the tables of README.md from raw.csv: per scenario and server, the median over
the rounds with the range, and for the closed loops each server's requests per second as
a ratio to `main` of the same round and driver.

    summary.py [raw.csv]
"""

import csv
import statistics
import sys
from collections import defaultdict

rows = list(csv.DictReader(open(sys.argv[1] if len(sys.argv) > 1 else "raw.csv")))
by = defaultdict(list)
for row in rows:
    by[row["scenario"], row["server"]].append(row)


def med(values):
    values = [float(v) for v in values]
    return statistics.median(values), min(values), max(values)


def cell(values, unit=1.0, digits=0):
    m, lo, hi = med(values)
    return f"{m / unit:,.{digits}f} ({lo / unit:,.{digits}f}–{hi / unit:,.{digits}f})"


scenarios = []
for row in rows:
    if row["scenario"] not in scenarios:
        scenarios.append(row["scenario"])

for scenario in scenarios:
    servers = []
    for row in rows:
        if row["scenario"] == scenario and row["server"] not in servers:
            servers.append(row["server"])
    servers.sort()
    closed = scenario.startswith("closed")
    print(f"\n### {scenario} ({len(by[scenario, servers[0]])} rounds)\n")
    if closed:
        print("| Server | requests/s | ratio to `main`, same round | rounds ahead | CPU µs/request |")
        print("|---|---|---|---|---|")
    else:
        print("| Server | p50 µs | p99 µs | p99.9 ms | CPU µs/request | errors |")
        print("|---|---|---|---|---|---|")
    for server in servers:
        got = by[scenario, server]
        cpu = cell([r["cpu_us_per_req"] for r in got], digits=1)
        if closed:
            base = "main-epoll" if server.endswith("-epoll") else "main"
            main = {r["round"]: float(r["rps"]) for r in by[scenario, base]}
            ratios = [float(r["rps"]) / main[r["round"]] for r in got if r["round"] in main]
            if not ratios:
                continue
            ahead = sum(1 for ratio in ratios if ratio > 1)
            ratio = f"{statistics.median(ratios):.3f} ({min(ratios):.3f}–{max(ratios):.3f})"
            rps = cell([r["rps"] for r in got], unit=1000, digits=1) + "k"
            print(f"| {server} | {rps} | {ratio} | {ahead}/{len(ratios)} | {cpu} |")
        else:
            p50 = cell([r["json_p50_us"] for r in got])
            p99 = cell([r["json_p99_us"] for r in got])
            p999 = cell([r["json_p999_us"] for r in got], unit=1000, digits=1)
            errors = sum(int(float(r["errors"])) for r in got)
            print(f"| {server} | {p50} | {p99} | {p999} | {cpu} | {errors} |")
