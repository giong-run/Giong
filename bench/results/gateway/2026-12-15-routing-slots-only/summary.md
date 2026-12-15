# giong-gateway routing, 2026-12-15T02:52Z

4 CPUs (Intel(R) Xeon(R) Processor @ 2.30GHz), kernel 6.18.44-fc-v1782.
4 engines x 4 slots keeping 4 prompts each, prefill 2500 us/KiB one at a time per engine, 20 tokens 5000 us apart; 24 agents, 8 turns, system prompt 24 KiB, 4 KiB per message, think 200 ms; 3 rounds of 30 s after 5 s.
Medians over rounds; times in ms.

| policy | answers | errors | cache hit | ttft mean | ttft p50 | ttft p90 | ttft p99 | answer p50 | answer p99 |
|---|---|---|---|---|---|---|---|---|---|
| prefix_affinity | 1582 | 0 | 53.3% | 153.6 | 137.5 | 293.6 | 418.2 | 238.3 | 519.3 |
| least_loaded | 1505 | 0 | 49.1% | 177.6 | 157.3 | 343.2 | 461.1 | 258.2 | 562.5 |
| round_robin | 1513 | 0 | 49.5% | 175.1 | 152.3 | 338.9 | 481.0 | 253.4 | 582.0 |
