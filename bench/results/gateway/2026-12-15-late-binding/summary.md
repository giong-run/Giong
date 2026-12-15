# giong-gateway late binding, 2026-12-15T08:25Z

4 CPUs (Intel(R) Xeon(R) Processor @ 2.30GHz), kernel 6.18.44-fc-v1782.
3 engines x 4 slots, the first 4 times slower; prefill 1000 us/KiB, 20 tokens 5000 us apart; 24 agents, 4 turns of 2 KiB, think 20 ms; 3 rounds of 30 s after 5 s.
Medians over rounds; times in ms. per engine: requests each engine got in the last round (slow one first).

| mode | answers | errors | ttft p50 | ttft p90 | ttft p99 | answer p50 | answer p99 | per engine |
|---|---|---|---|---|---|---|---|---|
| late_binding | 2433 | 0 | 138.0 | 167.7 | 200.4 | 240.9 | 601.5 | 322/1264/1266 |
| engine_queue_least_conn | 2438 | 0 | 101.4 | 417.2 | 497.0 | 203.1 | 899.7 | 326/1265/1271 |
| engine_queue_round_robin | 824 | 0 | 14.7 | 1959.8 | 2053.7 | 115.4 | 2454.4 | 341/341/340 |
