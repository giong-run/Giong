"""Memory a server keeps per open event stream that has nothing to say.

    python3 measure.py ROUNDS NAME=SERVER... > memory.csv

SERVER is `server.rs` built in release mode (its Cargo.toml: giong, giong-http with `tls`,
giong-tls as path dependencies, `lto = "thin"`). Each case is a fresh server with one worker:
one stream first, then N more, ten seconds of silence, and the growth of its resident memory
divided by N. Then one event is sent to all, and every client must hear it. The order of the
servers turns with every round.
"""

import asyncio
import os
import re
import resource
import socket
import ssl
import subprocess
import sys
import tempfile

HARD = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
resource.setrlimit(resource.RLIMIT_NOFILE, (HARD, HARD))
# protocol, TLS, connections
CASES = [("http1", False, 10_000), ("http1", True, 1_500), ("h2", False, 1_500), ("h2", True, 1_500)]


def rss(pid):
    with open(f"/proc/{pid}/status") as f:
        return int(re.search(r"VmRSS:\s+(\d+)", f.read())[1]) * 1024


def h2_get(path):
    # The preface, empty SETTINGS, and one GET with literal fields (END_STREAM | END_HEADERS).
    block = b"\x82\x86\x04" + bytes([len(path)]) + path + b"\x01\x09localhost"
    head = len(block).to_bytes(3, "big") + b"\x01\x05" + (1).to_bytes(4, "big")
    return b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n" + b"\0\0\0\x04\0\0\0\0\0" + head + block


async def until(reader, word):
    seen = b""
    while word not in seen:
        some = await reader.read(4096)
        assert some, f"closed before {word}: {seen}"
        seen += some


async def case(server, driver, protocol, tls, n, certs):
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    env = dict(os.environ, GIONG_DRIVER=driver)
    context = None
    if tls:
        env.update(TLS_CERT=f"{certs}/cert.pem", TLS_KEY=f"{certs}/key.pem")
        context = ssl.create_default_context(cafile=f"{certs}/cert.pem")
        context.set_alpn_protocols(["h2" if protocol == "h2" else "http/1.1"])
    child = subprocess.Popen([server, str(port)], env=env, stdout=subprocess.DEVNULL)
    try:
        gate = asyncio.Semaphore(64)

        async def ask(path):
            name = "localhost" if tls else None
            return await asyncio.open_connection(
                "127.0.0.1", port, ssl=context, server_hostname=name, limit=4096)

        async def one():
            async with gate:
                reader, writer = await ask(b"/events")
                if protocol == "h2":
                    writer.write(h2_get(b"/events"))
                else:
                    writer.write(b"GET /events HTTP/1.1\r\nHost: localhost\r\n\r\n")
                await until(reader, b"hello\n\n")
                if protocol == "h2":
                    writer.write(b"\0\0\0\x04\x01\0\0\0\0")  # the SETTINGS ACK
                return reader, writer

        for _ in range(100):
            try:
                streams = [await one()]
                break
            except ConnectionRefusedError:
                await asyncio.sleep(0.05)
        await asyncio.sleep(3)
        before = rss(child.pid)
        streams += await asyncio.gather(*[one() for _ in range(n)])
        await asyncio.sleep(10)
        each = (rss(child.pid) - before) / n
        heard = asyncio.gather(*[until(reader, b"news\n\n") for reader, _ in streams])
        _, say = await ask(b"/say")
        say.write(h2_get(b"/say") if protocol == "h2" else b"GET /say HTTP/1.1\r\nHost: localhost\r\n\r\n")
        await asyncio.wait_for(heard, 60)
        return round(each)
    finally:
        child.kill()
        child.wait()


def main():
    rounds, servers = int(sys.argv[1]), [a.split("=", 1) for a in sys.argv[2:]]
    print("round,server,driver,protocol,tls,connections,bytes_per_connection", flush=True)
    with tempfile.TemporaryDirectory() as certs:
        subprocess.run(
            ["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
             "-nodes", "-days", "2", "-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost",
             "-keyout", f"{certs}/key.pem", "-out", f"{certs}/cert.pem"],
            check=True, stderr=subprocess.DEVNULL)
        for r in range(rounds):
            for driver in ("io_uring", "epoll"):
                for protocol, tls, n in CASES:
                    for name, server in servers[r % len(servers):] + servers[:r % len(servers)]:
                        each = asyncio.run(case(server, driver, protocol, tls, n, certs))
                        print(r + 1, name, driver, protocol, int(tls), n, each, sep=",", flush=True)


main()
