"""Summary of bench/vs-stacks.sh: medians of every round, in MiB.

    python3 bench/vs-stacks/summary.py OUT RATE
"""
import csv
import statistics
import sys
from collections import OrderedDict

out, rate = sys.argv[1], sys.argv[2]
rows = list(csv.DictReader(open(f"{out}/raw.csv")))
servers = list(dict.fromkeys(r["server"] for r in rows))
W = max(13, max(len(s) for s in servers) + 1)
BASE = "giong-web"


def vals(server, scenario, key):
    return [float(r[key]) for r in rows
            if r["server"] == server and r["scenario"] == scenario and r[key] not in ("", "nan")]


def med(server, scenario, key="rss_kib"):
    v = vals(server, scenario, key)
    return statistics.median(v) if v else None


def mib(v):
    return "-" if v is None else f"{v / 1024:.1f}"


rounds = len({r["round"] for r in rows})
cols = [("cold", "rss_kib"), ("warm", "rss_kib"), ("idle1k", "rss_kib"), ("idle10k", "rss_kib"),
        ("rate", "rss_kib"), ("rate", "peak_kib"), ("saturate", "peak_kib")]
heads = ["cold", "warm", "idle1k", "idle10k", "rate", "rate pk", "sat pk"]
print(f"Resident memory (RSS, MiB), median of {rounds} rounds; a fresh server per scenario.")
print(f"rate = steady RSS at {rate} req/s of GET /users; pk = peak (VmHWM). See bench/vs-stacks.sh.")
print()
print(f"{'server':{W}}" + "".join(f"{h:>9}" for h in heads) + f"{'sat req/s':>11}")
for s in servers:
    rps = med(s, "saturate", "rps")
    print(f"{s:{W}}" + "".join(f"{mib(med(s, sc, k)):>9}" for sc, k in cols)
          + f"{'-' if rps is None else f'{rps:.0f}':>11}")

print()
print(f"How many times more memory than {BASE} (from the medians):")
print(f"{'server':{W}}" + "".join(f"{h:>9}" for h in heads))
for s in servers:
    if s == BASE:
        continue
    cells = []
    for sc, k in cols:
        a, b = med(BASE, sc, k), med(s, sc, k)
        cells.append("-" if not a or b is None else f"{b / a:.1f}x")
    print(f"{s:{W}}" + "".join(f"{c:>9}" for c in cells))

print()
print(f"Fixed rate ({rate} req/s, 50 connections): req/s reached, success rate and latency in ms,")
print("median over rounds (p50 and p99.9 only where recorded), and the p99 range:")
for s in servers:
    rps, ok, p99 = med(s, "rate", "rps"), med(s, "rate", "ok"), med(s, "rate", "p99_ms")
    if rps is None:
        continue
    extra = ""
    if "p50_ms" in rows[0]:
        p50, p999 = med(s, "rate", "p50_ms"), med(s, "rate", "p999_ms")
        extra = f"  p50 {p50:.2f}  p99.9 {p999:.2f}"
    lo = min(vals(s, "rate", "p99_ms")); hi = max(vals(s, "rate", "p99_ms"))
    print(f"  {s:{W}} {rps:>7.0f} req/s  ok {ok:.4f}  p99 {p99:.2f} ({lo:.2f}-{hi:.2f}){extra}")

print()
print("Connections still open when counted, idle1k / idle10k (min over rounds):")
for s in servers:
    lo = [vals(s, sc, "conns") for sc in ["idle1k", "idle10k"]]
    print(f"  {s:{W}} " + " / ".join("-" if not v else f"{min(v):.0f}" for v in lo))

print()
print("Range over rounds (min-max RSS MiB), warm / idle10k / rate:")
for s in servers:
    parts = []
    for sc in ["warm", "idle10k", "rate"]:
        v = vals(s, sc, "rss_kib")
        parts.append("-" if not v else f"{min(v) / 1024:.1f}-{max(v) / 1024:.1f}")
    print(f"  {s:{W}} " + "   ".join(parts))

print()
print("Deploy size (size.csv), MB:")
total = OrderedDict()
for r in csv.DictReader(open(f"{out}/size.csv")):
    b = int(r["bytes"])
    total[r["stack"]] = total.get(r["stack"], 0) + b
    print(f"  {r['stack']:{W}} {r['item']:58} {b / 1e6:>9.2f}")
print()
base = total.get(BASE)
for s, b in total.items():
    ratio = "" if s == BASE or not base else f"  ({b / base:.0f}x)"
    print(f"  {s:{W}} total {b / 1e6:>9.2f} MB{ratio}")
