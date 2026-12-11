#!/usr/bin/env python3
"""Summary of run.sh's CSV files: medians (and minimums) off and on."""
import csv
import os
import statistics
import sys

out = sys.argv[1]


def rows(name):
    path = os.path.join(out, name)
    return list(csv.DictReader(open(path))) if os.path.exists(path) else []


def line(label, off, on, unit, lower_is_better=True):
    mo, mn = statistics.median(off), statistics.median(on)
    ratio = mn / mo
    print(f"{label:24} {mo:12.1f} {mn:12.1f} {(ratio - 1) * 100:+8.1f}%   "
          f"min {min(off):10.1f} {min(on):10.1f}  max {max(off):10.1f} {max(on):10.1f}  {unit}")


micro = rows("micro.csv")
if micro:
    n = len({r["round"] for r in micro})
    print(f"micro: bench-instr cases, ns per operation (setup included), {n} rounds")
    print(f"{'case':24} {'off median':>12} {'on median':>12} {'on/off':>9}")
    for case in dict.fromkeys(r["case"] for r in micro):
        v = lambda l: [float(r["ns_per_op"]) for r in micro if r["case"] == case and r["lifo"] == l]
        line(case, v("0"), v("1"), "ns/op")
    print()

core = rows("core.csv")
if core:
    n = len({r["round"] for r in core})
    print(f"core: bench/core Gióng workloads, wall ns per operation, {n} rounds (cpu: median cpu ns/op)")
    print(f"{'workload':24} {'off median':>12} {'on median':>12} {'on/off':>9}")
    for w in dict.fromkeys(r["workload"] for r in core):
        v = lambda l, k: [int(r[k]) / int(r["ops"]) for r in core if r["workload"] == w and r["lifo"] == l]
        line(w, v("0", "wall_ns"), v("1", "wall_ns"), "ns/op")
        line(w + " (cpu)", v("0", "cpu_ns"), v("1", "cpu_ns"), "cpu ns/op")
    print()

http = rows("http.csv")
if http:
    n = len({r["round"] for r in http})
    print(f"http: bench-giong-http, one worker, {n} rounds")
    print(f"{'load':24} {'off median':>12} {'on median':>12} {'on/off':>9}")
    for load in dict.fromkeys(r["load"] for r in http):
        for k, unit in (("requests_per_s", "req/s"), ("mean_latency_us", "us mean latency"),
                        ("server_cpu_s", "server CPU s")):
            v = lambda l: [float(r[k]) for r in http if r["load"] == load and r["lifo"] == l and r[k]]
            line(f"{load} {k.split('_')[0]}", v("0"), v("1"), unit)
