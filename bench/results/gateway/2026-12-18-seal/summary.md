# giong-gateway overhead, 2026-12-18T20:42Z

4 CPUs (Intel(R) Xeon(R) Processor @ 2.30GHz), kernel 6.18.44-fc-v2836.
Mock on CPU 0, gateway on CPU 1 (1 worker each), load on CPUs 2-3.
5 rounds, 10 s per run after 2 s warm-up; streams are 50 events 20000 µs apart.
Medians over rounds; latency in µs.

| scenario | target | req/s | errors | p50 | p99 | p99.9 | first p50 | first p99 | gap p50 | gap p99 | gateway CPU µs/req |
|---|---|---|---|---|---|---|---|---|---|---|---|
| small_fixed | direct | 1005 | 0 | 57 | 157 | 1497 |  |  |  |  |  |
| small_fixed | gateway | 1005 | 0 | 128 | 321 | 1089 |  |  |  |  | 47.8 |
| small_fixed | receipts | 1005 | 0 | 119 | 356 | 943 |  |  |  |  | 47.8 |
| small_fixed | keyed | 1005 | 0 | 127 | 354 | 1768 |  |  |  |  | 50.7 |
| small_fixed | sealed | 1005 | 0 | 119 | 348 | 1169 |  |  |  |  | 46.8 |
| small_max | direct | 87319 | 0 | 365 | 430 | 578 |  |  |  |  |  |
| small_max | gateway | 46869 | 0 | 675 | 809 | 1256 |  |  |  |  | 21.2 |
| small_max | least_loaded | 48358 | 0 | 655 | 814 | 1298 |  |  |  |  | 20.5 |
| small_max | receipts | 44929 | 0 | 671 | 913 | 4914 |  |  |  |  | 22.1 |
| small_max | keyed | 46826 | 0 | 680 | 797 | 1105 |  |  |  |  | 21.2 |
| small_max | sealed | 45241 | 0 | 706 | 817 | 1212 |  |  |  |  | 22.0 |
| agent_max | direct | 25084 | 0 | 1277 | 1594 | 2286 |  |  |  |  |  |
| agent_max | gateway | 21236 | 0 | 1495 | 2172 | 2751 |  |  |  |  | 46.8 |
| agent_max | least_loaded | 20482 | 0 | 1626 | 2178 | 3137 |  |  |  |  | 48.4 |
| agent_max | receipts | 14185 | 0 | 2346 | 3283 | 6755 |  |  |  |  | 69.8 |
| agent_max | keyed | 18771 | 0 | 1785 | 2264 | 3086 |  |  |  |  | 53.0 |
| agent_max | sealed | 18870 | 0 | 1766 | 2293 | 2895 |  |  |  |  | 52.8 |
| openai_stream | direct | 100 | 0 | 1002769 | 1005627 | 1006109 | 203 | 689 | 20032 | 20801 |  |
| openai_stream | gateway | 100 | 0 | 1003255 | 1005742 | 1005973 | 769 | 1518 | 20034 | 20692 | 740.0 |
| openai_stream | receipts | 100 | 0 | 1003170 | 1007042 | 1007214 | 796 | 1528 | 20036 | 20774 | 740.0 |
| openai_stream | keyed | 100 | 0 | 1003209 | 1006104 | 1006443 | 889 | 1731 | 20033 | 20635 | 710.0 |
| openai_stream | sealed | 100 | 0 | 1003239 | 1004986 | 1005139 | 625 | 1463 | 20033 | 20732 | 730.0 |

Added by the gateway (median of gateway minus median of direct), by translation (translated minus gateway), by prefix routing (gateway minus least_loaded), by signed receipts (receipts minus gateway), and by the seal and the key vault (sealed minus keyed):

- small_fixed: p50 +71 µs, p99 +164 µs
- small_fixed, with signed receipts: p50 -9 µs, p99 +35 µs, CPU +0.0 µs/request
- small_fixed, sealed with the engine's key in the vault rather than unsealed with it in the configuration: p50 -8 µs, p99 -6 µs, CPU -3.9 µs/request
- small_max: p50 +310 µs, p99 +379 µs, throughput 0.54x of direct
- small_max, routed by prompt prefix rather than least loaded: p50 +20 µs, p99 -5 µs, CPU +0.7 µs/request, throughput 0.97x of least_loaded
- small_max, with signed receipts: p50 -4 µs, p99 +104 µs, CPU +0.9 µs/request, throughput 0.96x of no receipts
- small_max, sealed with the engine's key in the vault rather than unsealed with it in the configuration: p50 +26 µs, p99 +20 µs, CPU +0.8 µs/request, throughput 0.97x of unsealed
- agent_max: p50 +218 µs, p99 +578 µs, throughput 0.85x of direct
- agent_max, routed by prompt prefix rather than least loaded: p50 -131 µs, p99 -6 µs, CPU -1.6 µs/request, throughput 1.04x of least_loaded
- agent_max, with signed receipts: p50 +851 µs, p99 +1111 µs, CPU +23.0 µs/request, throughput 0.67x of no receipts
- agent_max, sealed with the engine's key in the vault rather than unsealed with it in the configuration: p50 -19 µs, p99 +29 µs, CPU -0.2 µs/request, throughput 1.01x of unsealed
- openai_stream: p50 +486 µs, p99 +115 µs, first piece p50 +566 µs, p99 +829 µs, gap p99 -109 µs
- openai_stream, with signed receipts: p50 -85 µs, p99 +1300 µs, CPU +0.0 µs/request
- openai_stream, sealed with the engine's key in the vault rather than unsealed with it in the configuration: p50 +30 µs, p99 -1118 µs, CPU +20.0 µs/request, first piece p50 -264 µs, gap p99 +97 µs

Gateway memory: 4.8 MiB resident idle, 13.0 MiB peak after a round (VmHWM).
