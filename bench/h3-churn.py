#!/usr/bin/env python3
"""HTTP/3 connections that come, make requests, fall silent, wake and leave, for MINUTES, and
what giong-http's server still holds once they are gone.

    python3 bench/h3-churn.py [--minutes 30] [--binaries DIR] [--out DIR]

Four servers side by side: the QUIC engines `quinn` and `native`, each on io_uring and epoll.
Each has 6 client processes at a time (the `h3` crate on quinn and Tokio). One opens 10 to 100
connections, sends 2 to 6 requests on each with a pause of 0.2 to 12 s between two, holds them
silent for up to 5 s, and then half of the clients close them and half are killed, so that the
server hears nothing more and has to give the connections up by itself. A client fails on any
request without its answer.

Writes a CSV per server, a line a second: seconds, tasks, timers, bytes allocated, resident
memory in KB, connections opened so far. A round of 2 minutes comes first, since buffers and
tables grow to what the load needs. Each round ends with an idle timeout without clients. A server
passes when it then holds no more tasks and timers than before the first client; the bytes it has
allocated are printed after both rounds, to compare.
"""

import argparse
import json
import os
import pathlib
import random
import signal
import subprocess
import sys
import tempfile
import threading
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
CLIENTS = 6
# The server gives up on a silent connection after 30 s.
IDLE_TIMEOUT = 30


def certificates(d):
    ec = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes"]
    quiet = {"check": True, "stderr": subprocess.DEVNULL, "cwd": d}
    subprocess.run(["openssl", "req", "-x509", *ec, "-days", "2", "-subj", "/CN=bench",
                    "-keyout", "ca.key", "-out", "ca.pem"], **quiet)
    subprocess.run(["openssl", "req", *ec, "-subj", "/CN=localhost",
                    "-keyout", "key.pem", "-out", "leaf.csr"], **quiet)
    pathlib.Path(d, "ext").write_text("subjectAltName=DNS:localhost")
    subprocess.run(["openssl", "x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
                    "-CAcreateserial", "-days", "2", "-extfile", "ext", "-out", "cert.pem"], **quiet)
    return {"TLS_CERT": f"{d}/cert.pem", "TLS_KEY": f"{d}/key.pem", "TLS_CA": f"{d}/ca.pem"}


class Case:
    def __init__(self, engine, driver, i, args, env):
        self.name = f"{engine}-{driver}"
        self.binaries = args.binaries
        cpu = i % os.cpu_count()
        self.env = {**os.environ, **env, "BENCH_HOST": f"127.0.0.{2 + i}",
                    "GIONG_QUIC_ENGINE": engine, "GIONG_DRIVER": driver}
        self.random = random.Random(self.name)
        self.start = time.monotonic()
        self.opened = self.closed = self.killed = 0
        self.last = None
        self.faults = []
        self.lock = threading.Lock()
        self.csv = open(args.out / f"churn-{self.name}.csv", "w")
        print("s,tasks,timers,heap_bytes,rss_kb,opened", file=self.csv)
        self.server = subprocess.Popen(
            [args.binaries / "h3-server-giong"], stdout=subprocess.PIPE, text=True,
            env={**self.env, "REPORT": "1"},
            preexec_fn=lambda: os.sched_setaffinity(0, {cpu}))
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        """The server's report, a line a second."""
        for line in self.server.stdout:
            tasks, timers, heap = map(int, line.split())
            status = pathlib.Path(f"/proc/{self.server.pid}/status").read_text()
            rss = int(status.split("VmRSS:")[1].split()[0])
            self.last = {"tasks": tasks, "timers": timers, "heap_bytes": heap, "rss_kb": rss}
            t = time.monotonic() - self.start
            print(f"{t:.0f},{tasks},{timers},{heap},{rss},{self.opened}", file=self.csv, flush=True)

    def client(self, n, requests, pause, hold, kill):
        """One client process, from its first connection to its last."""
        env = {**self.env, "N": str(n), "R": str(requests), "PAUSE": str(pause)}
        p = subprocess.Popen([self.binaries / "h3-idle"], env=env, text=True,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        said = [p.stdout.readline().strip(), p.stdout.readline().strip()]
        if said == ["connected", "open"]:
            time.sleep(hold)
            if kill:
                p.send_signal(signal.SIGKILL)
        error = p.communicate()[1]
        fine = said == ["connected", "open"] and p.returncode == (-signal.SIGKILL if kill else 0)
        with self.lock:
            self.opened += n
            self.killed += n * kill
            self.closed += n * (not kill)
            if not fine:
                self.faults.append(f"N={n} R={requests} PAUSE={pause}: {p.returncode} {error[-400:]}")

    def churn(self, until):
        """Clients one after another."""
        while time.monotonic() < until:
            with self.lock:
                r = self.random
                case = (r.randint(10, 100), r.randint(2, 6), r.choice([200, 1000, 3000, 12000]),
                        r.uniform(0, 5), r.random() < 0.5)
            self.client(*case)

    def round(self, minutes):
        """`minutes` of clients, and what the server holds once they are gone."""
        until = time.monotonic() + minutes * 60
        churns = [threading.Thread(target=self.churn, args=(until,)) for _ in range(CLIENTS)]
        for c in churns:
            c.start()
        for c in churns:
            c.join()
        time.sleep(IDLE_TIMEOUT + 10)
        return self.last

    def run(self, minutes):
        time.sleep(3)
        self.held = {"new": self.last}
        self.held["after 2 minutes"] = self.round(2)
        self.held["at the end"] = self.round(minutes)
        if self.server.poll() is not None:
            self.faults.append(f"the server ended: {self.server.returncode}")
        self.server.kill()
        self.server.wait()
        for what in ("tasks", "timers"):
            new, end = self.held["new"][what], self.held["at the end"][what]
            if end > new:
                self.faults.append(f"{what}: {new} when new, {end} at the end")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--minutes", type=float, default=30)
    parser.add_argument("--binaries", type=pathlib.Path, help="default: builds this checkout")
    parser.add_argument("--out", type=pathlib.Path, default=pathlib.Path("."))
    args = parser.parse_args()
    if args.binaries is None:
        manifest = ["--manifest-path", str(ROOT / "bench/h3/Cargo.toml")]
        subprocess.run(["cargo", "build", "--release", *manifest], check=True)
        meta = ["cargo", "metadata", "--format-version", "1", "--no-deps", *manifest]
        target = json.loads(subprocess.run(meta, check=True, capture_output=True).stdout)["target_directory"]
        args.binaries = pathlib.Path(target) / "release"
    args.binaries = args.binaries.resolve()
    args.out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as d:
        env = certificates(d)
        cases = [Case(e, v, i, args, env) for i, (e, v) in enumerate(
            (e, v) for e in ("quinn", "native") for v in ("io_uring", "epoll"))]
        runs = [threading.Thread(target=c.run, args=(args.minutes,)) for c in cases]
        for r in runs:
            r.start()
        for r in runs:
            r.join()
    for c in cases:
        print(f"{c.name}: {c.opened} connections, {c.closed} closed, {c.killed} vanished")
        for when, held in c.held.items():
            print(f"  {when}: {held}")
        for fault in c.faults:
            print(f"  FAULT {fault}")
    return any(c.faults for c in cases)


if __name__ == "__main__":
    sys.exit(main())
