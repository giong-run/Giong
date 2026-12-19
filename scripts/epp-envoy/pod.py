#!/usr/bin/env python3
"""A model server that says who it is and what the proxy told it.

    pod.py IP PORT

Answers every request on IP:PORT with JSON: its own address (`me`), the
`x-gateway-destination-endpoint` header the proxy sent it (`told`), and
the length and SHA-256 of the request's body. A body that says
`"stream": true` is answered with five server-sent events 50 ms apart; one
that says `"slow"` is answered after two seconds. Standard library only.
"""

import hashlib
import json
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

IP, PORT = sys.argv[1], int(sys.argv[2])
ME = f"{IP}:{PORT}"


class Pod(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def body(self):
        if self.headers.get("transfer-encoding", "").lower() != "chunked":
            return self.rfile.read(int(self.headers.get("content-length", "0")))
        body = b""
        while True:
            size = int(self.rfile.readline().strip() or b"0", 16)
            if size == 0:
                while self.rfile.readline().strip():
                    pass
                return body
            body += self.rfile.read(size)
            self.rfile.readline()

    def answer(self, body):
        told = self.headers.get("x-gateway-destination-endpoint", "")
        if b'"slow"' in body:
            time.sleep(2)
        if b'"stream": true' in body:
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("transfer-encoding", "chunked")
            self.end_headers()
            for n in range(5):
                event = ("data: " + json.dumps({"me": ME, "told": told, "n": n}) + "\n\n").encode()
                self.wfile.write(f"{len(event):x}\r\n".encode() + event + b"\r\n")
                self.wfile.flush()
                time.sleep(0.05)
            self.wfile.write(b"0\r\n\r\n")
            return
        said = {"me": ME, "told": told, "bytes": len(body), "sha256": hashlib.sha256(body).hexdigest()}
        data = json.dumps(said).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.answer(b"")

    def do_POST(self):
        self.answer(self.body())


ThreadingHTTPServer((IP, PORT), Pod).serve_forever()
