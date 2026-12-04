# giong-quic on its own QUIC engine against quinn-proto

`bench/quic.sh 5 5` with `SERVERS="quinn giong-quic giong-native"`: the quinn client on Tokio
(CPUs 1-3) against each server pinned to CPU 0, on loopback in a 4 vCPU cloud VM (see
`env.txt`). `giong-quic` is the giong-quic crate on quinn-proto; `giong-native` is the same
binary with `GIONG_QUIC_ENGINE=native` (feature `unstable-native-quic`). `raw.csv` has every
round, `summary.txt` the medians.

| median of 5 rounds | quinn | giong-quic (quinn-proto) | giong-native |
|---|---|---|---|
| rr, req/s | 229,800 | 242,800 | 239,300 |
| rr, server µs per request | 4.19 | 3.99 | 3.99 |
| bulk, Gbit/s | 7.65 | 7.62 | 7.52 |
| bulk, server ns per KiB | 1,064 | 1,066 | 1,077 |
| bulk, p99 ms | 92 | 173 | 146 |

The native engine is level with quinn-proto: 1.4% fewer requests and 1.4% less bulk
throughput by median, inside the spread of the rounds (bulk 7.19-7.68 against 6.98-8.00
Gbit/s), with the same CPU per request and 1% more CPU per KiB.

`before-fixes.txt` is the same run before three fixes to the native engine, when its bulk
throughput was 4.24 Gbit/s (median 4.24, -41%): the congestion window stayed at its initial
12,000 bytes whenever a transmit found nothing it could send, the driver made a new send
buffer for every batch a shorter datagram ended and kept them all (about a million page
faults in a 6-second run, against 19,000 on quinn-proto), and every packet's records were
hashed with SipHash and allocated on their own.
