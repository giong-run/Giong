#!/usr/bin/env python3
"""The database clients with and without an arena (the `allocator-api` feature).

Counts, under callgrind, the instructions and allocations of one query with
`query` and with `query_in` and an arena made for each query, for giong-postgres
and giong-mysql against bench/instr's fake servers, on both Linux drivers, with
two allocators: bench/instr's fixed-cost size classes (what the `instr` gate
uses) and glibc's malloc (what a program gets by default):

    python3 bench/arena.py [--rounds 3] [--toolchain 1.100.1]

Needs valgrind and Rust 1.100 or newer (the stable `Allocator` trait), newer
than the compiler bench/instr's baseline is pinned to: the cases
`postgres-query-in` and `mysql-query-in` are built only with bench/instr's
`arena` feature. Writes bench/results/arena/raw.csv (every round) and
summary.txt (medians), and prints the summary.
"""

import argparse
import json
import os
import statistics
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "scripts"))
import instr  # noqa: E402  (scripts/instr.py: the same measurement as the gate)

CASES = ["postgres-query", "postgres-query-in", "mysql-query", "mysql-query-in"]
ALLOCATORS = {"fixed": {}, "glibc": {"GIONG_INSTR_GLIBC": "1"}}


def build(toolchain):
    out = subprocess.run(
        ["cargo", f"+{toolchain}", "build", "--release", "--locked", "--features", "arena",
         "--message-format=json-render-diagnostics"],
        cwd=instr.CRATE, check=True, stdout=subprocess.PIPE, text=True,
    ).stdout
    for line in out.splitlines():
        msg = json.loads(line)
        if msg.get("reason") == "compiler-artifact" and msg["target"]["name"] == "bench-instr" \
                and msg.get("executable"):
            return msg["executable"]
    sys.exit("cargo built bench/instr but named no bench-instr binary")


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--rounds", type=int, default=3)
    p.add_argument("--toolchain", default="1.100.1")
    p.add_argument("--out", default=os.path.join(ROOT, "bench", "results", "arena"))
    args = p.parse_args()
    os.environ["RUSTUP_TOOLCHAIN"] = args.toolchain
    binary = build(args.toolchain)
    env = instr.environment(binary)
    raw = []  # (round, allocator, driver, case, metric, value)
    with tempfile.TemporaryDirectory() as tmp:
        for r in range(1, args.rounds + 1):
            for alloc, extra in ALLOCATORS.items():
                for k in ("GIONG_INSTR_GLIBC",):
                    os.environ.pop(k, None)
                os.environ.update(extra)
                for driver in instr.DRIVERS:
                    for case in CASES:
                        for metric, value in instr.measure_case(binary, driver, case, tmp).items():
                            raw.append((r, alloc, driver, case, metric, value))
            print(f"== round {r} of {args.rounds} done", file=sys.stderr)
    os.makedirs(args.out, exist_ok=True)
    head = [f"# bench/arena.py, {args.rounds} rounds, {instr.ITERATIONS} queries after "
            f"{instr.WARMUP} of warm-up"] + [f"# {k}: {v}" for k, v in env.items()]
    with open(os.path.join(args.out, "raw.csv"), "w") as f:
        f.write("\n".join(head) + "\nround,allocator,driver,case,metric,value\n")
        for row in raw:
            f.write(",".join(map(str, row[:5])) + f",{row[5]:.3f}\n")
    med = {}
    for key in dict.fromkeys(row[1:5] for row in raw):
        med[key] = statistics.median(row[5] for row in raw if row[1:5] == key)
    lines = head + ["", "allocator driver   client    query      query_in   change   "
                    "allocations (query -> query_in)"]
    for alloc in ALLOCATORS:
        for driver in instr.DRIVERS:
            for db in ("postgres", "mysql"):
                a = med[(alloc, driver, f"{db}-query", "instructions")]
                b = med[(alloc, driver, f"{db}-query-in", "instructions")]
                na = med[(alloc, driver, f"{db}-query", "allocations")]
                nb = med[(alloc, driver, f"{db}-query-in", "allocations")]
                lines.append(f"{alloc:9} {driver:8} {db:9} {a:9.1f}  {b:9.1f}  "
                             f"{(b - a) / a * 100:+6.2f}%   {na:.0f} -> {nb:.0f}")
    lines.append("")
    lines.append("Allocations count both ends: the fake servers make 9 (PostgreSQL) and 18 "
                 "(MySQL) of them per query, the clients 5 with `query`.")
    text = "\n".join(lines) + "\n"
    with open(os.path.join(args.out, "summary.txt"), "w") as f:
        f.write(text)
    print(text)


if __name__ == "__main__":
    main()
