#!/usr/bin/env python3
"""Tables from the csv files `run.py` writes: per point and variant, the median
(min to max) over the rounds; for the variants built with the counters, the
driver's counters per request and per park.

    python3 bench/results/starved-receives/aggregate.py bench/results/starved-receives/raw/*.csv
"""
import csv, statistics, sys


def cell(vals, fmt="{:,.0f}"):
    return f"{fmt.format(statistics.median(vals))} ({fmt.format(min(vals))} to {fmt.format(max(vals))})"


def main():
    for path in sys.argv[1:]:
        groups = {}
        for row in csv.DictReader(open(path)):
            groups.setdefault((row["point"], row["variant"]), []).append(row)
        print(f"## {path}\n")
        print("| point | variant | rounds | requests/s | CPU us/request | of it user | p50 ms | p99 ms | p99/p50 | peak RSS MiB | failed |")
        print("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
        for (point, variant), rows in groups.items():
            f = lambda col: [float(r[col]) for r in rows]
            print(f"| {point} | {variant} | {len(rows)} | {cell(f('rps'))} | {cell(f('cpu_us_per_req'), '{:.1f}')} | "
                  f"{cell(f('user_us_per_req'), '{:.1f}')} | {cell([v / 1000 for v in f('p50_us')], '{:,.2f}')} | "
                  f"{cell([v / 1000 for v in f('p99_us')], '{:,.2f}')} | "
                  f"{cell([b / a for a, b in zip(f('p50_us'), f('p99_us'))], '{:.2f}')} | "
                  f"{statistics.median(f('hwm_kib')) / 1024:,.0f} | {sum(f('errors')):.0f} |")
        counted = {k: v for k, v in groups.items() if v[0].get("parks")}
        if counted:
            print("\nCounters of the measured window, per request and per park (median of the rounds):\n")
            print("| point | variant | SQEs/request | CQEs/request | ENOBUFS/request | enters/request | "
                  "receives of one buffer armed/park | waited in the driver/park | ENOBUFS/park | "
                  "whole buffers handed out/park | parks/s |")
            print("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
            for (point, variant), rows in counted.items():
                def per(col, by):
                    vals = []
                    for r in rows:
                        n = float(r["rps"]) * float(r["stats_s"]) if by == "req" else float(r["parks"])
                        if by == "s":
                            n = float(r["stats_s"])
                        vals.append(float(r[col] or 0) / max(n, 1))
                    return statistics.median(vals)
                print(f"| {point} | {variant} | {per('sqes', 'req'):.2f} | {per('cqes', 'req'):.2f} | "
                      f"{per('enobufs', 'req'):.2f} | {per('enters', 'req'):.4f} | {per('once_armed', 'park'):,.0f} | "
                      f"{per('deferred', 'park'):,.0f} | {per('enobufs', 'park'):,.0f} | "
                      f"{per('whole_bufs', 'park'):,.0f} | {per('parks', 's'):,.0f} |")
        print()


if __name__ == "__main__":
    main()
