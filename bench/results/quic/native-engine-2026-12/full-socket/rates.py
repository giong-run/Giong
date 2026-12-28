#!/usr/bin/env python3
"""A server behind an interface that sends at another rate every 20 s (see README.md).

    sudo python3 rates.py PROGRAM ENGINE SEED MINUTES

PROGRAM, ENGINE and WORKERS are those of run.py. In each phase the interface
sends 5, 20, 50, 100 or 200 Mbit/s, there are 0, 1, 3 or 20 downloads for 15 s,
from the third second on a client that asks for 100 bytes again and again, and
for some phases three answers of 1 MB, one a second; SEED says which. Prints a
line for each phase, the server's memory now and then, and at the end what it
sent and declared lost.
"""
import os
import random
import re
import statistics
import subprocess
import sys
import tempfile
import time

from run import CLIENT, QUEUE, SERVER, Netlink, unshare

PHASE = 20


def phases(seed, minutes):
    r = random.Random(seed)
    for k in range(minutes * 60 // PHASE):
        yield k, r.choice([5, 20, 50, 100, 200]), r.choice([0, 1, 3, 20]), r.choice([0, 0, 3])


def clients(program, cert, plan, t0):
    while not (os.path.exists(cert) and os.path.getsize(cert)):
        time.sleep(0.05)
    out = tempfile.TemporaryFile("w+")

    def start(kind, secs):
        args = [program, "client", cert, SERVER + ":4433", kind, str(secs)]
        return subprocess.Popen(args, stdout=out, stderr=out)

    for k, rate, downloads, answers in plan:
        time.sleep(max(0, t0 + k * PHASE + 0.5 - time.time()))
        out.seek(0)
        out.truncate()
        running = [start("bulk", PHASE - 5) for _ in range(downloads)]
        time.sleep(2)
        running.append(start("small", PHASE - 8))
        for _ in range(answers):
            running.append(start("mid", PHASE - 6))
            time.sleep(1)
        end, hung = t0 + (k + 1) * PHASE - 0.3, 0
        for c in running:
            try:
                c.wait(max(0.01, end - time.time()))
            except subprocess.TimeoutExpired:
                hung += 1
                c.kill()
                c.wait()
        out.seek(0)
        text = out.read()

        def ms(what):
            return [float(m) for m in re.findall(what, text)]

        def one(f, times):
            return f"{f(times):.0f}" if times else "-"

        small, mid = ms(r"small ms=([\d.]+) ok=true"), ms(r"mid ms=([\d.]+) ok=true")
        connect = ms(r"connect_ms=([\d.]+)")
        got = sum(int(n) for n in re.findall(r"bulk bytes=(\d+)", text))
        print(
            f"phase={k} mbit={rate} downloads={downloads}",
            f"small_n={len(small)} small_ms={one(statistics.median, small)} small_max_ms={one(max, small)}",
            f"mb_n={len(mid)} mb_max_ms={one(max, mid)} connect_max_ms={one(max, connect)}",
            f"downloads_mbit={got * 8 / 1e6 / (PHASE - 5):.1f}",
            f"failed={text.count('ok=false')} hung={hung} panics={text.count('panicked')}",
            flush=True,
        )


def main():
    program, engine, seed, minutes = os.path.abspath(sys.argv[1]), *sys.argv[2:5]
    plan = list(phases(int(seed), int(minutes)))
    os.environ["GIONG_QUIC_ENGINE"] = engine
    cert = tempfile.mktemp(suffix=".pem")
    t0 = time.time() + 3
    (told, tell), (go, start) = os.pipe(), os.pipe()
    child = os.fork()
    if child == 0:
        unshare()
        os.write(tell, b"1")
        os.read(go, 1)
        nl = Netlink()
        nl.address("client", CLIENT)
        nl.up("lo")
        nl.up("client")
        os.write(tell, b"2")
        clients(program, cert, plan, t0)
        os._exit(0)
    unshare()
    os.read(told, 1)
    nl = Netlink()
    nl.veth("server", "client", child)
    nl.address("server", SERVER)
    nl.up("lo")
    nl.up("server")
    nl.tbf("server", plan[0][1] * 125_000, QUEUE)
    os.write(start, b"1")
    os.read(told, 1)
    log = tempfile.TemporaryFile("w+")
    server = subprocess.Popen([program, "server", cert, SERVER + ":4433"], stdout=log, stderr=log)
    for k, rate, _, _ in plan:
        time.sleep(max(0, t0 + k * PHASE - time.time()))
        nl.tbf("server", rate * 125_000, QUEUE, flags=0x500)
        if server.poll() is not None:
            sys.exit(f"the server ended: {server.returncode}")
        if k % 9 == 0:
            rss = re.search(r"VmRSS:\s+(\d+)", open(f"/proc/{server.pid}/status").read())[1]
            print(f"server_rss_kb={rss}", flush=True)
    os.waitpid(child, 0)
    server.kill()
    server.wait()
    os.unlink(cert)
    log.seek(0)
    text = log.read()
    sent, lost = (sum(int(n) for n in re.findall(what + r"_packets=(\d+)", text)) for what in ("sent", "lost"))
    print(f"connections={text.count('server conn')} sent={sent} lost={lost} panics={text.count('panicked')}")


if __name__ == "__main__":
    main()
