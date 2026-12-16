# Slot freed after a client goes away (B8)

date=2026-12-16T05:40Z kernel=6.18.44-fc-v2641 cpus=4; cpu=Intel(R) Xeon(R) Processor @ 2.30GHz; model=qwen3-0.6b-shape-q8_0.gguf bytes=639442656; llama_server=version: 1.1.1-dev (build 1, commit 96ffc68); giong=5c9926b6

Times in ms, over every request.

| API | path | requests | still busy after 30 s | p50 | p90 | max |
|---|---|---|---|---|---|---|
| openai | direct | 30 | 0 | 64.8 | 75.4 | 80.0 |
| openai | gateway | 30 | 0 | 95.9 | 108.3 | 141.9 |
| anthropic | direct | 30 | 0 | 64.9 | 73.8 | 76.5 |
| anthropic | gateway | 30 | 0 | 93.1 | 116.6 | 117.9 |
