#!/usr/bin/env python3
"""Wall clock and CPU per connection of bench/instr's conn-churn case, two
builds interleaved, outside valgrind.

    python3 wall.py BASE_BINARY CHANGE_BINARY [ROUNDS] [CONNECTIONS] > wall.txt

Each run is pinned to one core (taskset -c 2) and makes CONNECTIONS
connections after 500 of warm-up. CPU is the child's user + system time from
getrusage, which the kernel samples in ticks: read it as a rough figure.
Loopback connections leave TIME_WAIT sockets; Linux reuses them on loopback
(net.ipv4.tcp_tw_reuse = 2, the default), so the rounds do not run out of
ports.
"""

import os
import resource
import statistics
import subprocess
import sys
import time

base, change = sys.argv[1], sys.argv[2]
rounds = int(sys.argv[3]) if len(sys.argv) > 3 else 7
conns = int(sys.argv[4]) if len(sys.argv) > 4 else 20000


def run(binary, driver):
    env = {**os.environ, "GIONG_DRIVER": driver}
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.perf_counter()
    subprocess.run(["taskset", "-c", "2", binary, "run", "conn-churn", str(conns), "500"],
                   env=env, check=True, stdout=subprocess.DEVNULL)
    wall = time.perf_counter() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    user = after.ru_utime - before.ru_utime
    system = after.ru_stime - before.ru_stime
    # Per connection, in nanoseconds (the 500 warm-up connections included
    # in the time, so the figures slightly overstate; the same for both).
    n = conns + 500
    return wall / n * 1e9, (user + system) / n * 1e9, user / n * 1e9, system / n * 1e9


print("kind,driver,round,build,wall_ns,cpu_ns,user_ns,sys_ns")
rows = {}
for driver in ("epoll", "io_uring"):
    for r in range(rounds):
        for name, binary in (("base", base), ("change", change)) if r % 2 == 0 else (
                ("change", change), ("base", base)):
            res = run(binary, driver)
            rows.setdefault((driver, name), []).append(res)
            print("raw," + ",".join([driver, str(r), name] + [f"{x:.1f}" for x in res]), flush=True)
for (driver, name), res in sorted(rows.items()):
    med = [statistics.median(col) for col in zip(*res)]
    print("median," + ",".join([driver, "-", name] + [f"{x:.1f}" for x in med]))
