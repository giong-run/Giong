#!/usr/bin/env python3
"""Large transfers over a simulated path that loses packets: giong's engine as
it is (RFC 9438), giong's engine with quinn-proto's growth of the window (RFC
8312, `rfc8312.patch`), and quinn-proto. Virtual time, so the machine's load
does not matter and a seed gives the same row each time.

    cd bench/quic
    cargo build --release --bin path            # keep it as path-9438
    git apply ../results/quic/loss-growth-2026-12/rfc8312.patch
    cargo build --release --bin path            # keep it as path-8312
    python3 run.py path-9438 path-8312 60 > runs.csv
    python3 run.py --table runs.csv > summary.txt
"""
import concurrent.futures
import csv
import itertools
import re
import statistics
import subprocess
import sys

LOSS = (0, 0.01, 0.05, 0.1, 0.2)
SIZE = (100_000, 1 << 20, 8 << 20)
RTT = (1, 20, 100)
PATH = "--mbit 100 --queue-ms 50 --burst 1".split()
KEYS = ("secs", "sent_x", "lost")


def one(job):
    (name, binary, engine), rtt, size, loss, seed = job
    args = ["--sender", engine, "--receiver", engine, "--rtt-ms", rtt]
    args += ["--size", size, "--loss", loss, "--seed", seed]
    try:
        out = subprocess.run(
            [binary, *map(str, args), *PATH], capture_output=True, text=True, timeout=600
        ).stdout
    except subprocess.TimeoutExpired:
        out = ""
    got = dict(re.findall(r"(\w+)=(\S+)", out))
    return [name, rtt, size, loss, seed, *(got.get(k, "") for k in KEYS)]


def run(fixed, patched, seeds):
    engines = (
        ("giong", fixed, "native"),
        ("giong-rfc8312", patched, "native"),
        ("quinn-proto", fixed, "quinn"),
    )
    jobs = itertools.product(engines, RTT, SIZE, LOSS, range(1, seeds + 1))
    out = csv.writer(sys.stdout, lineterminator="\n")
    out.writerow(["engine", "rtt_ms", "size", "loss", "seed", *KEYS])
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        for row in pool.map(one, jobs):
            out.writerow(row)


def table(path):
    rows = list(csv.DictReader(open(path)))
    names = list(dict.fromkeys(r["engine"] for r in rows))
    cells = {}
    for r in rows:
        key = r["engine"], int(r["rtt_ms"]), int(r["size"]), float(r["loss"])
        cells.setdefault(key, []).append(r)
    print("Seconds to finish: mean (10% / 50% / 90% of the seeds). x: mean over quinn-proto's.")
    print("sent: bytes sent over the payload, mean. A run that ended early is counted as such.\n")
    print("%-26s" % "path, size, loss" + "".join("%-62s" % n for n in names))
    for rtt, size, loss in itertools.product(RTT, SIZE, LOSS):
        line = "%-26s" % f"{rtt} ms, {size / 1e6:.1f} MB, {loss * 100:g}%"
        mean = {}
        for n in names:
            got = [r for r in cells[n, rtt, size, loss] if r["secs"]]
            mean[n] = statistics.mean(float(r["secs"]) for r in got)
        for n in names:
            all_ = cells[n, rtt, size, loss]
            got = sorted(float(r["secs"]) for r in all_ if r["secs"])
            at = [got[min(int(len(got) * q), len(got) - 1)] for q in (0.1, 0.5, 0.9)]
            sent = statistics.mean(float(r["sent_x"]) for r in all_ if r["sent_x"])
            cell = "%.3f (%.3f / %.3f / %.3f) x%.2f sent %.2f" % (
                mean[n], *at, mean[n] / mean["quinn-proto"], sent
            )
            if len(got) < len(all_):
                cell += " %d ended" % (len(all_) - len(got))
            line += "%-62s" % cell
        print(line.rstrip())


if sys.argv[1] == "--table":
    table(sys.argv[2])
else:
    run(sys.argv[1], sys.argv[2], int(sys.argv[3]))
