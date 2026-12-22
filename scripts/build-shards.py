#!/usr/bin/env python3
"""Splits the release build of the test binaries into parts of about the same length, so
that CI's `build` jobs link them side by side (scripts/shared-build.sh, docs/WORKFLOW.md).

    python3 scripts/build-shards.py 2/4     the cargo commands of part 2 of 4, one a line
    python3 scripts/build-shards.py --list 4    what each part holds

Nearly all of that build is linking: each of about 185 test binaries goes through fat LTO
by itself, on one core. Which part links a binary changes nothing about it: every command
selects the whole workspace with all features, as `cargo test --workspace --all-features`
does, and narrows only the targets, so cargo resolves the same features and gives every
unit the same hash. (Narrowing the packages with `-p` would not: a dependency shared by
two of them could lose a feature that the other one asks for.)

`--test NAME` selects the integration tests of that name in every package, so a name is
what a part holds. The examples are built with `cargo build --examples`: that is how
`cargo test` builds them, while `cargo test --examples` makes test binaries of them.
"""
import argparse
import collections
import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

BASE = "--release --workspace --all-features"
# What linking one test binary of a package costs beside one of the runtime's own.
# A package that is not here counts 2.
WEIGHT = {"giong": 1, "giong-flate": 1, "giong-json": 1, "giong-proto": 1}


def units(metadata):
    """{(kind, name): weight}: the libraries, the binaries and the examples as one unit
    each, and one per name of an integration test."""
    out = collections.Counter()
    for p in metadata["packages"]:
        w = WEIGHT.get(p["name"], 2)
        for t in p["targets"]:
            kind = t["kind"][0]
            if kind == "test":
                out["test", t["name"]] += w
            elif kind == "example":
                out["examples", ""] += w
            elif kind == "bin" and t["test"]:
                out["bins", ""] += w
            elif kind in ("lib", "proc-macro") and t["test"]:
                out["lib", ""] += w
    return dict(out)


def split(weights, n):
    """n lists of units, the heaviest first into the lightest part. The libraries, the
    binaries and the examples go into the first: its build has every library in it, which
    the doc tests link against (scripts/shared-build.sh)."""
    first = [u for u in weights if u[0] != "test"]
    parts = [first] + [[] for _ in range(n - 1)]
    load = [sum(weights[u] for u in first)] + [0] * (n - 1)
    for u in sorted((u for u in weights if u[0] == "test"), key=lambda u: (-weights[u], u)):
        i = load.index(min(load))
        parts[i].append(u)
        load[i] += weights[u]
    return parts


def commands(part):
    kinds = {k for k, _ in part}
    flags = [f"--{k}" for k in ("lib", "bins") if k in kinds]
    flags += [f"--test {name}" for k, name in sorted(part) if k == "test"]
    out = []
    if flags:
        out.append(f"cargo test {BASE} --no-run {' '.join(flags)}")
    if "examples" in kinds:
        out.append(f"cargo build {BASE} --examples")
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("part", nargs="?", help="i/n")
    ap.add_argument("--list", type=int, metavar="N")
    args = ap.parse_args()
    got = subprocess.run(["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=ROOT,
                         text=True, stdout=subprocess.PIPE, check=True)
    weights = units(json.loads(got.stdout))
    if args.list:
        for i, part in enumerate(split(weights, args.list), 1):
            print(f"{i}/{args.list}: weight {sum(weights[u] for u in part)}: "
                  + " ".join(name or kind for kind, name in part))
        return 0
    try:
        i, n = map(int, (args.part or "").split("/"))
        if not 1 <= i <= n:
            raise ValueError
    except ValueError:
        ap.error("name a part as i/n, 1/4 to 4/4 say")
    print("\n".join(commands(split(weights, n)[i - 1])))
    return 0


if __name__ == "__main__":
    sys.exit(main())
