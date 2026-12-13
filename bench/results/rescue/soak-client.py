#!/usr/bin/env python3
"""The clients of soak.sh that a load generator does not play: pipelined requests whose
responses must keep their order, requests that arrive in pieces, bodies behind
`Expect: 100-continue`, requests the server refuses, and clients that leave without
reading. Every response is checked; the last line printed is a JSON summary.

    soak-client.py <port> <seconds> [threads]
"""
import json, random, socket, struct, sys, threading, time

PORT, SECONDS = int(sys.argv[1]), float(sys.argv[2])
THREADS = int(sys.argv[3]) if len(sys.argv) > 3 else 4
END = time.monotonic() + SECONDS
lock = threading.Lock()
done, failed, notes = {}, {}, []


class Conn:
    def __init__(self):
        self.s = socket.create_connection(("127.0.0.1", PORT), timeout=20)
        self.s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.buf = b""

    def send(self, data):
        self.s.sendall(data if isinstance(data, bytes) else data.encode())

    def head(self):
        while b"\r\n\r\n" not in self.buf:
            more = self.s.recv(65536)
            if not more:
                raise EOFError("closed before a response")
            self.buf += more
        head, self.buf = self.buf.split(b"\r\n\r\n", 1)
        lines = head.decode("latin-1").split("\r\n")
        fields = {k.lower(): v.strip() for k, v in (l.split(":", 1) for l in lines[1:])}
        return int(lines[0].split()[1]), fields

    def response(self):
        status, fields = self.head()
        length = int(fields.get("content-length", 0))
        while len(self.buf) < length:
            more = self.s.recv(65536)
            if not more:
                raise EOFError("closed inside a body")
            self.buf += more
        body, self.buf = self.buf[:length], self.buf[length:]
        return status, body

    def close(self, reset=False):
        if reset:
            self.s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        self.s.close()


def get(path):
    return f"GET {path} HTTP/1.1\r\nHost: soak\r\n\r\n"


def pipelined(rng):
    c = Conn()
    sizes = [rng.randint(1, 3000) for _ in range(rng.randint(8, 32))]
    c.send("".join(get(f"/bytes?n={n}") for n in sizes))
    for n in sizes:
        status, body = c.response()
        assert status == 200 and len(body) == n, f"wanted {n} bytes, got {status} with {len(body)}"
    c.close()


def in_pieces(rng):
    c = Conn()
    for _ in range(rng.randint(1, 6)):
        n = rng.randint(1, 500)
        request = get(f"/bytes?n={n}")
        cut = rng.randint(1, len(request) - 1)
        c.send(request[:cut])
        time.sleep(rng.uniform(0.001, 0.03))
        c.send(request[cut:])
        status, body = c.response()
        assert status == 200 and len(body) == n, f"wanted {n} bytes, got {status} with {len(body)}"
    c.close()


def expects(rng):
    c = Conn()
    body = b"x" * rng.randint(1, 4000)
    c.send(f"POST /upload HTTP/1.1\r\nHost: soak\r\nContent-Length: {len(body)}\r\nExpect: 100-continue\r\n\r\n")
    status, _ = c.head()
    assert status == 100, f"wanted 100, got {status}"
    c.send(body)
    status, _ = c.response()
    assert status == 200, f"wanted 200 after the body, got {status}"
    c.send(get("/json"))
    assert c.response()[0] == 200
    c.close()


def body_in_pieces(rng):
    c = Conn()
    body = b"y" * rng.randint(2, 4000)
    cut = rng.randint(1, len(body) - 1)
    c.send(f"POST /upload HTTP/1.1\r\nHost: soak\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body[:cut])
    time.sleep(rng.uniform(0.001, 0.02))
    c.send(body[cut:] + get("/bytes?n=7").encode())
    assert c.response()[0] == 200
    status, tail = c.response()
    assert status == 200 and len(tail) == 7
    c.close()


def refused(rng):
    c = Conn()
    c.send(get("/json") + "GET /json HTTP/1.1\r\nHost: soak\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n")
    assert c.response()[0] == 200
    status, _ = c.response()
    assert status == 400, f"wanted 400, got {status}"
    c.close()


def leaves(rng):
    c = Conn()
    request = get("/json") * rng.randint(1, 20)
    c.send(request[: rng.randint(1, len(request))])
    if rng.random() < 0.5:
        time.sleep(rng.uniform(0, 0.005))
    c.close(reset=rng.random() < 0.5)


def unhurried(rng):
    c = Conn()
    for _ in range(rng.randint(5, 30)):
        n = rng.randint(1, 200)
        c.send(get(f"/bytes?n={n}"))
        status, body = c.response()
        assert status == 200 and len(body) == n
        time.sleep(rng.uniform(0, 0.01))
    c.close()


def long_handler(rng):
    c = Conn()
    c.send(get(f"/compute?n={rng.randint(30, 36)}") + get("/json"))
    assert c.response()[0] == 200 and c.response()[0] == 200
    c.close()


KINDS = [pipelined, in_pieces, expects, body_in_pieces, refused, leaves, unhurried, long_handler]


def client(seed):
    rng = random.Random(seed)
    while time.monotonic() < END:
        kind = rng.choice(KINDS)
        try:
            kind(rng)
            with lock:
                done[kind.__name__] = done.get(kind.__name__, 0) + 1
        except Exception as e:  # noqa: BLE001 - every failure is counted and reported
            with lock:
                failed[kind.__name__] = failed.get(kind.__name__, 0) + 1
                if len(notes) < 20:
                    notes.append(f"{kind.__name__}: {type(e).__name__}: {e}")


threads = [threading.Thread(target=client, args=(i,)) for i in range(THREADS)]
for t in threads:
    t.start()
for t in threads:
    t.join()
print(json.dumps({"done": done, "failed": failed, "notes": notes}))
sys.exit(1 if failed else 0)
