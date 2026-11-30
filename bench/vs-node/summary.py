"""Summary of bench/vs-node.sh: medians of every round, in MiB.

    python3 bench/vs-node/summary.py OUT RATE
"""
import csv
import statistics
import sys

out, rate = sys.argv[1], sys.argv[2]
rows = list(csv.DictReader(open(f"{out}/raw.csv")))
servers = list(dict.fromkeys(r["server"] for r in rows))
GIONG = {"giong-web", "giong-http", "giong-web-4w"}


def med(server, scenario, key="rss_kib"):
    vals = [float(r[key]) for r in rows
            if r["server"] == server and r["scenario"] == scenario and r[key] not in ("", "nan")]
    return statistics.median(vals) if vals else None


def rng(server, scenario, key="rss_kib"):
    vals = [float(r[key]) for r in rows
            if r["server"] == server and r["scenario"] == scenario and r[key] not in ("", "nan")]
    return (min(vals), max(vals)) if vals else None


def mib(v):
    return "-" if v is None else f"{v / 1024:.1f}"


rounds = len({r["round"] for r in rows})
print(f"Resident memory (RSS, MiB), median of {rounds} rounds; a fresh server per scenario.")
print("cold = just started; warm = after a warm-up, no traffic; idle1k/idle10k = 1,000/10,000")
print(f"idle keep-alive connections; rate = steady RSS at {rate} req/s of GET /users;")
print("peak = highest RSS over the whole run (VmHWM) in the rate / saturate scenario.")
print()
cols = [("cold", "rss_kib"), ("warm", "rss_kib"), ("idle1k", "rss_kib"), ("idle10k", "rss_kib"),
        ("rate", "rss_kib"), ("rate", "peak_kib"), ("saturate", "peak_kib")]
heads = ["cold", "warm", "idle1k", "idle10k", "rate", "rate pk", "sat pk"]
print(f"{'server':17}" + "".join(f"{h:>9}" for h in heads) + f"{'sat req/s':>11}")
for s in servers:
    vals = [mib(med(s, sc, k)) for sc, k in cols]
    rps = med(s, "saturate", "rps")
    print(f"{s:17}" + "".join(f"{v:>9}" for v in vals) + f"{'-' if rps is None else f'{rps:.0f}':>11}")

print()
print("PSS (shared pages split between processes), MiB, median:")
print(f"{'server':17}" + "".join(f"{h:>9}" for h in ["warm", "idle10k", "rate"]))
for s in servers:
    print(f"{s:17}" + "".join(f"{mib(med(s, sc, 'pss_kib')):>9}" for sc in ["warm", "idle10k", "rate"]))

print()
print("Connections still open when idle1k / idle10k were counted (min over rounds):")
for s in servers:
    lo = [rng(s, sc, "conns") for sc in ["idle1k", "idle10k"]]
    print(f"  {s:17} " + " / ".join("-" if r is None else f"{r[0]:.0f}" for r in lo))

print()
print(f"Fixed rate ({rate} req/s, 50 connections): req/s reached, success rate, p99 latency (median):")
for s in servers:
    rps, ok, p99 = med(s, "rate", "rps"), med(s, "rate", "ok"), med(s, "rate", "p99_ms")
    if rps is not None:
        print(f"  {s:17} {rps:>7.0f} req/s  ok {ok:.4f}  p99 {p99:.2f} ms")

print()
print("Range over rounds (min-max RSS MiB), idle10k and rate:")
for s in servers:
    parts = []
    for sc in ["idle10k", "rate"]:
        r = rng(s, sc)
        parts.append("-" if r is None else f"{r[0] / 1024:.1f}-{r[1] / 1024:.1f}")
    print(f"  {s:17} " + "   ".join(parts))

pairs = [("giong-web", "fastify"), ("giong-web", "express"), ("giong-http", "node-http"),
         ("giong-web-4w", "fastify-cluster4")]
print()
print("Node RSS / giong RSS (how many times more memory Node uses), from the medians:")
print(f"{'pair':32}" + "".join(f"{h:>9}" for h in heads))
for g, n in pairs:
    if g not in servers or n not in servers:
        continue
    cells = []
    for sc, k in cols:
        a, b = med(g, sc, k), med(n, sc, k)
        cells.append("-" if not a or b is None else f"{b / a:.1f}x")
    print(f"{n + ' / ' + g:32}" + "".join(f"{c:>9}" for c in cells))

print()
print("Deploy size (size.csv):")
for r in csv.DictReader(open(f"{out}/size.csv")):
    b = int(r["bytes"])
    shown = f"{b}" if "files" in r["item"] else f"{b / 1e6:.2f} MB" if b >= 100_000 else f"{b} B"
    print(f"  {r['item']:36} {shown:>12}")
