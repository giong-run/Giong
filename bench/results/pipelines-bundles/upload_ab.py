#!/usr/bin/env python3
"""Interleaved A/B of the lab's /upload scenario: giong against giong with
receive bundles on (same binary, GIONG_IO_URING_ON=recv-bundles).

    python3 bench/results/pipelines-bundles/upload_ab.py <body bytes> <rounds> <conns> >> raw-upload.csv

Server on CPU 3, load generator on CPUs 0-2, 5 s per run. Each round runs
both, starting with a different one each round. Prints one CSV line per run
(body, conns, runtime, round, req/s, CPU us per request); the medians go to
stderr.
"""
import os
import statistics
import sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "..", "lab"))
import lab  # noqa: E402

size, rounds, conns = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
res = {"giong": [], "giong-bundles": []}
for r in range(rounds):
    order = ["giong", "giong-bundles"] if r % 2 == 0 else ["giong-bundles", "giong"]
    for rt in order:
        s = lab.Server(rt, "3")
        try:
            out = lab.loadgen(s.port, "0-2", 3, ["--conns", conns, "--mix", "/upload", "--body", str(size)], 5, 1, s)
        finally:
            s.stop()
        res[rt].append((out["rps"], out.get("cpu_us_per_req")))
        print(f"{size},{conns},{rt},{r},{out['rps']:.0f},{out.get('cpu_us_per_req'):.2f}", flush=True)
for rt, v in res.items():
    rps = [x[0] for x in v]
    cpu = [x[1] for x in v]
    print(f"{rt}: req/s median {statistics.median(rps):.0f} ({min(rps):.0f}-{max(rps):.0f}), "
          f"CPU us/req median {statistics.median(cpu):.2f}", file=sys.stderr)
