#!/usr/bin/env python3
"""One run of bench/gateway-cold-start.sh: prints one line of key=value.

cold_start.py direct MOCK LOAD_MS PORT
    The engine alone: spawned, /health asked every 5 ms until it answers
    200, then one chat. cold_ms is from the spawn to the answer.

cold_start.py front NAME PORT -- COMMAND...
    A front (the gateway, llama-swap) serving models "a" and "b", each an
    engine it starts itself, one at a time. Once the front listens:
    idle_rss_kb; cold_ms, a request for "a" (its engine not running);
    warm_ms, "a" again; swap_ms, "b" ("a" stopped, "b" started);
    rss_kb, the front's own memory then. Then SIGTERM, and engines_left
    counts the engines still running 5 s later (0 expected).
"""
import json
import os
import signal
import socket
import subprocess
import sys
import time
import urllib.request


def listening(port):
    try:
        socket.create_connection(("127.0.0.1", port), timeout=0.2).close()
        return True
    except OSError:
        return False


def chat(port, model, timeout=120):
    body = json.dumps({"model": model, "messages": [{"role": "user", "content": "hi"}],
                       "max_tokens": 8}).encode()
    req = urllib.request.Request(f"http://127.0.0.1:{port}/v1/chat/completions", data=body,
                                 headers={"content-type": "application/json"})
    t = time.perf_counter()
    with urllib.request.urlopen(req, timeout=timeout) as r:
        out = r.read()
        status = r.status
    ms = (time.perf_counter() - t) * 1000
    if status != 200 or b"Hello" not in out:
        raise SystemExit(f"bad answer from {model}: {status} {out[:200]!r}")
    return ms


def rss_kb(pid):
    with open(f"/proc/{pid}/status") as f:
        for line in f:
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    return -1


def mocks_running(mock):
    out = subprocess.run(["pgrep", "-f", "-x", f"{mock} .*"], capture_output=True, text=True)
    return len(out.stdout.split())


def direct(mock, load_ms, port):
    env = dict(os.environ, MOCK_LOAD_MS=str(load_ms))
    t = time.perf_counter()
    p = subprocess.Popen([mock, str(port), "1", "16", "0"], env=env,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    while True:
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/health", timeout=1) as r:
                if r.status == 200:
                    break
        except Exception:
            pass
        time.sleep(0.005)
    chat(port, "m")
    cold = (time.perf_counter() - t) * 1000
    p.send_signal(signal.SIGTERM)
    p.wait(10)
    print(f"target=direct load_ms={load_ms} cold_ms={cold:.1f}")


def front(name, port, cmd, mock, load_ms):
    log = open(f"{os.environ.get('LOG_DIR', '/tmp')}/{name}-{load_ms}.log", "ab")
    p = subprocess.Popen(cmd, stdout=log, stderr=log, stdin=subprocess.DEVNULL)
    deadline = time.time() + 20
    while not listening(port):
        if time.time() > deadline or p.poll() is not None:
            raise SystemExit(f"{name} did not listen")
        time.sleep(0.005)
    time.sleep(0.5)
    idle = rss_kb(p.pid)
    cold = chat(port, "a")
    warm = chat(port, "a")
    swap = chat(port, "b")
    rss = rss_kb(p.pid)
    p.send_signal(signal.SIGTERM)
    try:
        p.wait(20)
        exited = "yes"
    except subprocess.TimeoutExpired:
        p.kill()
        p.wait()
        exited = "killed"
    time.sleep(5)
    left = mocks_running(mock)
    print(f"target={name} load_ms={load_ms} cold_ms={cold:.1f} warm_ms={warm:.1f} "
          f"swap_ms={swap:.1f} idle_rss_kb={idle} rss_kb={rss} exited={exited} engines_left={left}")


if __name__ == "__main__":
    a = sys.argv[1:]
    if a[0] == "direct":
        direct(a[1], int(a[2]), int(a[3]))
    else:
        sep = a.index("--")
        front(a[1], int(a[2]), a[sep + 1:], os.environ["MOCK"], os.environ["LOAD_MS"])
