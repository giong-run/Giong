#!/usr/bin/env python3
"""Instructions of a QUIC handshake, by who runs them: the engine, or rustls
and the cryptography below it, for each end apart.

    (cd bench/quic && cargo build --release --bin handshake)
    bench/quic-handshake.py --server native --client native --kind full --pq 1

Runs bench/quic/src/bin/handshake.rs under callgrind, once for each end, and
sorts what every function used by its source file. What belongs to nobody (the
allocator, memcpy, the standard library) goes to whoever called it, in
proportion to what each caller's calls cost. `--top 25` lists the engine's
functions, `--callers malloc` who calls one. The rest of the arguments go to
the binary.
"""
import argparse
import collections
import os
import re
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
TARGET = os.environ.get("CARGO_TARGET_DIR", os.path.join(HERE, "quic", "target"))


def owner(path, name):
    """Who a line of code belongs to, by its file, else by its symbol."""
    if "/giong-quic/src/pq" in path:
        return "pq"
    if "/giong-quic/src/" in path:
        return "engine"
    if "/quinn-proto-" in path:
        return "engine"
    if "/ring-" in path or "crypto/" in path and ".cargo" in path:
        return "ring"
    if "/rustls-" in path:
        return "rustls"
    if "/handshake.rs" in path:
        return "bench"
    for prefix, who in (
        ("giong_quic::native", "engine"),
        ("quinn_proto", "engine"),
        ("<quinn_proto", "engine"),
        ("<giong_quic", "engine"),
        ("ring_core", "ring"),
        ("ring::", "ring"),
        ("<ring::", "ring"),
        ("rustls", "rustls"),
        ("<rustls", "rustls"),
        ("webpki", "rustls"),
        ("<webpki", "rustls"),
        ("handshake::pq", "pq"),
        ("<handshake::pq", "pq"),
        ("handshake::", "bench"),
        ("<handshake::", "bench"),
    ):
        if name.startswith(prefix):
            return who
    return None


def read(path):
    """Self cost of each (function, owner), and the cost of the calls into
    each function, by caller."""
    names = {}
    files = {}

    def look(table, text):
        m = re.match(r"\((\d+)\)(?: (.*))?$", text)
        if not m:
            return text
        if m[2] is not None:
            table[m[1]] = m[2]
        return table.get(m[1], "")

    own = collections.Counter()
    calls = collections.Counter()
    times = collections.Counter()
    fn = file = inline = callee = None
    pending = None
    for line in open(path, errors="replace"):
        line = line.rstrip("\n")
        if not line:
            continue
        key, eq, rest = line.partition("=")
        if eq and key in ("fl", "fi", "fe", "fn", "cfn", "cfi", "cfl", "ob", "cob", "calls"):
            if key == "fl":
                file = inline = look(files, rest)
            elif key in ("fi", "fe"):
                inline = look(files, rest)
            elif key == "fn":
                fn = look(names, rest)
                inline = file
            elif key == "cfn":
                callee = look(names, rest)
            elif key in ("cfi", "cfl"):
                look(files, rest)
            elif key == "calls":
                pending = int(rest.split()[0])
            continue
        if line[0] in "0123456789+-*":
            parts = line.split()
            cost = int(parts[1]) if len(parts) > 1 else 0
            if pending is not None:
                # A line owns the call; recursion is not a caller.
                if callee != fn:
                    calls[(callee, (fn, owner(inline or "", fn)))] += cost
                    times[(callee, fn)] += pending
                pending = None
            else:
                own[(fn, owner(inline or "", fn))] += cost
    return own, calls, times


def shares(own, calls):
    """What nobody owns, handed to the callers."""
    total = collections.Counter()
    by_fn = collections.Counter()
    into = collections.defaultdict(list)
    for (callee, caller), cost in calls.items():
        into[callee].append((caller, cost))
    # Of a function that is nobody's: whose are its callers?
    memo = {}

    def whose(fn, seen):
        if fn in memo:
            return memo[fn]
        out = collections.Counter()
        for (caller, who), cost in into.get(fn, []):
            if who:
                out[(caller, who)] += cost
            elif caller not in seen:
                sub = whose(caller, seen | {caller})
                all_ = sum(sub.values())
                for k, v in sub.items():
                    out[k] += cost * v / all_ if all_ else 0
        if len(seen) == 1:
            memo[fn] = out
        return out

    for (fn, who), cost in own.items():
        if who:
            total[who] += cost
            by_fn[(fn, who)] += cost
            continue
        out = whose(fn, frozenset([fn]))
        all_ = sum(out.values())
        if not all_:
            total["other"] += cost
            by_fn[(fn, "other")] += cost
            continue
        for (caller, w), v in out.items():
            total[w] += cost * v / all_
            by_fn[(caller, w)] += cost * v / all_
    return total, by_fn


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--n", type=int, default=20)
    p.add_argument("--top", type=int, default=0)
    p.add_argument("--of", default="engine", help="whose functions --top lists")
    p.add_argument("--callers", default="")
    p.add_argument("--ends", default="client,server")
    p.add_argument("--binary", default=os.path.join(TARGET, "release", "handshake"))
    p.add_argument("--keep", default="", help="directory for callgrind's files")
    args, rest = p.parse_known_args()
    keep = args.keep or os.path.join(TARGET, "callgrind")
    os.makedirs(keep, exist_ok=True)
    for end in args.ends.split(","):
        out = os.path.join(keep, "%s.%d.out" % (end, os.getpid()))
        run = subprocess.run(
            ["valgrind", "--tool=callgrind", "--collect-atstart=no",
             "--toggle-collect=*handshake::on_%s*" % end, "--callgrind-out-file=" + out,
             args.binary, "--n", str(args.n)] + rest,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        if run.returncode:
            sys.exit(run.stderr[-3000:])
        own, calls, times = read(out)
        total, by_fn = shares(own, calls)
        n = args.n
        whole = sum(own.values()) / n
        order = ["engine", "rustls", "pq", "ring", "bench", "other"]
        print("%s %s: instructions=%.0f " % (" ".join(rest), end, whole)
              + " ".join("%s=%.0f" % (k, total[k] / n) for k in order if total[k]))
        for (fn, who), c in by_fn.most_common() if args.top else []:
            if who == args.of:
                print("    %9.0f %s" % (c / n, fn[:150]))
                args_left = args.top
                args.top -= 1
                if args_left <= 1:
                    break
        if args.callers:
            for (callee, caller), c in times.most_common():
                if args.callers in callee:
                    print("    %7.1f calls of %s from %s" % (c / n, callee[:60], caller[:110]))
        if not args.keep:
            os.remove(out)


if __name__ == "__main__":
    main()
