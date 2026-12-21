"""Checks the raw data of this folder: that giong_gateway_tokens_total moved by
the usage OpenAI sent with each answer, and where that usage stands in the
last event of the long streams.

    python3 check.py
"""
import glob
import json
import os
import re

HERE = os.path.dirname(os.path.abspath(__file__))


def tokens(path, model):
    line = r'giong_gateway_tokens_total\{model="%s",kind="(\w+)"\} (\S+)' % re.escape(model)
    return {kind: float(value) for kind, value in re.findall(line, open(path).read())}


def last_event(data):
    return [e for e in re.split(rb"\r?\n\r?\n", data) if b'"type":"response.completed"' in e][-1]


equal = different = 0
print("| model | case | input | cached | cache write | output | last event, bytes | usage starts, bytes from its end |")
print("|---|---|---|---|---|---|---|---|")
for path in sorted(glob.glob(HERE + "/*/*.response.*")):
    base, kind = path.rsplit(".response.", 1)
    model, case = base.split("/")[-2:]
    data = open(path, "rb").read()
    size = usage_at = "-"
    if kind == "sse":
        event = last_event(data)
        answer = json.loads(event[event.index(b"{"):])["response"]
        size, usage_at = len(event), len(event) - event.rindex(b'"usage"')
    else:
        answer = json.loads(data)
        if "usage" not in answer:
            continue  # the 404 of e-get-by-id
    usage = answer["usage"]
    details = usage["input_tokens_details"]
    cached = details["cached_tokens"]
    before, after = (tokens(f"{base}.metrics-{when}.txt", model) for when in ("before", "after"))
    moved = {k: after.get(k, 0) - before.get(k, 0) for k in ("input", "cached", "output")}
    sent = {"input": usage["input_tokens"] - cached, "cached": cached, "output": usage["output_tokens"]}
    if moved == sent:
        equal += 1
    else:
        different += 1
        print(f"DIFFERENT {model} {case}: metrics {moved}, provider {sent}")
    print(f"| {model} | {case} | {usage['input_tokens']} | {cached} | {details['cache_write_tokens']} | "
          f"{usage['output_tokens']} | {size} | {usage_at} |")
print(f"\nmetrics equal to the provider's usage: {equal} answers, different: {different}")
