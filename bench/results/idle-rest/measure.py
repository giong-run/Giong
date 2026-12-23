#!/usr/bin/env python3
"""What an idle keep-alive connection of bench/giong-web costs.

    measure.py memory CONNS ROUNDS SERVER...           memory per idle connection
    measure.py wake CONNS PERIOD_MS SECS ROUNDS SERVER...
                                                       a request after a pause
    measure.py burst CONNS ROUNDS SERVER...            taking and parking connections

SERVER is NAME=DRIVER:BINARY, with a bench-giong-web binary and `uring` or
`epoll`. The order rotates from round to round; naming one binary twice shows
what the machine alone makes of it. Prints CSV, then the medians as comments.
`memory` reads /proc/slabinfo, so it needs root and a machine with nothing
else going on. HOLD names the bench/hold binary, WAKE the compiled wake.c.
PROTOCOL=h2 speaks HTTP/2; SETTLE is how many seconds the connections of
`memory` and `burst` are held before the second look (default 4).
"""

import os
import resource
import statistics
import subprocess
import sys
import time

PORT = 3011
HOLD = os.environ.get("HOLD", "bench/hold/target/release/bench-hold")
WAKE = os.environ.get("WAKE", "./wake")
H2 = os.environ.get("PROTOCOL") == "h2"
SETTLE = float(os.environ.get("SETTLE", "4"))


def rotated(names, by):
    by %= len(names)
    return names[by:] + names[:by]


class Server:
    """One worker on `cpus`, answering."""

    def __init__(self, variant, cpus):
        binary, driver = variant
        env = dict(os.environ, GIONG_WORKERS="1", GIONG_DRIVER=driver)
        quiet = {"stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
        for _ in range(20):
            self.child = subprocess.Popen(["taskset", "-c", cpus, binary], env=env, **quiet)
            time.sleep(0.7)
            answers = ["curl", "-sf", f"http://127.0.0.1:{PORT}/json"]
            if self.child.poll() is None and subprocess.run(answers, **quiet).returncode == 0:
                return
            self.stop()
        sys.exit("the server does not answer")

    def stop(self):
        self.child.kill()
        self.child.wait()
        time.sleep(1)

    def cpu_us(self):
        tasks = f"/proc/{self.child.pid}/task"
        ns = (open(f"{tasks}/{t}/schedstat").read().split()[0] for t in os.listdir(tasks))
        return sum(map(int, ns)) / 1000

    def resident(self):
        for line in open(f"/proc/{self.child.pid}/status"):
            if line.startswith("VmRSS"):
                return int(line.split()[1]) * 1024


def hold(conns):
    """Opens the connections, one `GET /json` each, and keeps them."""
    mode = "h2-idle" if H2 else "idle"
    args = ["taskset", "-c", "2-3", HOLD, f"127.0.0.1:{PORT}", str(conns), mode, "/json"]
    child = subprocess.Popen(args, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    for line in child.stdout:
        if "ready" in line:
            return child
    sys.exit("bench-hold failed")


def slabs():
    """Bytes of the objects in use in each of the kernel's slab caches. Pages
    that only hold free objects are given back first: `active_objs` counts
    those a CPU keeps at hand as in use."""
    for name in WAITS:
        try:
            with open(f"/sys/kernel/slab/{name}/shrink", "w") as f:
                f.write("1")
        except FileNotFoundError:
            pass  # merged into another cache
    found = {}
    for line in open("/proc/slabinfo"):
        f = line.split()
        if f[0] not in ("slabinfo", "#"):
            found[f[0]] = int(f[1]) * int(f[3])
    return found


# What a connection waits with. (Their sockets are the same for all.)
WAITS = ["io_kiocb", "kmalloc-512", "kmalloc-96", "eventpoll_epi", "anon_vma_chain"]


def memory(variant, conns):
    server = Server(variant, "0-1")
    warm = ["taskset", "-c", "2-3", "wrk", "-t1", "-c8", "-d2s", f"http://127.0.0.1:{PORT}/users"]
    subprocess.run(warm, stdout=subprocess.DEVNULL, check=True)
    time.sleep(1.5)
    resident, before = server.resident(), slabs()
    held = hold(conns)
    time.sleep(SETTLE)
    row = [(server.resident() - resident) / conns]
    after = slabs()
    row += [(after.get(name, 0) - before.get(name, 0)) / conns for name in WAITS]
    held.kill()
    held.wait()
    server.stop()
    # epoll's two caches also hold other things; io_uring does not use them,
    # nor epoll the other three.
    return row[:1] + [sum(row[4:] if variant[1] == "epoll" else row[1:4])] + row[1:]


def wake(variant, conns, period, secs):
    server = Server(variant, "1")
    args = ["taskset", "-c", "2-3", WAKE, str(PORT), str(conns), str(period), str(secs)]
    args += ["h2"] * H2
    client = subprocess.Popen(args, stdout=subprocess.PIPE, text=True)
    client.stdout.readline()
    time.sleep(2 * period / 1000)
    cpu, start = server.cpu_us(), time.time()
    time.sleep(secs - 2 * period / 1000 - 0.3)
    requests = conns * 1000 / period * (time.time() - start)
    cpu = (server.cpu_us() - cpu) / requests
    _, late, *latency = map(float, client.stdout.readline().split())
    client.wait()
    server.stop()
    return [cpu, *latency, late]


def burst(variant, conns):
    server = Server(variant, "1")
    time.sleep(1.5)
    cpu = [server.cpu_us()]
    held = hold(conns)
    time.sleep(SETTLE)
    cpu.append(server.cpu_us())
    held.kill()
    held.wait()
    time.sleep(3)
    cpu.append(server.cpu_us())
    server.stop()
    return [(b - a) / conns for a, b in zip(cpu, cpu[1:])]


MODES = {
    "memory": (memory, 2, ["resident_b", "kernel_wait_b", *WAITS]),
    "wake": (wake, 4, ["cpu_us_per_request", "p50_us", "p90_us", "p99_us", "late"]),
    "burst": (burst, 2, ["open_and_park_cpu_us", "close_cpu_us"]),
}


def main():
    if len(sys.argv) < 2 or sys.argv[1] not in MODES:
        sys.exit(__doc__)
    run, wanted, columns = MODES[sys.argv[1]]
    numbers, servers = sys.argv[2 : 2 + wanted], sys.argv[2 + wanted :]
    if not servers or not all(n.isdigit() for n in numbers):
        sys.exit(__doc__)
    numbers = list(map(int, numbers))
    *numbers, rounds = numbers
    limit = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
    resource.setrlimit(resource.RLIMIT_NOFILE, (limit, limit))
    named = {}
    for server in servers:
        name, _, variant = server.partition("=")
        driver, _, binary = variant.partition(":")
        named[name] = (binary, driver)
    rows = {name: [] for name in named}
    print(",".join(["variant", "round", "conns", *columns]))
    for r in range(rounds):
        for name in rotated(list(named), r):
            row = run(named[name], *numbers)
            rows[name].append(row)
            print(",".join([name, str(r), str(numbers[0]), *(f"{x:.2f}" for x in row)]), flush=True)
    for name, all_rows in rows.items():
        medians = (statistics.median(column) for column in zip(*all_rows))
        shown = ", ".join(f"{c} {x:.1f}" for c, x in zip(columns, medians))
        print(f"# median {name}: {shown}", flush=True)


if __name__ == "__main__":
    main()
