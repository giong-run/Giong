# giong-gateway epp beside the extension's picker, 2026-12-19T03:28Z

4 CPUs (Intel(R) Xeon(R) Processor @ 2.30GHz), kernel 6.18.44-fc-v3140, giong 3e618b36, Envoy 1.36.2 (one worker, CPU 1), picker on CPU 2, engines and the Kubernetes API on CPU 0, load on CPU 3. Medians of 3 rounds; times in ms unless said.

## What asking a picker costs

Mock engines that answer at once; 10 s a run after 3 s. `fixed` is 1000 requests a second (open loop), `max` as fast as answers come over 32 connections, `stream` 100 connections each reading one streamed answer of 50 events 20 ms apart after another. CPU is per answer.

| scenario | target | answers/s | errors | p50 | p99 | picker CPU | Envoy CPU |
|---|---|---|---|---|---|---|---|
| small_fixed | no picker (pods in turn) | 1005 | 0 | 0.32 | 0.72 |  | 146 us |
| small_fixed | giong-gateway epp | 1005 | 0 | 0.65 | 1.91 | 90 us | 395 us |
| small_fixed | the extension's epp 1.0.0 | 1005 | 0 | 0.78 | 2.28 | 339 us | 395 us |
| agent_fixed | no picker (pods in turn) | 1005 | 0 | 0.39 | 0.82 |  | 183 us |
| agent_fixed | giong-gateway epp | 1005 | 0 | 0.82 | 1.97 | 161 us | 450 us |
| agent_fixed | the extension's epp 1.0.0 | 1004 | 0 | 6.36 | 83.14 | 959 us | 344 us |
| small_max | no picker (pods in turn) | 19316 | 0 | 1.62 | 2.25 |  | 52 us |
| small_max | giong-gateway epp | 7314 | 0 | 4.37 | 5.23 | 16 us | 135 us |
| small_max | the extension's epp 1.0.0 | 4784 | 0 | 6.25 | 11.97 | 157 us | 144 us |
| agent_max | no picker (pods in turn) | 14533 | 0 | 2.26 | 2.83 |  | 69 us |
| agent_max | giong-gateway epp | 4571 | 0 | 6.99 | 8.36 | 68 us | 218 us |
| agent_max | the extension's epp 1.0.0 | 1023 | 0 | 31.40 | 51.26 | 922 us | 248 us |
| stream | no picker (pods in turn) | 100 | 0 | 1004.00 | 1023.95 |  | 1370 us |
| stream | giong-gateway epp | 100 | 0 | 1004.97 | 1024.68 | 460 us | 1980 us |
| stream | the extension's epp 1.0.0 | 100 | 0 | 1005.56 | 1013.11 | 2110 us | 2780 us |

The streamed answer: time to its first piece, and the gaps between pieces (the engine sends them 20 ms apart).

| target | first piece p50 | p99 | gap p50 | gap p99 |
|---|---|---|---|---|
| no picker (pods in turn) | 0.36 | 2.70 | 20.04 | 20.85 |
| giong-gateway epp | 1.50 | 11.94 | 20.04 | 21.52 |
| the extension's epp 1.0.0 | 1.84 | 13.91 | 20.04 | 21.83 |

The picker's resident memory: started and following the pool, before any load; after the five scenarios; its peak.

| target | idle | after | peak |
|---|---|---|---|
| giong-gateway epp | 7.0 MiB | 12.0 MiB | 12.7 MiB |
| the extension's epp 1.0.0 | 51.3 MiB | 59.9 MiB | 77.2 MiB |

## Where conversations go

Three engines of 4 slots, each keeping 16 prompts and reading what it does not hold at 2500 us per KiB, one read at a time; 20 events 5 ms apart. 18 agents, conversations of 8 turns over a shared system prompt of 24 KiB, 4 KiB per message, thinking 200 ms between turns; 30 s a run after 5 s, engines and picker fresh each run. `cache hit` is the share of all prompt bytes an engine already held; `waited` the requests that found every slot of their engine busy; `spread` the largest and smallest share of the requests one engine got.

| target | answers | errors | cache hit | first piece mean | p50 | p90 | p99 | answer p50 | p99 | waited | spread |
|---|---|---|---|---|---|---|---|---|---|---|---|
| no picker (pods in turn) | 1448 | 0 | 68.9% | 74.18 | 61.47 | 152.49 | 242.99 | 162.23 | 344.13 | 171 | 33% / 33% |
| giong-gateway epp | 1557 | 0 | 80.8% | 47.36 | 24.79 | 112.78 | 229.79 | 125.94 | 331.37 | 174 | 36% / 28% |
| giong-gateway epp, two of them | 1455 | 0 | 76.0% | 72.17 | 52.53 | 152.98 | 241.70 | 153.60 | 343.26 | 478 | 43% / 17% |
| the extension's epp 1.0.0 | 1329 | 0 | 65.0% | 109.88 | 93.09 | 227.17 | 370.65 | 194.03 | 471.57 | 238 | 34% / 33% |
