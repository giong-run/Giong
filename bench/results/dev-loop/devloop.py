"""Save-to-serve latency of `giong dev`, two builds of giong A/B, interleaved.

usage: devloop.py PROJECT PORT BLOCKS SAVES GIONG_A [GIONG_B ...]

PROJECT is a project from `giong new` (its `/health` handler in src/lib.rs
returns `Response::text("...")`). For each of BLOCKS rounds, each giong binary in
turn (the order alternates every round) starts `giong dev --background` in
PROJECT, makes SAVES edits of the `/health` text, and stops. For each edit:

- save_to_serve: the file written to the first response from 127.0.0.1:PORT
  that carries the new text (fresh connection per request, 2 ms between tries);
- save_to_ready: the file written to giong dev's "ready" event for it;
- change_to_ready: the "ready" event's own took_ms (from when giong dev saw the
  change);
- detect: the file written to giong dev's "changed" event;
- build: the "built" event's took_ms (cargo alone);
- serve_minus_build: save_to_serve less build, what giong dev adds to cargo.

Times are wall-clock milliseconds; events come from .giong/runner.log (the
JSON events of the background runner). Prints one JSON line per save, then a
summary per binary (median, min, max).
"""
import json, os, re, socket, statistics, subprocess, sys, time

project, port, blocks, saves = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
binaries = sys.argv[5:]
lib = os.path.join(project, "src", "lib.rs")
log = os.path.join(project, ".giong", "runner.log")
pattern = re.compile(r'(async fn health\(_req: Req<State>\) -> Result<Response, Error> \{\n    Ok\(Response::text\(")([^"]*)("\)\))')


def get():
    s = socket.create_connection(("127.0.0.1", port), timeout=2)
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
    return data.split(b"\r\n\r\n", 1)[-1].decode(errors="replace")


def events(since):
    out = []
    try:
        with open(log) as f:
            for line in f:
                try:
                    e = json.loads(line)
                except ValueError:
                    continue
                if e.get("time", 0) >= since:
                    out.append(e)
    except FileNotFoundError:
        pass
    return out


def write(text):
    src = open(lib).read()
    new, n = pattern.subn(lambda m: m.group(1) + text + m.group(3), src)
    assert n == 1, "the /health handler was not found in src/lib.rs"
    with open(lib, "w") as f:
        f.write(new)


def giong(binary, *args):
    return subprocess.run([binary, *args], cwd=project, capture_output=True, text=True, timeout=300)


results = {b: [] for b in binaries}
for block in range(blocks):
    order = binaries if block % 2 == 0 else list(reversed(binaries))
    for bi, binary in enumerate(order):
        tag = f"b{block}x{binaries.index(binary)}"
        write(f"start-{tag}")
        r = giong(binary, "dev", "--background")
        if r.returncode != 0:
            print(r.stdout, r.stderr, file=sys.stderr)
            sys.exit(1)
        deadline = time.time() + 60
        while True:
            try:
                if get() == f"start-{tag}":
                    break
            except OSError:
                pass
            assert time.time() < deadline, "the first build never served"
            time.sleep(0.01)
        time.sleep(0.5)
        for i in range(saves):
            text = f"{tag}-s{i}"
            t0 = time.time()
            write(text)
            served = None
            while served is None:
                try:
                    if get() == text:
                        served = time.time()
                        break
                except OSError:
                    pass
                assert time.time() - t0 < 60, "timeout"
                time.sleep(0.002)
            ms0 = int(t0 * 1000)
            ready = None
            while ready is None:
                for e in events(ms0 - 5):
                    if e["event"] == "ready":
                        ready = e
                assert time.time() - t0 < 60, "no ready event"
                time.sleep(0.01)
            evs = events(ms0 - 5)
            changed = next((e for e in evs if e["event"] == "changed"), None)
            built = next((e for e in evs if e["event"] == "built"), None)
            row = {
                "giong": os.path.basename(binary), "block": block, "save": i,
                "save_to_serve_ms": round((served - t0) * 1000, 1),
                "save_to_ready_ms": ready["time"] - ms0,
                "change_to_ready_ms": ready["took_ms"],
                "detect_ms": changed["time"] - ms0 if changed else None,
                "build_ms": built["took_ms"] if built else None,
            }
            # What giong dev adds to cargo's own time.
            row["serve_minus_build_ms"] = (
                round(row["save_to_serve_ms"] - row["build_ms"], 1) if built else None)
            results[binary].append(row)
            print(json.dumps(row), flush=True)
            # The old build retires (and the runner goes back to watching).
            time.sleep(0.8)
        giong(binary, "dev", "stop")
        time.sleep(0.3)


def summary(rows, key):
    vals = sorted(r[key] for r in rows if r[key] is not None)
    if not vals:
        return None
    return {"median": statistics.median(vals), "min": vals[0], "max": vals[-1], "n": len(vals)}


for b in binaries:
    print(json.dumps({"giong": os.path.basename(b), **{k: summary(results[b], k) for k in (
        "save_to_serve_ms", "save_to_ready_ms", "change_to_ready_ms", "detect_ms", "build_ms", "serve_minus_build_ms")}}))
