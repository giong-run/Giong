#!/usr/bin/env python3
"""Whether connections that go to rest hold up busy ones on the same worker.

    beside.py latency ROUNDS NAME=BINARY...   the busy connections, per 100 ms
    beside.py cpu NAME=BINARY...              the worker's CPU, per 100 ms
    beside.py summary CSV                     medians of what `latency` printed

BINARY is the server in raw/. 8,000 connections send one request each and stay
silent; 16 others send 10,000 requests a second (beside.c, compiled to
./beside or what BESIDE names). The worker looks 15 and 30 seconds after the
first of them came, and puts them at rest at the second look: `cpu` shows when.
"""

import csv
import os
import resource
import statistics
import subprocess
import sys
import time

BESIDE = os.environ.get("BESIDE", "./beside")
LOAD = ["taskset", "-c", "2", BESIDE, "3011", "8000", "16", "10000", "20", "33"]
WHEN = {"20.0 to 29.9 s": (20, 29.95), "30.0 to 30.5 s": (30, 30.55), "30.7 to 32.9 s": (30.7, 33)}


def serve(binary):
    env = dict(os.environ, GIONG_WORKERS="1", GIONG_DRIVER="uring")
    server = subprocess.Popen(["taskset", "-c", "1", binary], env=env)
    time.sleep(0.7)
    return server


def stop(server):
    server.kill()
    server.wait()
    time.sleep(0.5)


def latency(rounds, servers):
    print("variant,round,second,requests,p50_us,p99_us,longest_us")
    for r in range(rounds):
        by = r % len(servers)
        for name, binary in servers[by:] + servers[:by]:
            server = serve(binary)
            lines = subprocess.run(LOAD, stdout=subprocess.PIPE, text=True, check=True).stdout
            stop(server)
            for line in lines.splitlines():
                print(f"{name},{r},{line}", flush=True)


def cpu(servers):
    print("variant,second,cpu_ms")
    for name, binary in servers:
        server = serve(binary)

        def spent():
            tasks = f"/proc/{server.pid}/task"
            ns = (open(f"{tasks}/{t}/schedstat").read().split()[0] for t in os.listdir(tasks))
            return sum(map(int, ns)) / 1e6

        start = time.time()
        client = subprocess.Popen(LOAD, stdout=subprocess.DEVNULL)
        time.sleep(29.5)
        last = spent()
        for tenth in range(295, 325):
            time.sleep(max(0, start + (tenth + 1) / 10 - time.time()))
            now = spent()
            print(f"{name},{tenth / 10},{now - last:.1f}", flush=True)
            last = now
        client.wait()
        stop(server)


def summary(path):
    rows = {}
    for row in csv.DictReader(open(path)):
        for when, (start, end) in WHEN.items():
            if start <= float(row["second"]) < end:
                numbers = [float(row[c]) for c in ("p50_us", "p99_us", "longest_us")]
                rows.setdefault((row["variant"], when), []).append(numbers)
    print("variant, when: p50, p99 (of the calmest quarter), longest; medians of n times 100 ms")
    for (name, when), numbers in rows.items():
        p50, p99, longest = zip(*numbers)
        calm = statistics.quantiles(p99, n=4)[0]
        print(
            f"{name}, {when}: {statistics.median(p50):.1f}, {statistics.median(p99):.0f} "
            f"({calm:.0f}), {statistics.median(longest):.0f}; n = {len(numbers)}"
        )


def main():
    mode, args = sys.argv[1:2], sys.argv[2:]
    if mode == ["summary"] and len(args) == 1:
        return summary(args[0])
    limit = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
    resource.setrlimit(resource.RLIMIT_NOFILE, (limit, limit))
    if mode == ["latency"] and len(args) > 1 and args[0].isdigit():
        return latency(int(args[0]), [tuple(a.split("=", 1)) for a in args[1:]])
    if mode == ["cpu"] and args:
        return cpu([tuple(a.split("=", 1)) for a in args])
    sys.exit(__doc__)


if __name__ == "__main__":
    main()
