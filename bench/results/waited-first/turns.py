#!/usr/bin/env python3
"""turns.py <trace of main> <trace of the change>: what trace.c recorded, by turn.

A turn is the answers sent between two visits of the kernel. For each
connection, the time from one of its answers to the next (its cycle), the
turns in between and its place among the turn's answers; then, for the
connections that were not served in the turn after their answer: the place
they had and the place they get.
"""
import collections
import sys


def q(values, p):
    return values[min(len(values) - 1, int(len(values) * p))]


for name, path in (("main", sys.argv[1]), ("after", sys.argv[2])):
    kinds, rows, last, turn = [], [], {}, []
    for line in open(path):
        t, fd, submitted, _min, _flags, _ret = line.split()
        t, fd = int(t), int(fd)
        if fd >= 0:
            turn.append((t, fd))
            continue
        if not turn:
            continue
        # A turn that submitted its receives: single-shot ones.
        kind = "single" if int(submitted) >= len(turn) // 2 else "multi"
        index = len(kinds)
        kinds.append(kind)
        for place, (sent, conn) in enumerate(turn):
            if conn in last:
                before, turn_before, place_before = last[conn]
                rows.append(((sent - before) / 1000, index - turn_before, place_before, place, kind, kinds[turn_before]))
            last[conn] = (sent, index, place)
        turn = []
    rows = rows[len(rows) // 8:]
    print(name, "turns", dict(collections.Counter(kinds)))
    single = [r for r in rows if (r[5], r[4]) == ("single", "single")]
    cycles = sorted(r[0] for r in single)
    missed = [r for r in single if r[1] == 2]
    print(
        "  single: n %d p50 %d p90 %d p99 %d (p99/p50 %.2f); skipped one turn %.2f%%: old pos p50 %d, "
        "new pos p10 %d p50 %d p90 %d; their cycle p50 %d us"
        % (
            len(single), q(cycles, 0.5), q(cycles, 0.9), q(cycles, 0.99), q(cycles, 0.99) / q(cycles, 0.5),
            100 * len(missed) / len(single), q(sorted(r[2] for r in missed), 0.5),
            q(sorted(r[3] for r in missed), 0.1), q(sorted(r[3] for r in missed), 0.5),
            q(sorted(r[3] for r in missed), 0.9), q(sorted(r[0] for r in missed), 0.5),
        )
    )
    every = sorted(r[0] for r in rows)
    print("  all cycles p50 %d p99 %d" % (q(every, 0.5), q(every, 0.99)))
