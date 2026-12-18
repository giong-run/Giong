# giong-gateway overhead, 2026-12-18T18:29Z

4 CPUs (Intel(R) Xeon(R) Processor @ 2.30GHz), kernel 6.18.44-fc-v2836.
Mock on CPU 0, gateway on CPU 1 (1 worker each), load on CPUs 2-3.
5 rounds, 10 s per run after 2 s warm-up; streams are 50 events 20000 µs apart.
Medians over rounds; latency in µs.

| scenario | target | req/s | errors | p50 | p99 | p99.9 | first p50 | first p99 | gap p50 | gap p99 | gateway CPU µs/req |
|---|---|---|---|---|---|---|---|---|---|---|---|
| small_fixed | direct | 1005 | 0 | 58 | 164 | 867 |  |  |  |  |  |
| small_fixed | gateway | 1005 | 0 | 126 | 316 | 1214 |  |  |  |  | 52.7 |
| small_fixed | receipts | 1005 | 0 | 127 | 355 | 1289 |  |  |  |  | 53.7 |
| agent_fixed | direct | 1005 | 0 | 92 | 220 | 773 |  |  |  |  |  |
| agent_fixed | gateway | 1005 | 0 | 179 | 482 | 1556 |  |  |  |  | 77.6 |
| agent_fixed | receipts | 1005 | 0 | 205 | 456 | 1280 |  |  |  |  | 102.5 |
| small_max | direct | 89375 | 0 | 358 | 418 | 624 |  |  |  |  |  |
| small_max | gateway | 47466 | 0 | 668 | 821 | 1493 |  |  |  |  | 20.9 |
| small_max | least_loaded | 47814 | 0 | 668 | 798 | 1190 |  |  |  |  | 20.8 |
| small_max | receipts | 44113 | 0 | 693 | 1040 | 4990 |  |  |  |  | 22.5 |
| agent_max | direct | 24598 | 0 | 1301 | 1664 | 2323 |  |  |  |  |  |
| agent_max | gateway | 22126 | 0 | 1431 | 2118 | 2877 |  |  |  |  | 44.7 |
| agent_max | least_loaded | 21226 | 0 | 1530 | 2079 | 3017 |  |  |  |  | 46.8 |
| agent_max | receipts | 14097 | 0 | 2307 | 3358 | 6770 |  |  |  |  | 70.6 |
| openai_stream | direct | 100 | 0 | 1003546 | 1007339 | 1008477 | 182 | 958 | 20039 | 20871 |  |
| openai_stream | gateway | 100 | 0 | 1003385 | 1006978 | 1007572 | 832 | 2320 | 20039 | 20772 | 730.0 |
| openai_stream | receipts | 100 | 0 | 1003618 | 1005849 | 1005949 | 745 | 2367 | 20038 | 20770 | 770.0 |

Added by the gateway (median of gateway minus median of direct), by translation (translated minus gateway), and by prefix routing (gateway minus least_loaded):

- small_fixed: p50 +68 µs, p99 +152 µs
- small_fixed, with signed receipts: p50 +1 µs, p99 +39 µs, CPU +1.0 µs/request
- agent_fixed: p50 +87 µs, p99 +262 µs
- agent_fixed, with signed receipts: p50 +26 µs, p99 -26 µs, CPU +24.9 µs/request
- small_max: p50 +310 µs, p99 +403 µs, throughput 0.53x of direct
- small_max, routed by prompt prefix rather than least loaded: p50 +0 µs, p99 +23 µs, CPU +0.1 µs/request, throughput 0.99x of least_loaded
- small_max, with signed receipts: p50 +25 µs, p99 +219 µs, CPU +1.6 µs/request, throughput 0.93x of no receipts
- agent_max: p50 +130 µs, p99 +454 µs, throughput 0.90x of direct
- agent_max, routed by prompt prefix rather than least loaded: p50 -99 µs, p99 +39 µs, CPU -2.1 µs/request, throughput 1.04x of least_loaded
- agent_max, with signed receipts: p50 +876 µs, p99 +1240 µs, CPU +25.9 µs/request, throughput 0.64x of no receipts
- openai_stream: p50 -161 µs, p99 -361 µs, first piece p50 +650 µs, p99 +1362 µs, gap p99 -99 µs
- openai_stream, with signed receipts: p50 +233 µs, p99 -1129 µs, CPU +40.0 µs/request

Gateway memory: 4.6 MiB resident idle, 12.8 MiB peak after a round (VmHWM).
