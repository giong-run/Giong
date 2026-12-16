# giong-gateway in front of llama.cpp (B10, CPU)

date=2026-12-16T05:11Z kernel=6.18.44-fc-v2641 cpus=4; cpu=Intel(R) Xeon(R) Processor @ 2.30GHz; model=qwen3-0.6b-shape-q8_0.gguf bytes=639442656; routing_model=qwen3-small-shape-q8_0.gguf bytes=115364864; llama_server=version: 1.1.1-dev (build 1, commit 96ffc68); giong=5c9926b6

## What the gateway adds to one engine

Medians over every answer; ttft in ms.

| API | ttft direct | ttft gateway | difference | tokens/s direct | tokens/s gateway | difference |
|---|---|---|---|---|---|---|
| openai | 584.2 | 577.4 | -6.8 | 34.20 | 34.17 | -0.1% |
| anthropic | 576.9 | 579.7 | +2.8 | 34.33 | 35.00 | +1.9% |

## Routing between two engines

Medians over rounds; times in ms.

| policy | answers | errors | prompt tokens read per answer | ttft p50 | ttft p90 | ttft p99 | answer p50 |
|---|---|---|---|---|---|---|---|
| prefix_affinity | 156 | 0 | 902 | 2292 | 4645 | 5331 | 3309 |
| least_loaded | 134 | 0 | 1103 | 2437 | 5816 | 8480 | 3603 |
| round_robin | 139 | 0 | 1047 | 2380 | 4930 | 8008 | 3613 |
