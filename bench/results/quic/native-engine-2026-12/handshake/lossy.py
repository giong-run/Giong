#!/usr/bin/env python3
"""A connection set up over a path that loses three datagrams in ten.

    (cd bench/quic && cargo build --release --bin path)
    bench/results/quic/native-engine-2026-12/handshake/lossy.py bench/quic/target/release/path 5000

Each run is a handshake and a request for 1 KiB on virtual time, on a path like
the interop runner's `handshakeloss` (30 ms round trip, 10 Mbit/s, 30% lost
both ways, in threes or one at a time), with its own seed. `failed`: an end
gave the connection up, or there was no answer after 120 s. The times are from
the first datagram to the end of the answer, of the runs that did not fail.
"""
import itertools
import re
import subprocess
import sys

path, runs = sys.argv[1], int(sys.argv[2])
for burst in ("3", "1"):
    for server, client in itertools.product(("native", "quinn"), repeat=2):
        took, why = [], {}
        for seed in range(1, runs + 1):
            r = subprocess.run(
                [path, "--sender", server, "--receiver", client, "--rtt-ms", "30",
                 "--mbit", "10", "--queue-ms", "30", "--loss", "0.3", "--burst", burst,
                 "--fetches", "2", "--size", "1024", "--seed", str(seed),
                 "--limit-s", "120", "--tick-us", "200"],
                capture_output=True, text=True)
            if m := re.search(r"cold_ms=([\d.]+)", r.stdout):
                took.append(float(m[1]))
            else:
                reason = (r.stderr.strip().split("\n")[1:2] or ["?"])[0]
                why[reason] = why.get(reason, 0) + 1
        took.sort()
        times = " ".join(f"p{p}={took[len(took) * p // 100]:.0f}" for p in (50, 75, 90, 95, 99))
        print(f"burst={burst} server={server} client={client} runs={runs} "
              f"failed={runs - len(took)} {times} mean={sum(took) / len(took):.0f} ms", why or "",
              flush=True)
