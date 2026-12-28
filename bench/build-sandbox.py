#!/usr/bin/env python3
"""What the build sandbox costs: CPU and wall time of a clean `giong test` of a
new project, twice without it and once in it for each round, in rotating order.

    bench/build-sandbox.py GIONG ROUNDS OUT.jsonl

GIONG is a giong command built from this checkout (`cargo build --release -p
giong-cli`). Linux; the crates the project needs must be in cargo's cache. The
project is made in a new temporary directory, which goes at the end.

With BENCH_APPEND=1 the rounds go on from those already in OUT, for a machine
that is quiet only for a while at a time: the order goes on rotating, and the
medians are over all of them.
"""
import json
import os
import pathlib
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

KINDS = {"off": "--no-sandbox", "off-again": "--no-sandbox", "on": "--sandbox"}


def once(giong, project, kind):
    shutil.rmtree(project / "target", ignore_errors=True)
    env = dict(os.environ, CARGO_INCREMENTAL="0", CARGO_NET_OFFLINE="true")
    env.pop("CARGO_TARGET_DIR", None)
    load, start = os.getloadavg()[0], time.monotonic()
    run = subprocess.Popen(
        [giong, "test", KINDS[kind]], cwd=project, env=env,
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
    )
    said = run.stderr.read()
    _, status, use = os.wait4(run.pid, 0)
    if status != 0:
        sys.exit(said[-4000:])
    return {
        "kind": kind,
        "cpu": round(use.ru_utime + use.ru_stime, 2),
        "wall": round(time.monotonic() - start, 2),
        "load": round(load, 1),
    }


def main():
    giong, rounds, out = os.path.abspath(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
    checkout = pathlib.Path(__file__).resolve().parent.parent
    append = os.environ.get("BENCH_APPEND") == "1" and os.path.exists(out)
    rows = [json.loads(x) for x in open(out)] if append else []
    base = max((x["round"] for x in rows), default=-1) + 1
    with tempfile.TemporaryDirectory() as tmp, open(out, "a" if append else "w") as f:
        subprocess.run(
            [giong, "new", "app", "--tls", "--no-git", "--giong-path", checkout],
            cwd=tmp, check=True, stdout=subprocess.DEVNULL,
        )
        for r in range(base, base + rounds):
            for i in range(3):
                row = once(giong, pathlib.Path(tmp, "app"), list(KINDS)[(r + i) % 3])
                rows.append(dict(row, round=r))
                print(json.dumps(rows[-1]), file=f, flush=True)
    for what in ("cpu", "wall"):
        of = {k: [x[what] for x in sorted(rows, key=lambda x: x["round"]) if x["kind"] == k]
              for k in KINDS}
        for k in KINDS:
            by = [a / b for a, b in zip(of[k], of["off"])]
            print(f"{what:4} {k:9} median {statistics.median(of[k]):6.1f} s, ratio "
                  f"{statistics.median(by):.2f} ({min(by):.2f} to {max(by):.2f})")


if __name__ == "__main__":
    main()
