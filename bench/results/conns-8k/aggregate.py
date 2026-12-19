#!/usr/bin/env python3
"""aggregate.py <dir> [<dir>...]: pools the rounds trace.sh wrote (<variant>-r<N>.json)
per variant and prints, for each directory:

* one line per round: how much of the server's CPU other processes took, the host's steal
  time, and the latency the server is responsible for, over all requests and over the
  requests of quiet busy periods (trace.py says what those are);
* the calm rounds pooled (other processes took under CALM of the server's CPU): the same
  quantiles, and what one request costs when it comes alone to a sleeping server.
"""
import collections, glob, json, os, re, sys

CALM = 0.02


def q(c, p):
    n = sum(c.values())
    if not n:
        return 0
    rank, seen = p * n, 0
    for k in sorted(c):
        seen += c[k]
        if seen > rank:
            return k
    return max(c)


def ints(d):
    return collections.Counter({int(k): v for k, v in d.items()})


for d in sys.argv[1:]:
    rounds = collections.defaultdict(list)
    for f in sorted(glob.glob(os.path.join(d, "*-r*.json"))):
        m = re.match(r"(.+)-r(\d+)\.json$", os.path.basename(f))
        if m and not f.endswith(".loadgen.json"):
            r = json.load(open(f))
            r["round"] = int(m.group(2))
            lg = f[:-5] + ".loadgen.json"
            r["loadgen"] = json.load(open(lg))["latency"] if os.path.exists(lg) else {}
            rounds[m.group(1)].append(r)
    print(f"## {d}\n")
    print("Every round. `others`: the share of the server's CPU that other processes took; `steal`: what the host took "
          "(ms in the window); `load generator`: the p99 and p99.9 the load generator reported for the whole run; "
          "`server`: arrive to answer, all requests; `quiet`: the requests of busy periods with no other process and no "
          "silence on the server's CPU.\n")
    print("| round | variant | others | steal ms | load generator p99 / p99.9 | server p50 / p99 / p99.9 | quiet share | quiet p50 / p99 / p99.9 |")
    print("|---:|---|---:|---:|---|---|---:|---|")
    for rnd in sorted({r["round"] for rs in rounds.values() for r in rs}):
        for v, rs in rounds.items():
            for r in rs:
                if r["round"] != rnd:
                    continue
                a, qu, lg = ints(r["all"]), ints(r["quiet"]), r["loadgen"]
                print(f"| {rnd} | {v} | {100 * r['cpu'].get('others', 0):.2f}% | {r['steal_ms']} | "
                      f"{lg.get('p99_us', 0):.0f} / {lg.get('p999_us', 0):.0f} | {q(a, .5)} / {q(a, .99)} / {q(a, .999)} | "
                      f"{100 * sum(qu.values()) / r['requests']:.1f}% | {q(qu, .5)} / {q(qu, .99)} / {q(qu, .999)} |")
    print(f"\nCalm rounds pooled (others under {100 * CALM:.0f}%), microseconds. `stalled`: the requests of periods in which "
          "the server's CPU fell silent for over 100 us (the host), `neighbour`: of periods in which another process ran there.\n")
    print("| variant | calm rounds | requests | server p50 / p99 / p99.9 (per round p99, min to max) | quiet share | "
          "quiet p50 / p90 / p99 / p99.9 / p99.99 (per round p99.9, min to max) | quiet over 100 us | stalled: share, p99 | "
          "neighbour: share, p99 | us of CPU per request in backlogs of 8+ |")
    print("|---|---:|---:|---|---:|---|---:|---|---|---:|")
    calm = {v: [r for r in rs if r["cpu"].get("others", 0) < CALM] for v, rs in rounds.items()}
    for v, rs in calm.items():
        if not rs:
            print(f"| {v} | 0 of {len(rounds[v])} | | | | | | | | |")
            continue
        pool = {k: collections.Counter() for k in ("all", "quiet", "stall", "neighbour")}
        for r in rs:
            for k in pool:
                pool[k].update(ints(r[k]))
        n = sum(pool["all"].values())
        share = lambda k: 100 * sum(pool[k].values()) / n
        p99s = [q(ints(r["all"]), .99) for r in rs]
        q999 = [q(ints(r["quiet"]), .999) for r in rs]
        over = 100 * sum(c for us, c in pool["quiet"].items() if us > 100) / sum(pool["quiet"].values())
        bl = sum(r["backlog"]["server_us"] for r in rs) / max(1, sum(r["backlog"]["requests"] for r in rs))
        a, qu = pool["all"], pool["quiet"]
        print(f"| {v} | {len(rs)} of {len(rounds[v])} | {n} | {q(a, .5)} / {q(a, .99)} / {q(a, .999)} ({min(p99s)} to {max(p99s)}) | "
              f"{share('quiet'):.2f}% | {q(qu, .5)} / {q(qu, .9)} / {q(qu, .99)} / {q(qu, .999)} / {q(qu, .9999)} "
              f"({min(q999)} to {max(q999)}) | {over:.3f}% | {share('stall'):.2f}%, {q(pool['stall'], .99)} | "
              f"{share('neighbour'):.2f}%, {q(pool['neighbour'], .99)} | {bl:.1f} |")
    if any(r.get("alone", {}).get("n") for rs in calm.values() for r in rs):
        print("\nOne request that came alone to a sleeping server, calm rounds: mean microseconds from its arrival until the "
              "server's thread ran, from there to the answer, and from the answer until the thread slept "
              "(per round, min to max).\n")
        print("| variant | such requests | wake-up | to the answer | then until asleep | on the CPU |")
        print("|---|---:|---:|---:|---:|---:|")
        for v, rs in calm.items():
            al = [r["alone"] for r in rs if r.get("alone", {}).get("n")]
            if not al:
                continue
            k = sum(r["n"] for r in al)
            cells = []
            for f in ("wake_us", "answer_us", "sleep_us"):
                per = [r[f] / r["n"] for r in al]
                cells.append(f"{sum(r[f] for r in al) / k:.2f} ({min(per):.2f} to {max(per):.2f})")
            cpu = [(r["answer_us"] + r["sleep_us"]) / r["n"] for r in al]
            print(f"| {v} | {k} | " + " | ".join(cells) + f" | {sum(r['answer_us'] + r['sleep_us'] for r in al) / k:.2f} "
                  f"({min(cpu):.2f} to {max(cpu):.2f}) |")
    print()
