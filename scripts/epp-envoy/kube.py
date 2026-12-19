#!/usr/bin/env python3
"""A Kubernetes API with one InferencePool and its pods, for epp-envoy.sh.

    kube.py PORT [IP,IP,...] [--no-pool]

Serves, on 127.0.0.1:PORT, what `giong-gateway epp` reads: the pool `qwen`
of the namespace `models` (selector `app=vllm`, target port from the
environment variable POD_PORT), the list of its pods (one ready pod per IP)
and a watch that says nothing and ends. With `--no-pool` the pool is
answered `404`. Standard library only.
"""

import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(sys.argv[1])
ARGS = sys.argv[2:]
NO_POOL = "--no-pool" in ARGS
IPS = [ip for arg in ARGS if not arg.startswith("--") for ip in arg.split(",") if ip]
POOL = {
    "apiVersion": "inference.networking.k8s.io/v1",
    "kind": "InferencePool",
    "metadata": {"name": "qwen", "namespace": "models", "uid": "7c1e52a4-epp-envoy"},
    "spec": {
        "selector": {"matchLabels": {"app": "vllm"}},
        "targetPorts": [{"number": int(os.environ.get("POD_PORT", "18000"))}],
    },
}


def pod(number, ip):
    return {
        "metadata": {"name": f"vllm-{number}", "resourceVersion": "5"},
        "status": {"podIP": ip, "conditions": [{"type": "Ready", "status": "True"}]},
    }


class Api(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def answer(self, status, body):
        data = body.encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path.split("?")[0].endswith("/inferencepools/qwen"):
            if NO_POOL:
                status = {"kind": "Status", "code": 404, "message": 'inferencepools "qwen" not found'}
                self.answer(404, json.dumps(status))
            else:
                self.answer(200, json.dumps(POOL))
        elif "watch=1" in self.path:
            time.sleep(20)
            self.answer(200, "")
        else:
            pods = [pod(n, ip) for n, ip in enumerate(IPS)]
            self.answer(200, json.dumps({"kind": "PodList", "metadata": {"resourceVersion": "5"}, "items": pods}))


ThreadingHTTPServer(("127.0.0.1", PORT), Api).serve_forever()
