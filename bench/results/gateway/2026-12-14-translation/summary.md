# giong-gateway overhead, 2026-12-14T23:33Z

4 CPUs (Intel(R) Xeon(R) Processor @ 2.10GHz), kernel 6.18.44-fc-v1607.
Mock on CPU 0, gateway on CPU 1 (1 worker each), load on CPUs 2-3.
5 rounds, 10 s per run after 2 s warm-up; streams are 50 events 20000 µs apart.
Medians over rounds; latency in µs.

| scenario | target | req/s | errors | p50 | p99 | p99.9 | first p50 | first p99 | gap p50 | gap p99 | gateway CPU µs/req |
|---|---|---|---|---|---|---|---|---|---|---|---|
| small_fixed | direct | 1005 | 0 | 116 | 281 | 1181 |  |  |  |  |  |
| small_fixed | gateway | 1005 | 0 | 245 | 652 | 1857 |  |  |  |  | 77.6 |
| agent_fixed | direct | 1005 | 0 | 164 | 351 | 1354 |  |  |  |  |  |
| agent_fixed | gateway | 1005 | 0 | 325 | 770 | 2632 |  |  |  |  | 111.4 |
| small_max | direct | 90759 | 0 | 358 | 608 | 1411 |  |  |  |  |  |
| small_max | gateway | 45302 | 0 | 684 | 1066 | 2081 |  |  |  |  | 21.7 |
| agent_max | direct | 28364 | 0 | 1107 | 2047 | 3017 |  |  |  |  |  |
| agent_max | gateway | 20567 | 0 | 1552 | 2546 | 3750 |  |  |  |  | 47.3 |
| openai_stream | direct | 100 | 0 | 1005992 | 1009758 | 1010853 | 226 | 1108 | 20087 | 20887 |  |
| openai_stream | gateway | 100 | 0 | 1006087 | 1009322 | 1009542 | 739 | 2633 | 20085 | 21004 | 940.0 |
| anthropic_stream | direct | 100 | 0 | 1005073 | 1007940 | 1009226 | 180 | 1502 | 20076 | 20891 |  |
| anthropic_stream | gateway | 100 | 0 | 1005762 | 1009017 | 1009069 | 791 | 2060 | 20082 | 20979 | 830.0 |
| anthropic_stream | translated | 100 | 0 | 1005631 | 1008533 | 1009172 | 696 | 2051 | 20078 | 21060 | 1130.0 |
| streams_1000 | direct | 905 | 0 | 1014309 | 1021214 | 1022718 | 1281 | 4340 | 20206 | 22365 |  |
| streams_1000 | gateway | 912 | 0 | 1014638 | 1020717 | 1022280 | 3522 | 12931 | 20177 | 23987 | 787.1 |
| msg_fixed | direct | 1005 | 0 | 121 | 292 | 1140 |  |  |  |  |  |
| msg_fixed | gateway | 1005 | 0 | 264 | 604 | 1796 |  |  |  |  | 90.5 |
| msg_fixed | translated | 1005 | 0 | 264 | 739 | 2252 |  |  |  |  | 99.5 |
| msg_agent_max | direct | 25041 | 0 | 1233 | 2371 | 3548 |  |  |  |  |  |
| msg_agent_max | gateway | 17609 | 0 | 1792 | 3568 | 5328 |  |  |  |  | 54.4 |
| msg_agent_max | translated | 5972 | 0 | 5424 | 8332 | 10681 |  |  |  |  | 165.6 |

Added by the gateway (median of gateway minus median of direct), and by translation (translated minus gateway):

- small_fixed: p50 +129 µs, p99 +371 µs
- agent_fixed: p50 +161 µs, p99 +419 µs
- small_max: p50 +326 µs, p99 +458 µs, throughput 0.50x of direct
- agent_max: p50 +445 µs, p99 +499 µs, throughput 0.73x of direct
- openai_stream: p50 +95 µs, p99 -436 µs, first piece p50 +513 µs, p99 +1525 µs, gap p99 +117 µs
- anthropic_stream: p50 +689 µs, p99 +1077 µs, first piece p50 +611 µs, p99 +558 µs, gap p99 +88 µs
- anthropic_stream, translated rather than passed through: p50 -131 µs, p99 -484 µs, CPU +300.0 µs/request, first piece p50 -95 µs, gap p99 +81 µs
- streams_1000: p50 +329 µs, p99 -497 µs, first piece p50 +2241 µs, p99 +8591 µs, gap p99 +1622 µs
- msg_fixed: p50 +143 µs, p99 +312 µs
- msg_fixed, translated rather than passed through: p50 +0 µs, p99 +135 µs, CPU +9.0 µs/request
- msg_agent_max: p50 +559 µs, p99 +1197 µs, throughput 0.70x of direct
- msg_agent_max, translated rather than passed through: p50 +3632 µs, p99 +4764 µs, CPU +111.2 µs/request, throughput 0.34x of passthrough

Gateway memory: 4.3 MiB resident idle, 22.3 MiB peak after a round (VmHWM).
