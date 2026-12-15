# giong-gateway routing, 2026-12-15T02:46Z

4 CPUs (Intel(R) Xeon(R) Processor @ 2.30GHz), kernel 6.18.44-fc-v1782.
4 engines x 4 slots keeping 16 prompts each, prefill 2500 us/KiB one at a time per engine, 20 tokens 5000 us apart; 24 agents, 8 turns, system prompt 24 KiB, 4 KiB per message, think 200 ms; 3 rounds of 30 s after 5 s.
Medians over rounds; times in ms.

| policy | answers | errors | cache hit | ttft mean | ttft p50 | ttft p90 | ttft p99 | answer p50 | answer p99 |
|---|---|---|---|---|---|---|---|---|---|
| prefix_affinity | 1996 | 0 | 76.0% | 59.7 | 31.8 | 141.1 | 261.2 | 133.7 | 362.2 |
| least_loaded | 1810 | 0 | 62.7% | 96.1 | 77.1 | 198.4 | 305.8 | 178.1 | 406.6 |
| round_robin | 1823 | 0 | 63.2% | 94.3 | 77.6 | 185.8 | 303.4 | 179.7 | 404.0 |
