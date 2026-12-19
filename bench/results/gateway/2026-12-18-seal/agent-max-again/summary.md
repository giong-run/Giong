# giong-gateway overhead, 2026-12-18T23:28Z

4 CPUs (Intel(R) Xeon(R) Processor @ 2.30GHz), kernel 6.18.44-fc-v3140.
Mock on CPU 0, gateway on CPU 1 (1 worker each), load on CPUs 2-3.
5 rounds, 10 s per run after 2 s warm-up; streams are 50 events 20000 µs apart.
Medians over rounds; latency in µs.

| scenario | target | req/s | errors | p50 | p99 | p99.9 | first p50 | first p99 | gap p50 | gap p99 | gateway CPU µs/req |
|---|---|---|---|---|---|---|---|---|---|---|---|
| agent_max | direct | 24767 | 0 | 1295 | 1612 | 2237 |  |  |  |  |  |
| agent_max | gateway | 19212 | 0 | 1745 | 2346 | 3192 |  |  |  |  | 51.8 |
| agent_max | least_loaded | 20774 | 0 | 1505 | 2285 | 3725 |  |  |  |  | 47.8 |
| agent_max | receipts | 14216 | 0 | 2340 | 3357 | 6996 |  |  |  |  | 70.1 |
| agent_max | keyed | 18462 | 0 | 1792 | 2461 | 3629 |  |  |  |  | 53.8 |
| agent_max | sealed | 18953 | 0 | 1712 | 2416 | 3320 |  |  |  |  | 52.3 |

Added by the gateway (median of gateway minus median of direct), by translation (translated minus gateway), by prefix routing (gateway minus least_loaded), by signed receipts (receipts minus gateway), and by the seal and the key vault (sealed minus keyed):

- agent_max: p50 +450 µs, p99 +734 µs, throughput 0.78x of direct
- agent_max, routed by prompt prefix rather than least loaded: p50 +240 µs, p99 +61 µs, CPU +4.0 µs/request, throughput 0.92x of least_loaded
- agent_max, with signed receipts: p50 +595 µs, p99 +1011 µs, CPU +18.3 µs/request, throughput 0.74x of no receipts
- agent_max, sealed with the engine's key in the vault rather than unsealed with it in the configuration: p50 -80 µs, p99 -45 µs, CPU -1.5 µs/request, throughput 1.03x of unsealed

Gateway memory: 4.7 MiB resident idle, 13.3 MiB peak after a round (VmHWM).

## Why this run

The first run of this folder had `keyed` at 0.88x of `gateway` on this row (18,771 against 21,236 requests a second, lower in all 5 rounds). This is that row alone again, `ONLY='^agent_max$' ROUNDS=5`, on the commit that added the endurance bench: 18,462 against 19,212, 0.96x, `keyed` lower in 4 of the 5 rounds and +2.0 µs of CPU a request. `gateway` alone moves from 18.2k to 21.5k between rounds here, so the two runs agree on the direction and not on the size.
