# giong-gateway overhead, 2026-12-14T14:51Z

4 CPUs (Intel(R) Xeon(R) Processor @ 2.10GHz), kernel 6.18.44-fc-v1607.
Mock on CPU 0, gateway on CPU 1 (1 worker each), load on CPUs 2-3.
5 rounds, 10 s per run after 2 s warm-up; streams are 50 events 20000 µs apart.
Medians over rounds; latency in µs.

| scenario | target | req/s | errors | p50 | p99 | p99.9 | first p50 | first p99 | gap p50 | gap p99 | gateway CPU µs/req |
|---|---|---|---|---|---|---|---|---|---|---|---|
| small_fixed | direct | 1005 | 0 | 123 | 706 | 2418 |  |  |  |  |  |
| small_fixed | gateway | 1005 | 0 | 273 | 1453 | 4468 |  |  |  |  | 84.6 |
| agent_fixed | direct | 1005 | 0 | 166 | 866 | 3010 |  |  |  |  |  |
| agent_fixed | gateway | 1005 | 0 | 341 | 2406 | 9763 |  |  |  |  | 120.4 |
| small_max | direct | 89501 | 0 | 329 | 639 | 1654 |  |  |  |  |  |
| small_max | gateway | 42863 | 0 | 685 | 1263 | 3676 |  |  |  |  | 23.0 |
| agent_max | direct | 24965 | 0 | 1163 | 2886 | 4301 |  |  |  |  |  |
| agent_max | gateway | 17437 | 0 | 1782 | 3473 | 6899 |  |  |  |  | 53.4 |
| openai_stream | direct | 100 | 0 | 1005339 | 1011967 | 1012120 | 296 | 1482 | 20075 | 21221 |  |
| openai_stream | gateway | 100 | 0 | 1006716 | 1011768 | 1012391 | 1053 | 3465 | 20082 | 21931 | 1010.0 |
| anthropic_stream | direct | 100 | 0 | 1005754 | 1011291 | 1012475 | 303 | 2220 | 20080 | 21282 |  |
| anthropic_stream | gateway | 100 | 0 | 1006008 | 1010908 | 1011103 | 781 | 2525 | 20077 | 21711 | 1010.0 |
| streams_1000 | direct | 900 | 0 | 1019873 | 1030681 | 1033786 | 2314 | 8987 | 20208 | 24301 |  |
| streams_1000 | gateway | 900 | 0 | 1026359 | 1063719 | 1065928 | 11694 | 62964 | 20268 | 32876 | 848.9 |

Added by the gateway (median of gateway minus median of direct):

- small_fixed: p50 +150 µs, p99 +747 µs
- agent_fixed: p50 +175 µs, p99 +1540 µs
- small_max: p50 +356 µs, p99 +624 µs, throughput 0.48x of direct
- agent_max: p50 +619 µs, p99 +587 µs, throughput 0.70x of direct
- openai_stream: p50 +1377 µs, p99 -199 µs, first piece p50 +757 µs, p99 +1983 µs, gap p99 +710 µs
- anthropic_stream: p50 +254 µs, p99 -383 µs, first piece p50 +478 µs, p99 +305 µs, gap p99 +429 µs
- streams_1000: p50 +6486 µs, p99 +33038 µs, first piece p50 +9380 µs, p99 +53977 µs, gap p99 +8575 µs

Gateway memory: 4.0 MiB resident idle, 23.1 MiB peak after a round (VmHWM).
