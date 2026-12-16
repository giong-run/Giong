"""One client for B10: streams answers from a real engine, directly or
through giong-gateway, one request at a time, and prints key=value lines.

    real_client.py ADDR API REQUESTS MAX_TOKENS PROMPT_WORDS SEED

API is openai (/v1/chat/completions) or anthropic (/v1/messages). Every
request has a prompt of its own (the seed and the request number start
it, so give each run a SEED of its own), so no engine serves it from its
prompt cache, and asks for exactly MAX_TOKENS tokens (ignore_eos). Prints
one line per request: ttft_us (to the first event with text), total_us,
and tokens_per_s over the answer after its first event with text
(MAX_TOKENS - 1 tokens: a token can decode to no text, so events are not
counted).
"""
import http.client
import json
import random
import sys
import time

addr, api, requests, max_tokens, words, seed = sys.argv[1:7]
host, port = addr.split(":")
requests, max_tokens, words, seed = int(requests), int(max_tokens), int(words), int(seed)
rng = random.Random(seed)
vocab = ["alpha", "river", "stone", "cloud", "green", "seven", "quiet", "metal",
         "light", "paper", "north", "glass", "storm", "bread", "music", "tiger"]

conn = http.client.HTTPConnection(host, int(port), timeout=600)
for n in range(requests):
    text = f"{seed} {n} " + " ".join(rng.choice(vocab) for _ in range(words))
    if api == "openai":
        path = "/v1/chat/completions"
        body = {"model": "m", "stream": True, "max_tokens": max_tokens, "ignore_eos": True,
                "messages": [{"role": "user", "content": text}]}
    else:
        path = "/v1/messages"
        body = {"model": "m", "stream": True, "max_tokens": max_tokens, "ignore_eos": True,
                "messages": [{"role": "user", "content": text}]}
    data = json.dumps(body).encode()
    start = time.perf_counter()
    conn.request("POST", path, data, {"content-type": "application/json",
                                      "anthropic-version": "2023-06-01"})
    resp = conn.getresponse()
    if resp.status != 200:
        print(f"error status={resp.status} body={resp.read()[:200]!r}", flush=True)
        sys.exit(1)
    first = None
    pieces = 0
    while True:
        line = resp.readline()
        if not line:
            break
        if not line.startswith(b"data:"):
            continue
        payload = line[5:].strip()
        if payload == b"[DONE]":
            break
        event = json.loads(payload)
        if api == "openai":
            choices = event.get("choices") or []
            has_text = bool(choices and (choices[0].get("delta") or {}).get("content"))
        else:
            has_text = event.get("type") == "content_block_delta"
        if has_text:
            pieces += 1
            if first is None:
                first = time.perf_counter()
        if api == "anthropic" and event.get("type") == "message_stop":
            break
    resp.read()
    end = time.perf_counter()
    rate = (max_tokens - 1) / (end - first) if first else 0.0
    print(f"n={n} ttft_us={(first - start) * 1e6:.0f} total_us={(end - start) * 1e6:.0f} "
          f"pieces={pieces} tokens_per_s={rate:.2f}", flush=True)
