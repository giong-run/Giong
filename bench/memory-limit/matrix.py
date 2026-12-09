#!/usr/bin/env python3
"""Attacks on a giong-http server in a memory-limited cgroup, with and without
`Builder::memory_limit(0)`: does the process survive, and what do well-behaved
clients get meanwhile? Driven by bench/memory-limit.sh, which says how to run it.

For each limit (MiB), driver and mode (off / on) and attack:
  1. a fresh cgroup v1 child with memory.limit_in_bytes = limit, and a fresh
     bench/giong-http server in it (2 workers on CPUs 0-1);
  2. solo: wrk on /json for SOLO seconds, alone;
  3. the attack starts (this process, asyncio, on CPUs 2-3), runs RAMP s, then
     wrk measures again for MEASURE s while it goes on;
  4. alive or not, OOM kills (memory.oom_control), peak use
     (memory.max_usage_in_bytes), the stage lines and cuts on stderr.

Good = 2xx answers per second. wrk opens its connections when it starts, so a
server that refuses new connections at that moment is charged for it.
"""

import asyncio
import json
import os
import re
import resource
import signal
import subprocess
import sys
import time

PORT = 3009
HOST = "127.0.0.1"
SOLO = float(os.environ.get("SOLO", "4"))
RAMP = float(os.environ.get("RAMP", "3"))
MEASURE = float(os.environ.get("MEASURE", "6"))


def own_memcg():
    for line in open("/proc/self/cgroup"):
        _, ctrl, path = line.strip().split(":", 2)
        if "memory" in ctrl.split(","):
            return "/sys/fs/cgroup/memory" + path
    sys.exit("no cgroup v1 memory controller")


def cg_read(cg, name):
    try:
        return open(os.path.join(cg, name)).read()
    except OSError:
        return ""


def oom_kills(cg):
    m = re.search(r"oom_kill (\d+)", cg_read(cg, "memory.oom_control"))
    return int(m.group(1)) if m else 0


# ---------------------------------------------------------------- attacks

async def drip(writer, stop, every=1.0):
    try:
        while not stop.is_set():
            await asyncio.sleep(every)
            writer.write(b"x")
            await writer.drain()
    except (ConnectionError, OSError):
        pass


async def reader_sink(reader):
    try:
        while await reader.read(65536):
            pass
    except (ConnectionError, OSError):
        pass


async def opened(gate):
    async with gate:
        return await asyncio.wait_for(asyncio.open_connection(HOST, PORT), 5)


async def hold(first, stop, gate, every=1.0, h2=None):
    """One connection: send `first`, then drip a byte a second."""
    try:
        reader, writer = await opened(gate)
    except (OSError, asyncio.TimeoutError):
        return
    sink = asyncio.ensure_future(reader_sink(reader))
    try:
        writer.write(first)
        await writer.drain()
        await drip(writer, stop, every)
    except (ConnectionError, OSError):
        pass
    finally:
        sink.cancel()
        writer.close()


def slow_upload(n):
    head = b"POST /json HTTP/1.1\r\nhost: t\r\ncontent-length: 1000000\r\n\r\n"
    return lambda stop, gate: [hold(head + b"x" * 65536, stop, gate) for _ in range(n)]


def slow_head(n):
    first = b"GET /json HTTP/1.1\r\nhost: t\r\nx-pad: " + b"a" * 32000
    return lambda stop, gate: [hold(first, stop, gate) for _ in range(n)]


def h2_frame(kind, flags, stream, payload):
    return (len(payload).to_bytes(3, "big") + bytes([kind, flags])
            + stream.to_bytes(4, "big") + payload)


def h2_flood(n, streams=100):
    # POST / with :authority t, HPACK without the dynamic table.
    headers = bytes([0x83, 0x86, 0x84, 0x01, 0x01]) + b"t"
    first = bytearray(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n" + h2_frame(4, 0, 0, b""))
    for i in range(streams):
        sid = 2 * i + 1
        first += h2_frame(1, 0x4, sid, headers)
        for size in (16384, 16384, 16384, 16383):
            first += h2_frame(0, 0, sid, b"x" * size)
    first = bytes(first)
    # A PING a second keeps the connection from idling out.
    return lambda stop, gate: [hold(first, stop, gate) for _ in range(n)]


async def keep_alive_one(stop, gate):
    try:
        reader, writer = await opened(gate)
    except (OSError, asyncio.TimeoutError):
        return
    try:
        writer.write(b"GET /json HTTP/1.1\r\nhost: t\r\n\r\n")
        await writer.drain()
        await asyncio.wait_for(reader.read(4096), 10)
        while not stop.is_set():
            await asyncio.sleep(0.5)
    except (ConnectionError, OSError, asyncio.TimeoutError):
        pass
    finally:
        writer.close()


def conn_flood(n):
    return lambda stop, gate: [keep_alive_one(stop, gate) for _ in range(n)]


async def alloc_loop(stop, gate, mb, ms, delay=0.0):
    await asyncio.sleep(delay)
    while not stop.is_set():
        try:
            reader, writer = await opened(gate)
        except (OSError, asyncio.TimeoutError):
            await asyncio.sleep(0.05)
            continue
        try:
            while not stop.is_set():
                writer.write(f"GET /hog-memory?mb={mb}&ms={ms} HTTP/1.1\r\nhost: t\r\n\r\n".encode())
                await writer.drain()
                got = await asyncio.wait_for(reader.read(65536), 30)
                if not got:
                    break
                if b" 503 " in got[:16]:
                    await asyncio.sleep(0.05)
        except (ConnectionError, OSError, asyncio.TimeoutError):
            pass
        finally:
            writer.close()


def alloc_burst(n, mb=8, ms=1000):
    """n requests at once, each taking mb MiB in its handler: all of it in the
    same instant, before any reading of memory can see it."""
    return lambda stop, gate: [alloc_loop(stop, gate, mb, ms) for _ in range(n)]


def alloc_ramp(n, mb=4, ms=1000, every=0.15):
    """One more client every `every` s, up to n, each sending requests that take
    mb MiB for ms: memory grows over seconds, as when load rises."""
    return lambda stop, gate: [alloc_loop(stop, gate, mb, ms, i * every) for i in range(n)]


def mixed(want):
    parts = [slow_upload(want * 16 // 3), slow_head(want * 32 // 3),
             alloc_ramp(12, mb=max(1, want // 24))]
    return lambda stop, gate: [c for p in parts for c in p(stop, gate)]


def attacks(limit_mb):
    """Each attack asks for about 1.5 times the limit."""
    want = limit_mb * 3 // 2  # MiB
    return {
        # 64 KiB of a 1 MB body each, then a byte a second.
        "slow-upload": slow_upload(want * 16),
        # 32 KB of a head each, then a byte a second.
        "slow-head": slow_head(want * 32),
        # 100 streams each with 64 KiB of body, against a 1 MiB budget per connection.
        "h2-flood": h2_flood(want),
        # Keep-alive connections, as many as the client's descriptors allow.
        "conn-flood": conn_flood(15000),
        # 24 clients, one more every 150 ms, each request taking want/24 MiB for 1 s.
        "alloc-ramp": alloc_ramp(24, mb=max(1, want // 24)),
        # The same 24 requests at once.
        "alloc-burst": alloc_burst(24, mb=max(1, want // 24)),
        # A third of the slow uploads and heads, and half of the ramp.
        "mixed": mixed(want),
    }


ATTACK_NAMES = ["slow-upload", "slow-head", "h2-flood", "conn-flood", "alloc-ramp", "alloc-burst",
                "mixed"]


# ---------------------------------------------------------------- runs

def wrk(seconds):
    ran = subprocess.run(
        ["taskset", "-c", "2,3", "wrk", "-t2", "-c32", f"-d{int(seconds)}s", "--timeout", "2s",
         f"http://{HOST}:{PORT}/json"],
        capture_output=True, text=True)
    out = ran.stdout
    reqs = int(m.group(1)) if (m := re.search(r"(\d+) requests in", out)) else 0
    non2xx = int(m.group(1)) if (m := re.search(r"Non-2xx or 3xx responses: (\d+)", out)) else 0
    errs = sum(int(x) for x in re.findall(r"(?:connect|read|write|timeout) (\d+)", out))
    got = {"good_rps": round((reqs - non2xx) / seconds), "non2xx": non2xx, "socket_errors": errs}
    if reqs == 0:
        got["wrk"] = (out + ran.stderr)[-300:]
    return got


def wait_port(proc, timeout=10):
    start = time.time()
    while time.time() - start < timeout:
        if proc.poll() is not None:
            return False
        try:
            import socket
            socket.create_connection((HOST, PORT), 0.2).close()
            return True
        except OSError:
            time.sleep(0.05)
    return False


async def attack_for(make, seconds):
    stop = asyncio.Event()
    gate = asyncio.Semaphore(256)
    tasks = [asyncio.ensure_future(c) for c in make(stop, gate)]
    await asyncio.sleep(seconds)
    return stop, tasks


def run_one(server, base, limit_mb, driver, mode, attack):
    cg = os.path.join(base, "giong-memory-limit")
    if os.path.isdir(cg):
        os.rmdir(cg)
    os.mkdir(cg)
    open(os.path.join(cg, "memory.limit_in_bytes"), "w").write(str(limit_mb << 20))
    env = dict(os.environ, GIONG_WORKERS="2", GIONG_DRIVER=driver)
    if mode == "on":
        env["GIONG_MEMORY_LIMIT"] = "0"
    log = open(f"/tmp/giong-ml-{os.getpid()}.log", "w+")
    proc = subprocess.Popen(
        ["sh", "-c", f'echo $$ > {cg}/cgroup.procs && exec taskset -c 0,1 "$0"', server],
        env=env, stdout=log, stderr=subprocess.STDOUT)
    row = {"limit_mib": limit_mb, "driver": driver, "mode": mode, "attack": attack}
    try:
        if not wait_port(proc):
            row["error"] = "server did not start"
            return row
        time.sleep(0.3)
        row["solo"] = wrk(SOLO)
        open(os.path.join(cg, "memory.max_usage_in_bytes"), "w").write("0")
        loop = asyncio.new_event_loop()
        stop, tasks = loop.run_until_complete(attack_for(attacks(limit_mb)[attack], RAMP))
        fut = loop.run_in_executor(None, wrk, MEASURE)
        row["under_attack"] = loop.run_until_complete(fut)
        stop.set()
        loop.run_until_complete(asyncio.sleep(0.2))
        for t in tasks:
            t.cancel()
        loop.run_until_complete(asyncio.gather(*tasks, return_exceptions=True))
        loop.close()
        row["alive"] = proc.poll() is None
        row["oom_kills"] = oom_kills(cg)
        row["peak_mib"] = round(int(cg_read(cg, "memory.max_usage_in_bytes") or 0) / (1 << 20), 1)
        row["failcnt"] = int(cg_read(cg, "memory.failcnt") or 0)
        if row["alive"]:
            time.sleep(1)
            row["after"] = wrk(2)
        row["ratio"] = round(row["under_attack"]["good_rps"] / max(row["solo"]["good_rps"], 1), 3)
    finally:
        if proc.poll() is None:
            proc.send_signal(signal.SIGKILL)
        proc.wait()
        log.seek(0)
        text = log.read()
        log.close()
        row["stages"] = re.findall(r'"stage":"([a-z-]+)"', text)[:40]
        row["cuts"] = text.count("GIONG-E0083 closed")
        for _ in range(50):
            try:
                os.rmdir(cg)
                break
            except OSError:
                time.sleep(0.1)
    return row


def main():
    server, out = sys.argv[1], sys.argv[2]
    limits = [int(x) for x in os.environ.get("LIMITS", "64 128 256").split()]
    drivers = os.environ.get("DRIVERS", "io_uring epoll").split()
    modes = os.environ.get("MODES", "off on").split()
    names = os.environ.get("ATTACKS", " ".join(ATTACK_NAMES)).split()
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    os.sched_setaffinity(0, {2, 3})
    base = own_memcg()
    rounds = int(os.environ.get("ROUNDS", "1"))
    with open(out, "a") as f:
      for rnd in range(rounds):
        for limit in limits:
            for driver in drivers:
                for attack in names:
                    for mode in modes:
                        row = run_one(server, base, limit, driver, mode, attack)
                        row["round"] = rnd + 1
                        row["at"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
                        print(json.dumps(row), flush=True)
                        f.write(json.dumps(row) + "\n")
                        f.flush()


if __name__ == "__main__":
    main()
