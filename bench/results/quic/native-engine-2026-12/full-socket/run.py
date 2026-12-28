#!/usr/bin/env python3
"""One run of a server behind an interface that is slower than it (see README.md).

    sudo python3 run.py PROGRAM ENGINE SCENARIO [MBIT]

PROGRAM is net.rs, built; ENGINE is quinn or native. WORKERS in the environment
is how many workers, and so sockets, the server has, 1 if unset; BUSY, for how
many microseconds of each pass a worker does something else; DOWNLOADS, for how
many there are in `small`. Two network namespaces are joined by a veth pair whose
server end sends 50 Mbit/s, or MBIT (tbf, a queue of 1 MB for each two workers,
which nothing overflows). With FAIR in the environment it takes turns by
connection, as `fq_codel` does (htb, a class for each remainder of the client's
port by 64; this needs `tc`). SCENARIO:

    small    20 downloads for 12 s; from the 3rd to the 11th second a request of
             100 bytes on a connection of its own, again 100 ms after each answer
    mid3     3 downloads, 100 ms on the way; from the 4th second an answer of
             1 MB each second, each on a new connection, 6 of them
    mid20    the same beside 20 downloads

The way back is delayed by a relay in the client's namespace, which holds what
the clients send for the 100 ms. Prints what the program says, and at the end
one line with the figures of the run.
"""
import collections
import ctypes
import os
import re
import selectors
import signal
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import time

RATE = int(sys.argv[4] if len(sys.argv) > 4 else 50) * 1_000_000 // 8
WORKERS = int(os.environ.get("WORKERS", 1))
QUEUE = 1_000_000 * ((WORKERS + 1) // 2)
SERVER, CLIENT = "10.9.0.1", "10.9.0.2"
SCENARIOS = {"small": (int(os.environ.get("DOWNLOADS", 20)), 0), "mid3": (3, 100), "mid20": (20, 100)}
libc = ctypes.CDLL(None, use_errno=True)


def unshare():
    if libc.unshare(0x40000000) != 0:  # CLONE_NEWNET
        raise OSError(ctypes.get_errno(), "unshare")


def attr(kind, data):
    size = 4 + len(data)
    return struct.pack("HH", size, kind) + data + b"\0" * (-size % 4)


class Netlink:
    def __init__(self):
        self.s = socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 0)
        self.s.bind((0, 0))

    def do(self, kind, flags, body):
        self.s.send(struct.pack("IHHII", 16 + len(body), kind, flags | 5, 1, 0) + body)
        reply = self.s.recv(65536)
        error = struct.unpack("i", reply[16:20])[0]
        if error:
            raise OSError(-error, os.strerror(-error))

    def link(self, name="", flags=0):
        index = socket.if_nametoindex(name) if name else 0
        return struct.pack("BxHiII", 0, 0, index, flags, flags)

    def up(self, name):
        self.do(16, 0, self.link(name, 1))

    def address(self, name, ip):
        ip = socket.inet_aton(ip)
        head = struct.pack("BBBBI", 2, 24, 0, 0, socket.if_nametoindex(name))
        self.do(20, 0x600, head + attr(2, ip) + attr(1, ip))

    def veth(self, name, peer, pid):
        peer = attr(1, self.link() + attr(3, peer.encode() + b"\0") + attr(19, struct.pack("I", pid)))
        info = attr(18, attr(1, b"veth\0") + attr(2, peer))
        self.do(16, 0x600, self.link() + attr(3, name.encode() + b"\0") + info)

    def tbf(self, name, rate, queue, burst=20_000, flags=0x600):
        def ticks(size):
            return int(size * 1e6 / rate * 15.625)

        log = 0
        while burst >> log > 255:
            log += 1
        spec = struct.pack("BBHhHI", log, 1, 0, -1, 0, rate)
        parms = spec + bytes(12) + struct.pack("III", queue, ticks(burst), 0)
        table = b"".join(struct.pack("I", max(1, ticks((i + 1) << log))) for i in range(256))
        options = attr(1, parms) + attr(2, table) + attr(6, struct.pack("I", burst))
        head = struct.pack("BxxxiIII", 0, socket.if_nametoindex(name), 0x10000, 0xFFFFFFFF, 0)
        self.do(36, flags, head + attr(1, b"tbf\0") + attr(2, options))


def fair(name, rate):
    top = f"rate {rate}bps ceil {rate}bps burst 20000 cburst 20000"
    each = f"rate 1000bps ceil {rate}bps burst 1600 cburst 20000 quantum 1514"
    lines = [
        f"qdisc add dev {name} root handle 1: htb",
        f"class add dev {name} parent 1: classid 1:1 htb {top}",
    ]
    for i in range(64):
        to = f"1:{256 + i:x}"
        lines.append(f"class add dev {name} parent 1:1 classid {to} htb {each}")
        lines.append(
            f"filter add dev {name} parent 1: protocol ip u32 match ip dport {i} 0x3f flowid {to}"
        )
    subprocess.run(["tc", "-batch", "-"], input="\n".join(lines) + "\n", text=True, check=True)


def relay(delay):
    """127.0.0.1:4433 to the server: what clients send waits `delay` seconds."""
    sel = selectors.DefaultSelector()
    front = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    front.bind(("127.0.0.1", 4433))
    ways, late = {}, collections.deque()

    def ready(s):
        s.setblocking(False)
        s.setsockopt(socket.SOL_SOCKET, 33, 4 << 20)  # SO_RCVBUFFORCE
        s.setsockopt(socket.SOL_SOCKET, 32, 4 << 20)  # SO_SNDBUFFORCE

    ready(front)
    sel.register(front, 1, None)
    while True:
        now = time.monotonic()
        while late and late[0][0] <= now:
            _, to, data = late.popleft()
            to.send(data)
        for key, _ in sel.select(max(0, late[0][0] - now) if late else None):
            for _ in range(64):
                try:
                    data, peer = key.fileobj.recvfrom(2048)
                except (BlockingIOError, ConnectionRefusedError):
                    break
                if key.data:
                    front.sendto(data, key.data)
                    continue
                if peer not in ways:
                    ways[peer] = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
                    ways[peer].connect((SERVER, 4433))
                    ready(ways[peer])
                    sel.register(ways[peer], 1, peer)
                late.append((time.monotonic() + delay, ways[peer], data))


def clients(program, cert, scenario):
    downloads, delay = SCENARIOS[scenario]
    while not (os.path.exists(cert) and os.path.getsize(cert)):
        time.sleep(0.05)
    time.sleep(0.2)
    to, way = SERVER + ":4433", None
    if delay:
        to, way = "127.0.0.1:4433", os.fork()
        if way == 0:
            relay(delay / 1000)
        time.sleep(0.3)

    def start(kind, secs):
        return subprocess.Popen([program, "client", cert, to, kind, str(secs)])

    running = [start("bulk", 12) for _ in range(downloads)]
    if scenario == "small":
        time.sleep(3)
        running.append(start("small", 8))
    else:
        time.sleep(4)
        for _ in range(6):
            running.append(start("mid", 20))
            time.sleep(1)
    for p in running:
        p.wait()
    time.sleep(0.5)
    if way:
        os.kill(way, signal.SIGKILL)


def run(program, engine, scenario):
    os.environ["GIONG_QUIC_ENGINE"] = engine
    cert = tempfile.mktemp(suffix=".pem")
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
        clients(program, cert, scenario)
        os._exit(0)
    unshare()
    os.read(told, 1)
    nl = Netlink()
    nl.veth("server", "client", child)
    nl.address("server", SERVER)
    nl.up("lo")
    nl.up("server")
    if os.environ.get("FAIR"):
        fair("server", RATE)
    else:
        nl.tbf("server", RATE, QUEUE)
    os.write(start, b"1")
    os.read(told, 1)
    server = subprocess.Popen([program, "server", cert, SERVER + ":4433"])
    os.waitpid(child, 0)
    server.kill()
    server.wait()
    os.unlink(cert)


def main():
    program, engine, scenario = sys.argv[1:4]
    out = tempfile.TemporaryFile("w+")
    kept = os.dup(1)
    os.dup2(out.fileno(), 1)
    run(os.path.abspath(program), engine, scenario)
    os.dup2(kept, 1)
    out.seek(0)
    text = out.read()
    print(text, end="")
    asked = "small" if scenario == "small" else "mid"
    ms = [float(m) for m in re.findall(asked + r" ms=([\d.]+) ok=true", text)]
    lost = [int(n) for n in re.findall(r"lost_packets=(\d+)", text)]
    got = [int(n) for n in re.findall(r"bulk bytes=(\d+)", text)]
    connect = [float(m) for m in re.findall(r"connect_ms=([\d.]+)", text)]
    # None, if that client had no connection before its time was over.
    middle, most = (statistics.median(ms), max(ms)) if ms else (float("nan"),) * 2
    print(
        f"run scenario={scenario} engine={engine} workers={WORKERS} mbit={RATE * 8 // 1_000_000}"
        f" {asked}={len(ms)} failed={text.count('ok=false')}"
        f" median_ms={middle:.0f} max_ms={most:.0f} max_connect_ms={max(connect):.0f}"
        f" lost_packets={sum(lost)} downloads_mb={sum(got) / 1e6:.1f}"
    )


if __name__ == "__main__":
    main()
