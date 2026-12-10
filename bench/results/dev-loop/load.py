"""Saves under load: failed requests, and old answers after the new build answered.

usage: load.py PROJECT PORT SAVES CLIENTS

Run `giong dev --background` in PROJECT first (a project from `giong new`, with
LISTEN in .env so that giong dev hands the socket down). CLIENTS threads each
loop `GET /health` on a new connection. For each of SAVES edits of the
`/health` text in src/lib.rs it waits for the first response with the new text
(save_to_serve), then 1 s more, and counts:

- failed: any connect error, reset, timeout or empty response, over the run;
- stale_after_fresh: responses with an older text to requests that were sent
  after a client had already received the new text (old code answering once
  newer code serves).
"""
import collections, json, os, re, socket, statistics, sys, threading, time

project, port, saves, conc = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
lib = os.path.join(project, "src", "lib.rs")
pattern = re.compile(r'(async fn health\(_req: Req<State>\) -> Result<Response, Error> \{\n    Ok\(Response::text\(")([^"]*)("\)\))')
lock = threading.Lock()
stop = threading.Event()
ok = collections.Counter()
errors = collections.Counter()
# (sent_at, received_at, body) of every response, for the stale count.
answers = []


def get():
    s = socket.create_connection(("127.0.0.1", port), timeout=10)
    try:
        s.sendall(b"GET /health HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
        data = b""
        while True:
            d = s.recv(4096)
            if not d:
                break
            data += d
    finally:
        s.close()
    if not data:
        raise ConnectionError("empty response")
    return data.split(b"\r\n\r\n", 1)[-1].decode(errors="replace")


def worker():
    while not stop.is_set():
        sent = time.time()
        try:
            body = get()
            received = time.time()
            with lock:
                ok["ok"] += 1
                answers.append((sent, received, body))
        except Exception as e:
            with lock:
                errors[type(e).__name__ + ":" + str(e)[:40]] += 1
            time.sleep(0.01)


def write(text):
    src = open(lib).read()
    new, n = pattern.subn(lambda m: m.group(1) + text + m.group(3), src)
    assert n == 1
    with open(lib, "w") as f:
        f.write(new)


threads = [threading.Thread(target=worker, daemon=True) for _ in range(conc)]
[t.start() for t in threads]
time.sleep(0.5)
lat, stale = [], []
for i in range(saves):
    text = f"load-{os.getpid()}-{i}"
    with lock:
        answers.clear()
    t0 = time.time()
    write(text)
    fresh = None
    while fresh is None:
        with lock:
            fresh = min((r for _, r, b in answers if b == text), default=None)
        if time.time() - t0 > 120:
            print("timeout waiting for", text)
            sys.exit(1)
        time.sleep(0.002)
    lat.append(fresh - t0)
    time.sleep(1.0)
    with lock:
        # Requests sent after a client had received the new text.
        n_stale = sum(1 for s, _, b in answers if s > fresh and b != text)
    stale.append(n_stale)
    print(json.dumps({"save": i, "save_to_serve_ms": round((fresh - t0) * 1000, 1),
                      "stale_after_fresh": n_stale}), flush=True)
stop.set()
[t.join() for t in threads]
l = sorted(lat)
print(json.dumps({
    "saves": saves, "clients": conc, "requests": ok["ok"] + sum(errors.values()),
    "failed": sum(errors.values()), "errors": dict(errors),
    "stale_after_fresh_total": sum(stale), "saves_with_stale": sum(1 for s in stale if s),
    "save_to_serve_ms": {"median": round(statistics.median(l) * 1000, 1), "min": round(l[0] * 1000, 1),
                         "max": round(l[-1] * 1000, 1)},
}))
