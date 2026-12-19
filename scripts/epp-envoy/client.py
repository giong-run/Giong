#!/usr/bin/env python3
"""Requests through Envoy to the pods `giong-gateway epp` picks.

    client.py PORT POD_PORT CHECK...

PORT is Envoy's first listener (scripts/epp-envoy/envoy.py), POD_PORT the
port of the pods (scripts/epp-envoy/pod.py), which answer with their own
address and the endpoints the picker named. The checks:

  picked     the pod that answers is the first endpoint the picker named
  affinity   24 conversations of 4 turns: every turn of one goes to one
             pod, and the conversations are spread over all three pods
  bodies     bodies of 1 byte to 5 MB, with a length and in chunks, reach
             the pod whole (SHA-256), at and around the 62,000 bytes the
             picker sends back in one message
  stream     a server-sent answer arrives event by event, not at its end
  get        a request without a body is picked for
  spoof      a destination header the client sends itself is overwritten
  parallel   120 requests at once are each served by the pod picked
  subset     requests on the listeners that allow only some endpoints go
             to those only, and are refused 503 when none is a pod
  limit      (picker started with --pod-limit 1 --max-wait 1) of five slow
             requests at once three are served and two refused with 429
  refused=STATUS,CODE
             a request is refused with STATUS and `giong-error: CODE`

Prints one line per check and exits 1 if any failed. Standard library only.
"""

import hashlib
import http.client
import json
import sys
import threading
import time

PORT, POD_PORT = int(sys.argv[1]), int(sys.argv[2])
CHECKS = sys.argv[3:]
failed = []


def request(body, port=PORT, headers=None, chunked=False, method="POST", path="/v1/chat/completions"):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
    fields = {"content-type": "application/json"}
    fields.update(headers or {})
    if chunked:
        pieces = (body[at:at + 7000] for at in range(0, len(body), 7000))
        connection.request(method, path, body=pieces, headers=fields, encode_chunked=True)
    else:
        connection.request(method, path, body=body, headers=fields)
    response = connection.getresponse()
    data = response.read()
    connection.close()
    return response.status, {k.lower(): v for k, v in response.getheaders()}, data


def said(status, data):
    """What the pod answered, or nothing for an answer that is not a pod's."""
    try:
        return json.loads(data) if status == 200 else {}
    except ValueError:
        return {}


def chat(system, turns):
    messages = [{"role": "system", "content": system}]
    for number, text in enumerate(turns):
        messages.append({"role": "user" if number % 2 == 0 else "assistant", "content": text})
    return json.dumps({"model": "qwen", "messages": messages}).encode()


def check(name, passed, detail=""):
    print(("ok    " if passed else "FAIL  ") + name + (": " + detail if detail else ""))
    if not passed:
        failed.append(name)


def picked():
    status, _, data = request(chat("You answer briefly. " * 8, ["hello"]))
    pod = said(status, data)
    first = pod.get("told", "").split(",")[0]
    check("the pod that answers is the first the picker named",
          bool(first) and first == pod.get("me"), f"{status} {data[:120]!r}")


def affinity():
    homes, moved = {}, 0
    for conversation in range(24):
        system = f"You are assistant number {conversation} of a long test. " * 12
        turns = []
        for turn in range(4):
            turns.append(f"question {turn} of conversation {conversation}")
            status, _, data = request(chat(system, turns))
            pod = said(status, data).get("me", str(status))
            turns.append(f"answer {turn}")
            if homes.setdefault(conversation, pod) != pod:
                moved += 1
    pods = sorted(set(homes.values()))
    check("a conversation stays on its pod", moved == 0, f"{moved} turns moved")
    check("conversations are spread over the pods", len(pods) == 3, f"{pods}")


def bodies():
    for size in [1, 1000, 61_999, 62_000, 62_001, 124_000, 200_000, 1_000_000, 5_000_000]:
        body = b"x" * size
        if size > 40:
            body = b'{"model":"qwen","prompt":"' + b"a" * (size - 28) + b'"}'
        for chunked in (False, True):
            status, _, data = request(body, chunked=chunked)
            pod = said(status, data)
            whole = pod.get("sha256") == hashlib.sha256(body).hexdigest() and pod.get("bytes") == len(body)
            check(f"a body of {len(body)} bytes{' in chunks' if chunked else ''} arrives whole", whole,
                  "" if whole else f"{status} {data[:160]!r}")


def stream():
    connection = http.client.HTTPConnection("127.0.0.1", PORT, timeout=60)
    body = json.dumps({"model": "qwen", "stream": True, "messages": [{"role": "user", "content": "count"}]})
    connection.request("POST", "/v1/chat/completions", body=body.encode(),
                       headers={"content-type": "application/json"})
    response = connection.getresponse()
    times, events = [], b""
    while True:
        piece = response.read1(65536)
        if not piece:
            break
        times.append(time.monotonic())
        events += piece
    connection.close()
    count = events.count(b"data: ")
    spread = times[-1] - times[0] if times else 0
    # The pod sends five events over 200 ms.
    check("a streamed answer arrives event by event",
          response.status == 200 and count == 5 and spread > 0.1,
          f"{response.status}, {count} events over {spread:.2f} s in {len(times)} reads")


def get():
    status, _, data = request(None, method="GET", path="/v1/models")
    pod = said(status, data)
    first = pod.get("told", "").split(",")[0]
    check("a request without a body is picked for", bool(first) and first == pod.get("me"), f"{status}")


def spoof():
    status, _, data = request(chat("You answer briefly. " * 8, ["hello"]),
                              headers={"x-gateway-destination-endpoint": "127.0.0.9:1"})
    told = said(status, data).get("told", "")
    check("a destination header the client sends is overwritten",
          bool(told) and "127.0.0.9" not in told, f"{status} {told}")


def parallel():
    answers = []

    def one(number):
        status, _, data = request(chat(f"Parallel system prompt number {number % 6}. " * 10, [f"q{number}"]))
        pod = said(status, data)
        answers.append((status, pod.get("me"), pod.get("told", "").split(",")[0]))

    threads = [threading.Thread(target=one, args=(number,)) for number in range(120)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    wrong = [a for a in answers if a[0] != 200 or a[1] != a[2]]
    check("120 requests at once are each served by the pod picked",
          not wrong and len(answers) == 120, f"{len(wrong)} wrong {wrong[:3]}")


def subset():
    third, first = f"127.0.0.3:{POD_PORT}", f"127.0.0.1:{POD_PORT}"
    for port, allowed, name in [(PORT + 1, {third}, "a list of one"),
                                (PORT + 2, {third, first}, "one string of two")]:
        seen = set()
        for number in range(30):
            # Prompts of this listener's own: one the picker has put on a
            # pod stays there while that pod is allowed.
            body = chat(f"Subset {port} system prompt number {number}. " * 10, ["q"])
            status, _, data = request(body, port=port)
            pod = said(status, data)
            seen.add(pod.get("me", str(status)))
            seen.update(pod.get("told", "none told").split(","))
        check(f"the proxy's subset ({name}) is all a request gets",
              seen == allowed, f"{sorted(seen)}")
    status, headers, data = request(chat("Subset system prompt. " * 10, ["q"]), port=PORT + 3)
    check("a subset with no pod of the pool is refused with 503",
          status == 503 and headers.get("giong-error") == "GIONG-E4402", f"{status} {data[:120]!r}")


def limit():
    answers = []

    def one(number):
        body = json.dumps({"model": "qwen", "slow": True, "prompt": f"p{number}"}).encode()
        status, headers, _ = request(body)
        answers.append((status, headers.get("giong-error"), headers.get("retry-after")))

    threads = [threading.Thread(target=one, args=(number,)) for number in range(5)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    served = [a for a in answers if a[0] == 200]
    refused = [a for a in answers if a == (429, "GIONG-E4404", "1")]
    check("pods at their limit serve one request each and refuse the rest with 429",
          len(served) == 3 and len(refused) == 2, f"{sorted(answers, key=str)}")


def refused(expected):
    want_status, want_code = expected.split(",")
    status, headers, data = request(chat("You answer briefly. " * 8, ["hello"]))
    code = headers.get("giong-error")
    body = {}
    try:
        body = json.loads(data)
    except ValueError:
        pass
    check(f"a request is refused with {want_status} and {want_code}",
          str(status) == want_status and code == want_code and headers.get("retry-after") == "1"
          and want_code in body.get("error", {}).get("message", ""),
          f"{status} {code} {data[:120]!r}")


KNOWN = {"picked": picked, "affinity": affinity, "bodies": bodies, "stream": stream, "get": get,
         "spoof": spoof, "parallel": parallel, "subset": subset, "limit": limit}
for name in CHECKS:
    if name.startswith("refused="):
        refused(name.split("=", 1)[1])
    elif name in KNOWN:
        KNOWN[name]()
    else:
        sys.exit(f"no check {name!r}")
sys.exit(1 if failed else 0)
