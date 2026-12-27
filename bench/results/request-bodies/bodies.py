#!/usr/bin/env python3
"""bodies.py <part> <raw.csv> <base dir> <new dir> <axum dir> [rounds]

Request bodies and the client, `giong/` built against two versions of giong and
`axum/`; each <dir> holds the two release programs. The order of the programs
moves on by one each round. Parts:

  server-io_uring, server-epoll  requests/s on one CPU, load from wrk
  h2                             the same over HTTP/2 and TLS, load from h2load
  delay                          seconds, over HTTP/2 with 50 ms of round trip
  client                         requests/s of the client on one CPU
"""

import csv
import os
import re
import subprocess
import sys
import tempfile
import time

PART, RAW, *DIRS = sys.argv[1:6]
ROUNDS = int(sys.argv[6]) if len(sys.argv) > 6 else 5
NAMES = ["base", "new", "axum"]
PROGRAM = {n: os.path.join(d, "request-bodies-" + ("axum" if n == "axum" else "giong"))
           for n, d in zip(NAMES, DIRS)}
CLIENT = {n: os.path.join(d, "client") for n, d in zip(NAMES, DIRS)}
TMP = tempfile.mkdtemp()
SIZES = {"64 KiB": 64 << 10, "200 KB": 200_000, "900 KB": 900_000, "5 MB": 5_000_000}
ROUTE = {"whole": "whole", "stream": "live/stream"}
CERT, KEY = os.path.join(TMP, "cert.pem"), os.path.join(TMP, "key.pem")
rows, started = [], []


def path(size):
    return os.path.join(TMP, f"body-{size}")


def prepare():
    subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                    "ec_paramgen_curve:prime256v1", "-nodes", "-days", "2", "-subj",
                    "/CN=localhost", "-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1",
                    "-addext", "basicConstraints=critical,CA:FALSE",
                    "-keyout", KEY, "-out", CERT], check=True, capture_output=True)
    for size in [*SIZES.values(), 20_000, 100_000, 16 << 20]:
        with open(path(size), "wb") as f:
            f.write(b"z" * size)
    with open(os.path.join(TMP, "post.lua"), "w") as f:
        f.write('local f = io.open(os.getenv("BODY"), "rb")\n'
                'wrk.method, wrk.body = "POST", f:read("*a")\n')


def start(args, cpus, **env):
    started.append(subprocess.Popen(["taskset", "-c", cpus, *args],
                                    env={**os.environ, **env}))


def servers(tls, cpus="0", workers="1", driver="io_uring", names=NAMES):
    """Starts a server for each name; the ports by name."""
    ports = {}
    for name in names:
        port = 5300 + len(started)
        env = {"PORT": str(port), "WORKERS": workers, "TOKIO_WORKER_THREADS": workers,
               "GIONG_DRIVER": driver, "FILE": path(16 << 20)}
        if tls:
            env.update(CERT=CERT, KEY=KEY)
        start([PROGRAM[name]], cpus, **env)
        ports[name] = port
    time.sleep(0.5)
    return ports


def rounds(row, names, measure, unit):
    seen = {n: [] for n in names}
    for r in range(ROUNDS):
        for i in range(len(names)):
            name = names[(i + r) % len(names)]
            value = measure(name)
            seen[name].append(value)
            rows.append([PART, *row, name, r, f"{value:.4g}" if value < 10 else f"{value:.0f}", unit])
    middle = {n: sorted(v)[len(v) // 2] for n, v in seen.items()}
    print(*row, " ".join(f"{n} {v:.4g}" for n, v in middle.items()), flush=True)


def output(cmd, **env):
    done = subprocess.run(cmd, capture_output=True, text=True, env={**os.environ, **env})
    if done.returncode:
        sys.exit(f"{cmd}: {done.stderr}")
    return done.stdout


def wrk(url, connections, body=None):
    script = ["-s", os.path.join(TMP, "post.lua")] if body else []
    out = output(["taskset", "-c", "1-3", "wrk", "-t3", f"-c{connections}", "-d1s", *script, url],
                 BODY=body or "")
    if "Non-2xx" in out or "Socket errors" in out:
        sys.exit(out)
    return float(re.search(r"Requests/sec:\s+([\d.]+)", out)[1])


def h2load(url, connections, streams, body, requests):
    out = output(["taskset", "-c", "1-3", "h2load", "-t3", f"-c{connections}", f"-m{streams}",
                  f"-n{requests}", "-d", body, url])
    if f" {requests} succeeded" not in out:
        sys.exit(out)
    return float(re.search(r"([\d.]+) req/s", out)[1])


def server(driver):
    for scheme in ["http", "https"]:
        ports = servers(scheme == "https", driver=driver)
        for how in ["whole", "stream"]:
            for label, size in SIZES.items():
                connections = {64 << 10: 32, 200_000: 32, 900_000: 16}.get(size, 8)
                rounds([f"HTTP/1.1 {scheme}", how, label], NAMES, lambda n: wrk(
                    f"{scheme}://127.0.0.1:{ports[n]}/{ROUTE[how]}", connections, path(size)), "requests/s")
        rounds([f"HTTP/1.1 {scheme}", "small GET", "0"], NAMES, lambda n: wrk(
            f"{scheme}://127.0.0.1:{ports[n]}/small", 64), "requests/s")


def h2():
    ports = servers(True)
    for how in ["whole", "stream"]:
        for label, connections, requests in [("64 KiB", 8, 20_000), ("900 KB", 4, 2_000)]:
            rounds(["HTTP/2 https", how, label], NAMES, lambda n: h2load(
                f"https://127.0.0.1:{ports[n]}/{ROUTE[how]}", connections, 4, path(SIZES[label]),
                requests), "requests/s")


def delay():
    ports = servers(True)
    for name, port in ports.items():
        start([sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "delay.py"),
               str(port + 100), str(port), "0.025"], "2-3")
    time.sleep(1)
    ready = ["-sk", "--http2", "-o", "/dev/null"]

    def one(name, how, size):
        """A POST on a connection that has had a request."""
        url = f"https://127.0.0.1:{ports[name] + 100}"
        out = output(["curl", *ready, f"{url}/small", "--next", *ready, "-H", "Expect:",
                      "--data-binary", f"@{path(size)}", "-w",
                      "%{http_code} %{num_connects} %{time_total}", f"{url}/{ROUTE[how]}"])
        code, connects, total = out.split()
        assert (code, connects) == ("200", "0"), out
        return float(total)

    def side_by_side(name, size):
        url = f"https://127.0.0.1:{ports[name] + 100}/whole"
        many = [x for _ in range(8) for x in ("-o", "/dev/null", url)]
        begin = time.time()
        output(["curl", "-sk", "-Z", "--http2", "-H", "Expect:", "--data-binary",
                f"@{path(size)}", *many])
        return time.time() - begin

    for how, label, size in [("whole", "20 KB", 20_000), ("whole", "100 KB", 100_000),
                             ("whole", "900 KB", 900_000), ("stream", "16 MiB", 16 << 20)]:
        rounds(["HTTP/2 https, 50 ms", how, label], NAMES, lambda n: one(n, how, size), "s")
    rounds(["HTTP/2 https, 50 ms", "whole, 8 at once, new connection", "100 KB"], NAMES,
           lambda n: side_by_side(n, 100_000), "s")


def client():
    # All against one server, giong's, on the other CPUs.
    port = {"http": servers(False, "1-3", "3", names=["new"])["new"],
            "https": servers(True, "1-3", "3", names=["new"])["new"]}
    for scheme, version in [("http", "h1"), ("https", "h1"), ("https", "h2")]:
        for mode in ["bytes", "file", "post"]:
            label = {"bytes": "GET 900 KB", "file": "GET 16 MiB in pieces", "post": "POST 900 KB"}
            rounds([f"{version} {scheme}", label[mode], "16 at once"], NAMES, lambda n: float(output(
                ["taskset", "-c", "0", CLIENT[n], f"{scheme}://127.0.0.1:{port[scheme]}", "16", "1",
                 mode, version], CERT=CERT)), "requests/s")


prepare()
try:
    if PART.startswith("server-"):
        server(PART.removeprefix("server-"))
    else:
        {"h2": h2, "delay": delay, "client": client}[PART]()
finally:
    for p in started:
        p.kill()
    new = not os.path.exists(RAW)
    with open(RAW, "a", newline="") as f:
        out = csv.writer(f, lineterminator="\n")
        if new:
            out.writerow(["part", "protocol", "body", "size", "server", "round", "value", "unit"])
        out.writerows(rows)
