#!/usr/bin/env python3
"""Critical path of a `cargo build --timings` report.

Reads UNIT_DATA from cargo-timing.html. A unit starts when the last of the
units it waits for has finished (or produced its metadata, for pipelined
crates): `unblocked_units` and `unblocked_rmeta_units` name who released whom.
Walking back from the unit that ends last, each step picks the releasing unit
whose release time is latest: that chain is the critical path.

Usage: critical_path.py cargo-timing.html|units.json [--top N] [--json]
"""
import json
import re
import sys


def load(path):
    text = open(path, encoding="utf-8").read()
    if path.endswith(".json"):  # UNIT_DATA saved on its own
        return json.loads(text)
    m = re.search(r"^const UNIT_DATA = (\[.*?^\]);", text, re.S | re.M)
    return json.loads(m.group(1))


def label(u):
    t = u["target"].strip()
    name = u["name"]
    return f"{name} ({t})" if t else name


def analyse(units):
    by_i = {u["i"]: u for u in units}
    for u in units:
        u["end"] = u["start"] + u["duration"]
        u["rmeta_end"] = u["end"]
        for name, sec in u.get("sections") or []:
            if name == "frontend":
                u["rmeta_end"] = u["start"] + sec["end"]
    # who released whom, and at what time
    released_by = {}
    for u in units:
        for j in u.get("unblocked_units", []):
            released_by.setdefault(j, []).append((u["end"], u["i"], "end"))
        for j in u.get("unblocked_rmeta_units", []):
            released_by.setdefault(j, []).append((u["rmeta_end"], u["i"], "rmeta"))
    last = max(units, key=lambda u: u["end"])
    chain = [(last, None)]
    cur = last
    while cur["i"] in released_by:
        t, j, kind = max(released_by[cur["i"]])
        cur = by_i[j]
        chain.append((cur, kind))
    chain.reverse()
    return last["end"], chain


def main():
    path = sys.argv[1]
    top = 12
    if "--top" in sys.argv:
        top = int(sys.argv[sys.argv.index("--top") + 1])
    units = load(path)
    total, chain = analyse(units)
    print(f"units: {len(units)}  wall: {total:.2f} s  "
          f"crates: {len({u['name'] for u in units})}")
    print("critical path (start .. end, held for):")
    for u, kind in chain:
        print(f"  {u['start']:6.2f} .. {u['end']:6.2f}  {u['duration']:5.2f} s"
              f"  {label(u)}" + (f"   [next starts at its {kind}]" if kind else ""))
    print(f"longest units (top {top}):")
    for u in sorted(units, key=lambda u: -u["duration"])[:top]:
        print(f"  {u['duration']:5.2f} s  {label(u)}  "
              f"[{u['start']:.2f} .. {u['end']:.2f}]")
    if "--json" in sys.argv:
        json.dump([{"unit": label(u), "start": u["start"], "end": u["end"]}
                   for u, _ in chain], sys.stdout)


if __name__ == "__main__":
    main()
