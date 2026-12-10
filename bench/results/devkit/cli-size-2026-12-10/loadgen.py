#!/usr/bin/env python3
"""`giong bench` load generator: throughput and its own CPU cost, per giong
binary, interleaved round by round (the order alternates).

    loadgen.py <url> <rounds> NAME=PATH [NAME=PATH...]

Per round and binary: one run at --rate max (requests per second answered)
and one at a fixed --rate 20000 (CPU time of the giong process per request,
user + system and user alone, from getrusage: the generator's own cost, which a busy shared
machine disturbs less than throughput). 16 connections, 1 s warm-up, 3 s
measured. Prints the raw lines, then median [min-max] per binary.
"""
import json, os, resource, statistics, subprocess, sys, tempfile

url, rounds, bins = sys.argv[1], int(sys.argv[2]), [b.split("=", 1) for b in sys.argv[3:]]
csv = tempfile.mktemp(suffix=".csv")
res = {n: {"rps": [], "cpu_us_per_req": [], "user_us_per_req": []} for n, _ in bins}

def run(path, rate):
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    out = subprocess.run([path, "bench", url, "--rate", rate, "--conns", "16", "--duration", "3",
                          "--warmup", "1", "--csv", csv, "--json"], capture_output=True, text=True, check=True).stdout
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    user = after.ru_utime - before.ru_utime
    cpu = user + (after.ru_stime - before.ru_stime)
    r = json.loads(out)["data"]["rounds"][0]
    return r, cpu, user

for i in range(rounds):
    order = bins if i % 2 == 0 else bins[::-1]
    for name, path in order:
        r, _, _ = run(path, "max")
        res[name]["rps"].append(r["rps"])
        r2, cpu, user = run(path, "20000")
        # warm-up requests are sent too: count them at the same rate
        reqs = r2["answered"] * (4 / 3)
        res[name]["cpu_us_per_req"].append(cpu / reqs * 1e6)
        res[name]["user_us_per_req"].append(user / reqs * 1e6)
        print(i + 1, name, round(r["rps"]), f"{cpu / reqs * 1e6:.2f}", f"{user / reqs * 1e6:.2f}", flush=True)
os.unlink(csv) if os.path.exists(csv) else None
for name, d in res.items():
    for k, xs in d.items():
        print(f"{name:10s} {k:15s} {statistics.median(xs):10.2f} [{min(xs):.2f}-{max(xs):.2f}]")
