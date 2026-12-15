# giong-gateway overhead, 2026-12-15T02:39Z

4 CPUs (Intel(R) Xeon(R) Processor @ 2.30GHz), kernel 6.18.44-fc-v1782.
Mock on CPU 0, gateway on CPU 1 (1 worker each), load on CPUs 2-3.
4 rounds, 10 s per run after 2 s warm-up; streams are 50 events 20000 µs apart.
Medians over rounds; latency in µs.

| scenario | target | req/s | errors | p50 | p99 | p99.9 | first p50 | first p99 | gap p50 | gap p99 | gateway CPU µs/req |
|---|---|---|---|---|---|---|---|---|---|---|---|
| small_fixed | direct | 1005 | 0 | 82 | 207 | 1165 |  |  |  |  |  |
| small_fixed | gateway | 1005 | 0 | 170 | 432 | 1503 |  |  |  |  | 67.2 |
| agent_fixed | direct | 1005 | 0 | 114 | 272 | 1285 |  |  |  |  |  |
| agent_fixed | gateway | 1005 | 0 | 220 | 613 | 2246 |  |  |  |  | 90.5 |
| small_max | direct | 82502 | 0 | 389 | 482 | 774 |  |  |  |  |  |
| small_max | gateway | 45050 | 0 | 701 | 972 | 2104 |  |  |  |  | 22.1 |
| small_max | least_loaded | 46922 | 0 | 674 | 909 | 1779 |  |  |  |  | 21.1 |
| agent_max | direct | 33420 | 0 | 958 | 1330 | 2384 |  |  |  |  |  |
| agent_max | gateway | 18382 | 0 | 1714 | 2782 | 4208 |  |  |  |  | 53.8 |
| agent_max | least_loaded | 19550 | 0 | 1625 | 2550 | 4176 |  |  |  |  | 50.7 |
| openai_stream | direct | 100 | 0 | 1003608 | 1005333 | 1005669 | 137 | 547 | 20042 | 20864 |  |
| openai_stream | gateway | 100 | 0 | 1004680 | 1007140 | 1007310 | 746 | 2109 | 20060 | 20898 | 955.0 |
| anthropic_stream | direct | 100 | 0 | 1003983 | 1008060 | 1010074 | 147 | 688 | 20043 | 20875 |  |
| anthropic_stream | gateway | 100 | 0 | 1004642 | 1007970 | 1008319 | 677 | 1880 | 20052 | 20930 | 945.0 |
| anthropic_stream | translated | 100 | 0 | 1004800 | 1008697 | 1009274 | 601 | 1960 | 20062 | 20947 | 1100.0 |
| streams_1000 | direct | 901 | 0 | 1014486 | 1021174 | 1023256 | 1206 | 4197 | 20210 | 22274 |  |
| streams_1000 | gateway | 901 | 0 | 1019014 | 1034900 | 1038140 | 7110 | 37566 | 20168 | 25807 | 900.0 |
| msg_fixed | direct | 1005 | 0 | 78 | 216 | 885 |  |  |  |  |  |
| msg_fixed | gateway | 1005 | 0 | 166 | 410 | 1318 |  |  |  |  | 65.7 |
| msg_fixed | translated | 1005 | 0 | 178 | 462 | 2035 |  |  |  |  | 82.1 |
| msg_agent_max | direct | 29641 | 0 | 1068 | 1781 | 2876 |  |  |  |  |  |
| msg_agent_max | gateway | 16614 | 0 | 1956 | 3132 | 4354 |  |  |  |  | 59.5 |
| msg_agent_max | translated | 7045 | 0 | 4636 | 6727 | 8310 |  |  |  |  | 140.8 |
| msg_agent_max | least_loaded | 18133 | 0 | 1774 | 2650 | 4231 |  |  |  |  | 54.5 |

Added by the gateway (median of gateway minus median of direct), by translation (translated minus gateway), and by prefix routing (gateway minus least_loaded):

- small_fixed: p50 +87 µs, p99 +224 µs
- agent_fixed: p50 +106 µs, p99 +342 µs
- small_max: p50 +312 µs, p99 +490 µs, throughput 0.55x of direct
- small_max, routed by prompt prefix rather than least loaded: p50 +28 µs, p99 +62 µs, CPU +0.9 µs/request, throughput 0.96x of least_loaded
- agent_max: p50 +756 µs, p99 +1452 µs, throughput 0.55x of direct
- agent_max, routed by prompt prefix rather than least loaded: p50 +89 µs, p99 +232 µs, CPU +3.1 µs/request, throughput 0.94x of least_loaded
- openai_stream: p50 +1072 µs, p99 +1807 µs, first piece p50 +608 µs, p99 +1562 µs, gap p99 +35 µs
- anthropic_stream: p50 +659 µs, p99 -91 µs, first piece p50 +530 µs, p99 +1192 µs, gap p99 +56 µs
- anthropic_stream, translated rather than passed through: p50 +158 µs, p99 +728 µs, CPU +155.0 µs/request, first piece p50 -76 µs, gap p99 +16 µs
- streams_1000: p50 +4529 µs, p99 +13727 µs, first piece p50 +5903 µs, p99 +33369 µs, gap p99 +3534 µs
- msg_fixed: p50 +87 µs, p99 +194 µs
- msg_fixed, translated rather than passed through: p50 +12 µs, p99 +51 µs, CPU +16.4 µs/request
- msg_agent_max: p50 +888 µs, p99 +1352 µs, throughput 0.56x of direct
- msg_agent_max, translated rather than passed through: p50 +2680 µs, p99 +3594 µs, CPU +81.4 µs/request, throughput 0.42x of passthrough
- msg_agent_max, routed by prompt prefix rather than least loaded: p50 +182 µs, p99 +482 µs, CPU +4.9 µs/request, throughput 0.92x of least_loaded

Gateway memory: 4.4 MiB resident idle, 23.6 MiB peak after a round (VmHWM).
