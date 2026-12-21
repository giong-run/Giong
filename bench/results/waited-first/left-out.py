#!/usr/bin/env python3
"""left-out.py <name>=<trace> ...: connections that go without an answer for long.

For each trace of trace.c: the time from one answer of a connection to its
next (its cycle), and the cycles of three times the median and more. One that
holds a silence of over half its length is the machine's (the server did not
run); the others are connections left out while the server answered the rest:
how many, how long, and how many of the event loop's turns (kernel visits
that submitted something) went by.
"""
import statistics
import sys


def quantile(sorted_values, p):
    return sorted_values[min(len(sorted_values) - 1, int(len(sorted_values) * p))]


for arg in sys.argv[1:]:
    name, path = arg.split("=", 1)
    events = []
    for line in open(path):
        t, fd, submitted, _, _, _ = line.split()
        events.append((int(t), int(fd), int(submitted)))
    events = events[len(events) // 6:]  # past the warm-up
    last = {}
    turns = 0
    spans = []
    for i, (t, fd, submitted) in enumerate(events):
        if fd < 0:
            turns += submitted > 0
            continue
        if fd in last:
            before, turn, at = last[fd]
            spans.append((t - before, turns - turn, at, i))
        last[fd] = (t, turns, i)
    cycles = sorted(span[0] for span in spans)
    median = quantile(cycles, .5)
    long_cycles = [span for span in spans if span[0] >= 3 * median]
    stalls = 0
    left_out = []
    for length, spanned, start, end in long_cycles:
        silence = max(events[j + 1][0] - events[j][0] for j in range(start, end))
        if silence * 2 > length:
            stalls += 1
        else:
            left_out.append((length, spanned))
    print(f"{name}: {len(cycles)} cycles, p50 {quantile(cycles, .5) // 1000} us, "
          f"p99 {quantile(cycles, .99) // 1000}, p99.9 {quantile(cycles, .999) // 1000}, "
          f"longest {cycles[-1] // 1000}")
    print(f"  cycles of three medians and more: {len(long_cycles)}, of them {stalls} with the server silent "
          f"for over half of it")
    if left_out:
        lengths = sorted(length for length, _ in left_out)
        print(f"  left out while others were answered: {len(left_out)} "
              f"({100 * len(left_out) / len(cycles):.2f}% of cycles), "
              f"median {statistics.median(lengths) // 1000:.0f} us, longest {lengths[-1] // 1000} us, "
              f"median {statistics.median(s for _, s in left_out):.0f} turns")
    else:
        print("  left out while others were answered: 0")
