#!/usr/bin/env python3
"""Start-up time of several giong binaries, interleaved.

    startup.py [--rounds 9] [--runs 100] NAME=PATH [NAME=PATH...]

Each round runs every binary, in turn, `runs` times for each of
`--version`, `help` and `explain GIONG-E5006` (output to /dev/null, spawned
with posix_spawn and timed from spawn to exit), and records the median of
the round (robust to other jobs on a shared machine). Prints, per binary and
command, the median of the round medians with the minimum and maximum, in
milliseconds, then the raw medians as TSV when --raw is given.
"""
import os, sys, time, statistics, argparse

CMDS = [["--version"], ["help"], ["explain", "GIONG-E5006"]]

def once(path, args, devnull):
    fa = [(os.POSIX_SPAWN_DUP2, devnull, 1), (os.POSIX_SPAWN_DUP2, devnull, 2)]
    t0 = time.perf_counter_ns()
    pid = os.posix_spawn(path, [path] + args, os.environ, file_actions=fa)
    _, status = os.waitpid(pid, 0)
    t1 = time.perf_counter_ns()
    assert os.waitstatus_to_exitcode(status) == 0, (path, args, status)
    return (t1 - t0) / 1e6

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rounds", type=int, default=9)
    ap.add_argument("--runs", type=int, default=100)
    ap.add_argument("--raw", action="store_true")
    ap.add_argument("bins", nargs="+")
    a = ap.parse_args()
    bins = [b.split("=", 1) for b in a.bins]
    devnull = os.open(os.devnull, os.O_WRONLY)
    means = {(n, " ".join(c)): [] for n, _ in bins for c in CMDS}
    for r in range(a.rounds):
        order = bins if r % 2 == 0 else bins[::-1]
        for name, path in order:
            for c in CMDS:
                once(path, c, devnull)  # warm the page cache
                xs = [once(path, c, devnull) for _ in range(a.runs)]
                means[(name, " ".join(c))].append(statistics.median(xs))
    print(f"rounds={a.rounds} runs/round={a.runs} (ms: median of round medians [min-max])")
    for (name, cmd), xs in means.items():
        print(f"{name:14s} {cmd:22s} {statistics.median(xs):6.3f} [{min(xs):.3f}-{max(xs):.3f}]")
    if a.raw:
        for (name, cmd), xs in means.items():
            print("\t".join([name, cmd] + [f"{x:.4f}" for x in xs]))

main()
