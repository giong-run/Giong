# giong-gateway overhead, 2026-12-18T16:42Z

4 CPUs (Intel(R) Xeon(R) Processor @ 2.30GHz), kernel 6.18.44-fc-v2836.
Mock on CPU 0, gateway on CPU 1 (1 worker each), load on CPUs 2-3.
5 rounds, 10 s per run after 2 s warm-up; streams are 50 events 20000 µs apart.
Medians over rounds; latency in µs.

| scenario | target | req/s | errors | p50 | p99 | p99.9 | first p50 | first p99 | gap p50 | gap p99 | gateway CPU µs/req |
|---|---|---|---|---|---|---|---|---|---|---|---|
| small_fixed | direct | 1005 | 0 | 65 | 178 | 763 |  |  |  |  |  |
| small_fixed | gateway | 1005 | 0 | 139 | 350 | 1401 |  |  |  |  | 50.7 |
| small_fixed | receipts | 1005 | 0 | 135 | 362 | 1429 |  |  |  |  | 54.7 |
| agent_fixed | direct | 1005 | 0 | 103 | 258 | 709 |  |  |  |  |  |
| agent_fixed | gateway | 1005 | 0 | 198 | 499 | 1884 |  |  |  |  | 81.6 |
| agent_fixed | receipts | 1005 | 0 | 221 | 468 | 1690 |  |  |  |  | 99.5 |
| small_max | direct | 85646 | 0 | 372 | 436 | 631 |  |  |  |  |  |
| small_max | gateway | 46672 | 0 | 673 | 818 | 1170 |  |  |  |  | 21.2 |
| small_max | least_loaded | 47528 | 0 | 672 | 794 | 1173 |  |  |  |  | 20.8 |
| small_max | receipts | 44900 | 0 | 686 | 1116 | 5112 |  |  |  |  | 22.1 |
| agent_max | direct | 24895 | 0 | 1281 | 1788 | 2485 |  |  |  |  |  |
| agent_max | gateway | 18928 | 0 | 1757 | 2369 | 3477 |  |  |  |  | 52.5 |
| agent_max | least_loaded | 20054 | 0 | 1577 | 2222 | 3127 |  |  |  |  | 48.9 |
| agent_max | receipts | 13887 | 0 | 2363 | 3547 | 6709 |  |  |  |  | 71.7 |
| openai_stream | direct | 100 | 0 | 1003663 | 1008390 | 1008496 | 184 | 697 | 20041 | 20852 |  |
| openai_stream | gateway | 100 | 0 | 1003725 | 1007388 | 1007509 | 730 | 1625 | 20041 | 20825 | 780.0 |
| openai_stream | receipts | 100 | 0 | 1003587 | 1005787 | 1006554 | 720 | 1751 | 20039 | 20816 | 800.0 |

Added by the gateway (median of gateway minus median of direct), by translation (translated minus gateway), and by prefix routing (gateway minus least_loaded):

- small_fixed: p50 +74 µs, p99 +172 µs
- small_fixed, with signed receipts: p50 -4 µs, p99 +12 µs, CPU +4.0 µs/request
- agent_fixed: p50 +95 µs, p99 +241 µs
- agent_fixed, with signed receipts: p50 +23 µs, p99 -31 µs, CPU +17.9 µs/request
- small_max: p50 +301 µs, p99 +382 µs, throughput 0.54x of direct
- small_max, routed by prompt prefix rather than least loaded: p50 +1 µs, p99 +24 µs, CPU +0.4 µs/request, throughput 0.98x of least_loaded
- small_max, with signed receipts: p50 +13 µs, p99 +298 µs, CPU +0.9 µs/request, throughput 0.96x of no receipts
- agent_max: p50 +476 µs, p99 +581 µs, throughput 0.76x of direct
- agent_max, routed by prompt prefix rather than least loaded: p50 +180 µs, p99 +147 µs, CPU +3.6 µs/request, throughput 0.94x of least_loaded
- agent_max, with signed receipts: p50 +606 µs, p99 +1178 µs, CPU +19.2 µs/request, throughput 0.73x of no receipts
- openai_stream: p50 +62 µs, p99 -1002 µs, first piece p50 +546 µs, p99 +928 µs, gap p99 -27 µs
- openai_stream, with signed receipts: p50 -138 µs, p99 -1601 µs, CPU +20.0 µs/request

Gateway memory: 4.6 MiB resident idle, 13.4 MiB peak after a round (VmHWM).
