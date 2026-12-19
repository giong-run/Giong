# giong-gateway epp beside the extension's picker, 2026-12-19T03:47Z

4 CPUs (Intel(R) Xeon(R) Processor @ 2.30GHz), kernel 6.18.44-fc-v3140, giong 3e618b36, Envoy 1.36.2 (one worker, CPU 1), picker on CPU 2, engines and the Kubernetes API on CPU 0, load on CPU 3. Medians of 3 rounds; times in ms unless said.

## Where conversations go

Three engines of 4 slots, each keeping 16 prompts and reading what it does not hold at 2500 us per KiB, one read at a time; 20 events 5 ms apart. 18 agents, conversations of 8 turns over a shared system prompt of 2 KiB, 4 KiB per message, thinking 200 ms between turns; 30 s a run after 5 s, engines and picker fresh each run. `cache hit` is the share of all prompt bytes an engine already held; `waited` the requests that found every slot of their engine busy; `spread` the largest and smallest share of the requests one engine got.

| target | answers | errors | cache hit | first piece mean | p50 | p90 | p99 | answer p50 | p99 | waited | spread |
|---|---|---|---|---|---|---|---|---|---|---|---|
| no picker (pods in turn) | 1463 | 0 | 49.4% | 70.70 | 55.91 | 149.92 | 245.72 | 156.63 | 346.52 | 140 | 33% / 33% |
| giong-gateway epp | 1552 | 0 | 68.3% | 48.41 | 24.22 | 112.73 | 204.84 | 125.10 | 305.57 | 175 | 37% / 28% |
| giong-gateway epp, two of them | 1473 | 0 | 61.0% | 67.66 | 51.52 | 145.98 | 240.12 | 152.36 | 340.87 | 513 | 43% / 15% |
| the extension's epp 1.0.0 | 1602 | 0 | 73.1% | 37.75 | 23.64 | 75.15 | 161.33 | 124.78 | 262.00 | 163 | 34% / 33% |
