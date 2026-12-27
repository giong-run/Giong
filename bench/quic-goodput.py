#!/usr/bin/env python3
"""Goodput of both QUIC engines over simulated paths that lose or reorder
packets, seed by seed: the tables of
bench/results/quic/native-engine-2026-12/README.md.

    (cd bench/quic && cargo build --release --bin path)
    bench/quic-goodput.py run OUT_DIR        # 4,600 transfers, all cores
    bench/quic-goodput.py show OUT_DIR

Each transfer is one run of bench/quic/src/bin/path.rs, on virtual time, so
the goodput of a seed does not depend on the machine or on what else it
does (the CPU columns do): with quinn-proto on both sides it repeats exactly,
the native engine varies a little, as the packet numbers it leaves out are
random. `random-LOSS`: 100 Mbit/s, 50 ms. `heavy-RTT-LOSS`:
1 MiB at 1 Gbit/s. `reorder-SHARE-HOW`: 16 MiB at 100 Mbit/s, 50 ms, a share of
the packets late by 1 to 20 packets or 1 to 10 ms. `fetch-SIZE-LOSS`: 21 answers
one after another on a connection, 20 Mbit/s, 50 ms, in fetches.csv;
`fetch-far-SIZE-LOSS`: 20 at 200 Mbit/s and 200 ms. BIN is another build of
`path`, SETS a prefix of the sets to run.
"""
import collections
import csv
import math
import os
import re
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))
TARGET = os.environ.get("CARGO_TARGET_DIR", os.path.join(HERE, "quic", "target"))
BIN = os.environ.get("BIN", os.path.join(TARGET, "release", "path"))
MIB = 1 << 20
TO_BOTH = [("quinn", "quinn"), ("native", "quinn"), ("quinn", "native"), ("native", "native")]
SHORT = {"quinn": "quinn-proto", "native": "native"}


def sets():
    """(set, pairs of engines, seeds, arguments of `path`)"""
    base = "--rtt-ms 50 --mbit 100 --queue-ms 50"
    for loss, seeds, mib in ((0.001, 30, 32), (0.01, 100, 8), (0.03, 100, 4), (0.05, 100, 4)):
        yield f"random-{loss}", TO_BOTH, seeds, f"{base} --size {mib * MIB} --loss {loss}"
    for rtt in (2, 10, 50):
        for loss in (0.05, 0.1, 0.2, 0.3):
            args = f"--rtt-ms {rtt} --mbit 1000 --queue-ms 50 --size {MIB} --loss {loss}"
            yield f"heavy-{rtt}-{loss}", [TO_BOTH[0], TO_BOTH[1], TO_BOTH[3]], 40, args
    for share in (0, 0.001, 0.01, 0.05):
        for how in ("pkts 20", "ms 10"):
            if share or how == "pkts 20":
                args = f"{base} --size {16 * MIB} --reorder {share} --reorder-{how}"
                yield f"reorder-{share}-{how.split()[0]}", TO_BOTH[:2], 20, args
    for size in (1000, 10_000, 100_000):
        for loss in (0.01, 0.05, 0.1, 0.2, 0.3):
            args = (
                f"--rtt-ms 50 --mbit 20 --queue-ms 50 --size {size} --loss {loss}"
                " --fetches 21 --gap-ms 100"
            )
            yield f"fetch-{size}-{loss}", TO_BOTH[:2], 40, args
    for size in (1_000_000, 3_000_000):
        for loss in (0.0003, 0.001):
            args = (
                f"--rtt-ms 200 --mbit 200 --queue-ms 100 --size {size} --loss {loss}"
                " --fetches 20 --gap-ms 100"
            )
            yield f"fetch-far-{size}-{loss}", TO_BOTH, 24, args


def one(job):
    name, sender, receiver, seed, args = job
    line = subprocess.run(
        [BIN, "--sender", sender, "--receiver", receiver, "--seed", str(seed), *args.split()],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    ).stdout
    # A transfer that does not end is a row without values.
    row = {"set": name, "sender": sender, "receiver": receiver, "seed": seed}
    row.update(re.findall(r"([a-z_]+)=(\S+)", line))
    return row


def run(out):
    os.makedirs(out, exist_ok=True)
    only = os.environ.get("SETS", "")
    jobs = [
        (name, s, r, seed, args)
        for name, pairs, seeds, args in sets()
        if name.startswith(only)
        for s, r in pairs
        for seed in range(1, seeds + 1)
    ]
    with ThreadPoolExecutor(os.cpu_count()) as pool:
        rows = list(pool.map(one, jobs))
    for file, fetch in (("goodput.csv", False), ("fetches.csv", True)):
        part = [r for r in rows if r["set"].startswith("fetch") == fetch]
        if not part:
            continue
        head = list(max(part, key=len))
        with open(os.path.join(out, file), "w", newline="") as f:
            w = csv.DictWriter(f, head, restval="", lineterminator="\n")
            w.writeheader()
            w.writerows(part)


def mean(xs):
    m = sum(xs) / len(xs)
    var = sum((x - m) ** 2 for x in xs) / max(1, len(xs) - 1)
    return m, math.sqrt(var / len(xs))


def table(path, value, unit, better):
    """One line for each set: the mean of `value`, and against quinn-proto on
    both sides the ratio of the times, seed by seed (geometric mean)."""
    rows = collections.defaultdict(dict)
    order = []
    for r in csv.DictReader(open(path)):
        if r["set"] not in order:
            order.append(r["set"])
        if r[value]:
            rows[r["set"], r["sender"], r["receiver"]][r["seed"]] = value_of(r, value)
        else:
            print(f"no end: {r['set']} {r['sender']} to {r['receiver']}, seed {r['seed']}")
    print(f"| {unit} | " + " | ".join(f"{SHORT[s]} to {SHORT[r]}" for s, r in TO_BOTH) + " |")
    print("|---|---|---|---|---|")
    for name in order:
        base = rows[name, "quinn", "quinn"]
        cells = []
        for pair in TO_BOTH:
            mine = rows.get((name, *pair))
            if not mine:
                cells.append("")
                continue
            m, e = mean([v[0] for v in mine.values()])
            cell = f"{m:.4g} ± {e:.2g}"
            if pair != TO_BOTH[0]:
                both = [math.log(mine[s][1] / base[s][1]) for s in mine if s in base]
                t, te = mean(both)
                cell += f" ({better}{math.exp(t):.3f} ± {math.exp(t) * te:.3f})"
            cells.append(cell)
        print(f"| {name} | " + " | ".join(cells) + " |")


def value_of(row, value):
    """What to show, and the time to compare."""
    if value == "goodput_mbit":
        return float(row[value]), float(row["secs"])
    ms = [float(x) for x in row["fetch_ms"].split(",") if x][1:20]
    return sum(ms) / len(ms), sum(ms) / len(ms)


def main():
    if len(sys.argv) != 3 or sys.argv[1] not in ("run", "show"):
        sys.exit(__doc__)
    if sys.argv[1] == "run":
        run(sys.argv[2])
    for file, value, unit in (
        ("goodput.csv", "goodput_mbit", "Mbit/s (time)"),
        ("fetches.csv", "fetch_ms", "ms an answer (time)"),
    ):
        path = os.path.join(sys.argv[2], file)
        if os.path.exists(path):
            table(path, value, unit, "x")
            print()


main()
