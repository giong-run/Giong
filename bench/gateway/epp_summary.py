#!/usr/bin/env python3
"""summary.md for bench/gateway-epp.sh, from its raw.txt and env.txt.

    epp_summary.py OUT

Medians over the rounds of each target and scenario.
"""

import statistics
import sys

out = sys.argv[1]
runs = [dict(kv.split("=", 1) for kv in line.split() if "=" in kv) for line in open(f"{out}/raw.txt") if line.strip()]
env = {}
for line in open(f"{out}/env.txt"):
    key = line.split("=", 1)[0]
    if key in ("cpu", "reference"):
        env[key] = line.split("=", 1)[1].strip()
    else:
        env.update(kv.split("=", 1) for kv in line.split() if "=" in kv)
NAMES = {
    "none": "no picker (pods in turn)",
    "giong": "giong-gateway epp",
    "giong2": "giong-gateway epp, two of them",
    "reference": "the extension's epp 1.0.0",
}
TARGETS = [t for t in NAMES if any(r["target"] == t for r in runs)]


def med(rows, key):
    return statistics.median(float(r.get(key, 0)) for r in rows)


def ms(rows, key):
    return f"{med(rows, key) / 1000:.2f}"


s = open(f"{out}/summary.md", "w")
s.write(f"# giong-gateway epp beside the extension's picker, {env['date']}\n\n")
s.write(f"{env['cpus']} CPUs ({env['cpu']}), kernel {env['kernel']}, giong {env['giong']}, Envoy {env['envoy']} "
        f"(one worker, CPU {env['envoy_cpu']}), picker on CPU {env['picker_cpu']}, engines and the Kubernetes API "
        f"on CPU {env['engine_cpu']}, load on CPU {env['load_cpus']}. Medians of {env['rounds']} rounds; "
        "times in ms unless said.\n")

cost = [r for r in runs if r["part"] == "cost"]
if cost:
    s.write(f"\n## What asking a picker costs\n\nMock engines that answer at once; {env['run_seconds']} s a run "
            f"after {env['warmup']} s. `fixed` is {env['rate']} requests a second (open loop), `max` as fast as "
            "answers come over 32 connections, `stream` 100 connections each reading one streamed answer of "
            f"{env['tokens']} events {int(env['gap_us']) / 1000:.0f} ms apart after another. CPU is per answer.\n\n")
    s.write("| scenario | target | answers/s | errors | p50 | p99 | picker CPU | Envoy CPU |\n|---|---|---|---|---|---|---|---|\n")
    for scenario in ["small_fixed", "agent_fixed", "small_max", "agent_max", "stream"]:
        for target in TARGETS:
            rows = [r for r in cost if r["scenario"] == scenario and r["target"] == target]
            if not rows:
                continue
            picker = "" if target == "none" else f"{med(rows, 'picker_cpu_us'):.0f} us"
            s.write(f"| {scenario} | {NAMES[target]} | {med(rows, 'rate'):.0f} | {med(rows, 'errors'):.0f} | "
                    f"{ms(rows, 'lat_p50')} | {ms(rows, 'lat_p99')} | {picker} | {med(rows, 'envoy_cpu_us'):.0f} us |\n")
    stream = [r for r in cost if r["scenario"] == "stream" and "gap_p99" in r]
    if stream:
        s.write("\nThe streamed answer: time to its first piece, and the gaps between pieces (the engine sends them "
                f"{int(env['gap_us']) / 1000:.0f} ms apart).\n\n| target | first piece p50 | p99 | gap p50 | gap p99 |\n|---|---|---|---|---|\n")
        for target in TARGETS:
            rows = [r for r in stream if r["target"] == target]
            if rows:
                s.write(f"| {NAMES[target]} | {ms(rows, 'ttfb_p50')} | {ms(rows, 'ttfb_p99')} | "
                        f"{ms(rows, 'gap_p50')} | {ms(rows, 'gap_p99')} |\n")
    memory = [r for r in runs if r["part"] == "memory"]
    if memory:
        s.write("\nThe picker's resident memory: started and following the pool, before any load; after the five "
                "scenarios; its peak.\n\n| target | idle | after | peak |\n|---|---|---|---|\n")
        for target in TARGETS:
            rows = [r for r in memory if r["target"] == target]
            if rows:
                mib = lambda key: f"{med(rows, key) / 1024:.1f} MiB"
                s.write(f"| {NAMES[target]} | {mib('idle_kb')} | {mib('after_kb')} | {mib('peak_kb')} |\n")

routing = [r for r in runs if r["part"] == "routing"]
if routing:
    s.write(f"\n## Where conversations go\n\nThree engines of {env['slots']} slots, each keeping {env['cache']} "
            f"prompts and reading what it does not hold at {env['prefill_us_per_kb']} us per KiB, one read at a time; "
            f"{env['routing_tokens']} events {int(env['routing_gap_us']) / 1000:.0f} ms apart. {env['agents']} agents, "
            f"conversations of {env['turns']} turns over a shared system prompt of {env['system_kb']} KiB, "
            f"{env['turn_kb']} KiB per message, thinking {env['think_ms']} ms between turns; {env['routing_seconds']} s "
            f"a run after {env['routing_warmup']} s, engines and picker fresh each run. `cache hit` is the share of "
            "all prompt bytes an engine already held; `waited` the requests that found every slot of their engine "
            "busy; `spread` the largest and smallest share of the requests one engine got.\n\n")
    s.write("| target | answers | errors | cache hit | first piece mean | p50 | p90 | p99 | answer p50 | p99 | waited | spread |\n")
    s.write("|---|---|---|---|---|---|---|---|---|---|---|---|\n")
    for target in TARGETS:
        rows = [r for r in routing if r["target"] == target]
        if not rows:
            continue
        hit = statistics.median(int(r["cached_bytes"]) / max(1, int(r["prompt_bytes"])) for r in rows)
        shares = []
        for r in rows:
            per = [int(n) for n in r["per_engine"].split(",")]
            shares.append((max(per) / max(1, sum(per)), min(per) / max(1, sum(per))))
        most, least = statistics.median(a for a, _ in shares), statistics.median(b for _, b in shares)
        s.write(f"| {NAMES[target]} | {med(rows, 'ok'):.0f} | {med(rows, 'errors'):.0f} | {hit:.1%} | "
                f"{ms(rows, 'ttft_mean')} | {ms(rows, 'ttft_p50')} | {ms(rows, 'ttft_p90')} | {ms(rows, 'ttft_p99')} | "
                f"{ms(rows, 'lat_p50')} | {ms(rows, 'lat_p99')} | {med(rows, 'waited_for_slot'):.0f} | "
                f"{most:.0%} / {least:.0%} |\n")
s.close()
print(open(f"{out}/summary.md").read())
