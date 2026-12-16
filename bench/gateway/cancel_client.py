"""B8: how soon an engine's slot is free after a client goes away mid-stream.

    cancel_client.py CLIENT_ADDR ENGINE_ADDR API REQUESTS

Streams a long answer from CLIENT_ADDR (the engine itself, or the gateway in
front of it), reads until the first piece of text, then closes the
connection, and asks llama.cpp's `GET /slots` on ENGINE_ADDR every
millisecond until no slot is processing. Prints one line per request:
freed_us (close to every slot idle) and timed_out=1 when the slot still
worked after 30 s.
"""
import http.client
import json
import socket
import sys
import time

client, engine, api, requests = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
ch, cp = client.split(":")
eh, ep = engine.split(":")


def busy():
    c = http.client.HTTPConnection(eh, int(ep), timeout=5)
    c.request("GET", "/slots")
    slots = json.loads(c.getresponse().read())
    c.close()
    return any(s.get("is_processing") for s in slots)


for n in range(requests):
    while busy():
        time.sleep(0.01)
    text = f"cancel {n} " + "tell me a long story " * 20
    if api == "openai":
        path, body = "/v1/chat/completions", {"model": "m", "stream": True, "max_tokens": 4000,
                                              "ignore_eos": True,
                                              "messages": [{"role": "user", "content": text}]}
    else:
        path, body = "/v1/messages", {"model": "m", "stream": True, "max_tokens": 4000,
                                      "ignore_eos": True,
                                      "messages": [{"role": "user", "content": text}]}
    data = json.dumps(body).encode()
    s = socket.create_connection((ch, int(cp)))
    s.sendall(f"POST {path} HTTP/1.1\r\nHost: {client}\r\nContent-Type: application/json\r\n"
              f"anthropic-version: 2023-06-01\r\nContent-Length: {len(data)}\r\n\r\n".encode() + data)
    seen = b""
    marker = b'"content":"' if api == "openai" else b"content_block_delta"
    while marker not in seen:
        chunk = s.recv(65536)
        if not chunk:
            print(f"n={n} error=closed_before_text", flush=True)
            sys.exit(1)
        seen += chunk
    # Linger 0: the close is a reset, as a killed client's would be; the
    # same for both paths.
    s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, b"\x01\x00\x00\x00\x00\x00\x00\x00")
    closed = time.perf_counter()
    s.close()
    deadline = closed + 30
    while busy():
        if time.perf_counter() > deadline:
            print(f"n={n} freed_us=0 timed_out=1", flush=True)
            break
        time.sleep(0.001)
    else:
        print(f"n={n} freed_us={(time.perf_counter() - closed) * 1e6:.0f} timed_out=0", flush=True)
