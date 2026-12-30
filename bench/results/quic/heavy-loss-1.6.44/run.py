#!/usr/bin/env python3
"""Large transfers over a simulated path that loses packets: giong's engine of
1.6.44 against quinn-proto. Virtual time, so the machine's load does not matter.
A seed fixes the loss, not all the engines draw at random, so a second run
differs a little (by 1% or less in the means).

    cd bench/quic
    cargo build --release --bin path
    python3 ../results/quic/heavy-loss-1.6.44/run.py target/release/path > runs.csv
    python3 ../results/quic/heavy-loss-1.6.44/run.py --table runs.csv
"""
import concurrent.futures
import csv
import itertools
import os
import re
import statistics
import subprocess
import sys

SEEDS = range(1, 101)
MIB = 1 << 20
PATH = "--mbit 100 --queue-ms 50 --burst 1".split()
KEYS = ("secs", "sent_x", "lost")
# The receiver: "same" runs the sender's engine, "quinn" is always quinn-proto.
SETS = (
    ("same", (1, 20, 100), (100_000, MIB, 8 * MIB), (0.01, 0.05, 0.1, 0.2)),
    ("quinn", (2, 10, 20, 50, 100), (MIB,), (0.01, 0.05, 0.1, 0.2, 0.3)),
)


def one(binary, job):
    receiver, rtt, size, loss, sender, seed = job
    args = ["--sender", sender, "--receiver", sender if receiver == "same" else receiver]
    args += ["--rtt-ms", rtt, "--size", size, "--loss", loss, "--seed", seed]
    out = subprocess.run(
        [binary, *map(str, args), *PATH], capture_output=True, text=True, timeout=600
    ).stdout
    got = dict(re.findall(r"(\w+)=(\S+)", out))
    return [*job, *(got.get(k, "") for k in KEYS)]


def run(binary):
    jobs = []
    for receiver, rtts, sizes, losses in SETS:
        jobs += itertools.product([receiver], rtts, sizes, losses, ("native", "quinn"), SEEDS)
    out = csv.writer(sys.stdout, lineterminator="\n")
    out.writerow(["receiver", "rtt_ms", "size", "loss", "sender", "seed", *KEYS])
    with concurrent.futures.ThreadPoolExecutor(os.cpu_count()) as pool:
        for row in pool.map(lambda job: one(binary, job), jobs):
            out.writerow(row)


def table(path):
    cells = {}
    for r in csv.DictReader(open(path)):
        key = r["receiver"], int(r["size"]), float(r["loss"]), int(r["rtt_ms"])
        cells.setdefault(key, {}).setdefault(r["sender"], []).append(r["secs"])
    print(
        "| receiver | size | loss | round trip | native, s | quinn-proto, s | time "
        "| lost, native | lost, quinn-proto |"
    )
    print("|---|---:|---:|---:|---:|---:|---:|---:|---:|")
    order = sorted(cells.items(), key=lambda c: (c[0][0] != "same", c[0]))
    for (receiver, size, loss, rtt), by in order:
        done = {e: [float(s) for s in by[e] if s] for e in by}
        mean = {e: statistics.mean(done[e]) for e in done}
        gone = {e: len(by[e]) - len(done[e]) for e in by}
        name = "the sender's engine" if receiver == "same" else "quinn-proto"
        print(
            f"| {name} | {size / 1e6:.1f} MB | {loss * 100:g}% | {rtt} ms "
            f"| {mean['native']:.3f} | {mean['quinn']:.3f} | x{mean['native'] / mean['quinn']:.2f} "
            f"| {gone['native']} | {gone['quinn']} |"
        )


if sys.argv[1] == "--table":
    table(sys.argv[2])
else:
    run(sys.argv[1])
