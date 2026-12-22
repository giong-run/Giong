#!/usr/bin/env python3
"""What an idle WebSocket connection of bench/websocket's giong-ws costs.

    websocket.py CONNS ROUNDS SERVER...

SERVER is NAME=DRIVER:BINARY, as for measure.py. The binary is giong-ws with
`.idle_timeout(Duration::from_secs(8))` added to its `Config` (the default is
120 s), so that the server pings a silent connection after 4 s. Every
connection echoes one message, then only answers pings, for 11 s. Needs root
(/proc/slabinfo) and a machine with nothing else going on.
"""

import os
import resource
import select
import socket
import statistics
import subprocess
import sys
import time

import measure

PORT = 9111
UPGRADE = (
    b"GET /echo HTTP/1.1\r\nHost: t\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
    b"Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
)
PING, PONG = b"\x89\x00", b"\x8a\x80\0\0\0\0"
MESSAGE, ECHO = b"\x82\x84\0\0\0\0abcd", b"\x82\x04abcd"


def open_one(i):
    s = socket.socket()
    s.bind((f"127.0.{1 + i // 20000}.1", 0))
    s.connect(("127.0.0.1", PORT))
    s.sendall(UPGRADE)
    head = b""
    while b"\r\n\r\n" not in head:
        head += s.recv(4096)
    assert b" 101 " in head, head
    s.sendall(MESSAGE)
    got = b""
    while len(got) < len(ECHO):
        got += s.recv(100)
        if got.startswith(PING):
            got = got[len(PING):]
            s.sendall(PONG)
    assert got == ECHO, got
    return s


def answer_pings(conns, seconds):
    ready = select.epoll()
    by_fd = {s.fileno(): s for s in conns}
    for fd in by_fd:
        ready.register(fd, select.EPOLLIN)
    end = time.time() + seconds
    pings = 0
    while time.time() < end:
        for fd, _ in ready.poll(0.2):
            got = by_fd[fd].recv(100)
            assert got == PING, got
            by_fd[fd].sendall(PONG)
            pings += 1
    ready.close()
    return pings


def resident(pid):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith("VmRSS"):
            return int(line.split()[1]) * 1024


def one(variant, conns):
    binary, driver = variant
    env = dict(os.environ, GIONG_DRIVER=driver)
    server = subprocess.Popen(["taskset", "-c", "1", binary, f"127.0.0.1:{PORT}"], env=env)
    try:
        time.sleep(0.7)
        # Whatever is made once, for the first connections.
        warm = [open_one(i) for i in range(200)]
        time.sleep(1)
        before = resident(server.pid), measure.slabs()
        held = [open_one(i) for i in range(conns)]
        pings = answer_pings(warm + held, 11)
        time.sleep(0.5)
        after = resident(server.pid), measure.slabs()
        for s in held[:50]:
            s.sendall(MESSAGE)
        per = [(after[0] - before[0]) / conns]
        per += [(after[1][k] - before[1][k]) / conns for k in measure.WAITS]
        return per + [pings]
    finally:
        server.kill()
        server.wait()
        time.sleep(1)


def main():
    conns, rounds = int(sys.argv[1]), int(sys.argv[2])
    variants = {}
    for arg in sys.argv[3:]:
        name, rest = arg.split("=", 1)
        driver, binary = rest.split(":", 1)
        variants[name] = (binary, driver)
    hard = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
    resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    print("variant,round,resident_bytes," + ",".join(measure.WAITS) + ",pings")
    rows = {}
    for r in range(rounds):
        for name in measure.rotated(list(variants), r):
            row = one(variants[name], conns)
            rows.setdefault(name, []).append(row)
            print(f"{name},{r + 1}," + ",".join(f"{v:.0f}" for v in row), flush=True)
    for name, all_rows in rows.items():
        medians = [statistics.median(column) for column in zip(*all_rows)]
        print(f"# median {name}: " + ", ".join(f"{v:.0f}" for v in medians))


main()
