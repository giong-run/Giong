import socket, time, sys, threading, statistics
# N connections; each: one request, then K times: sleep S, timed request.
N, K, S = 50, 4, float(sys.argv[1])
REQ = b"GET /json HTTP/1.1\r\nHost: x\r\n\r\n"
out = []; lock = threading.Lock()
def rd(s):
    buf = b""
    while b"\r\n\r\n" not in buf: buf += s.recv(4096)
    head, _, body = buf.partition(b"\r\n\r\n")
    n = int([l for l in head.split(b"\r\n") if l.lower().startswith(b"content-length")][0].split(b":")[1])
    while len(body) < n: body += s.recv(4096)
def run(i):
    s = socket.create_connection(("127.0.0.1", 3011)); s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    s.sendall(REQ); rd(s)
    time.sleep(i * S / N)
    for _ in range(K):
        time.sleep(S)
        t = time.perf_counter(); s.sendall(REQ); rd(s); d = time.perf_counter() - t
        with lock: out.append(d * 1e6)
ts = [threading.Thread(target=run, args=(i,)) for i in range(N)]
[t.start() for t in ts]; [t.join() for t in ts]
out.sort()
print(f"n={len(out)} median_us={statistics.median(out):.0f} p90_us={out[int(len(out)*0.9)]:.0f}")
