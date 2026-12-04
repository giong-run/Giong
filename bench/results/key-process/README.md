# Key process: what keeping the private key out of the server costs

`bench/key-process.sh` on a 4-vCPU cloud VM (see `machine.txt`): giong-tls with the
certificate's private key in the server (`Certificates::from_pem`, stack `giong`) against the
key in a sealed key process (`Certificates::from_pem_isolated`, stack `giong-isolated`).
Raw rows: `raw.tsv` (15 rounds), `throughput.tsv` (5 rounds); medians: `summary.tsv`;
memory and start-up: `memory.txt`.

## Per connection

Client and server on one thread over loopback, connect + handshake + one byte each way +
close, 1,000 connections per run; wall-clock µs per connection, median of 15 rounds.
"1 core": everything, the key process included, pinned to one CPU. "all cores": the
kernel wakes the key process on another, idle CPU.

| key | pinning | in the server | key process | change |
|---|---|---:|---:|---:|
| ECDSA P-256 | 1 core | 378.2 | 389.3 | +11.1 µs (+2.9%) |
| ECDSA P-256 | all cores | 381.2 | 432.4 | +51.2 µs (+13.4%) |
| Ed25519 | 1 core | 347.3 | 357.5 | +10.2 µs (+2.9%) |
| Ed25519 | all cores | 347.5 | 399.5 | +52.0 µs (+15.0%) |
| RSA-2048 | 1 core | 797.1 | 809.1 | +12.0 µs (+1.5%) |
| RSA-2048 | all cores | 797.9 | 863.1 | +65.2 µs (+8.2%) |
| ECDSA P-256, resumed | all cores | 247.9 | 247.3 | none (no signature) |

CPU time per connection (process + reaped key process) moves with the wall time: +3.3%
(P-256, 1 core), +12.2% (P-256, all cores).

## Throughput

A server on one thread pinned to one CPU, its key process pinned with it, loaded from
the other three CPUs (3 threads x 4 tasks of back-to-back new connections), 10 s per run,
ECDSA P-256, full handshakes per second:

| | median | runs |
|---|---:|---|
| key in the server | 6,805 | 6,746 6,797 6,805 6,875 6,900 |
| key process | 6,553 (-3.7%) | 6,465 6,514 6,553 6,553 6,628 |

## Reading it

- One full handshake = one signature = one request and one reply on a `SOCK_SEQPACKET`
  socket. On a shared core that round trip costs 10-12 µs, whatever the key type.
- Waking the key process on an idle core cost about 50-65 µs on this VM: an idle virtual
  CPU is slow to wake. Under load the key process's threads do not sit idle; bare metal
  was not available to measure.
- Resumed handshakes do not sign and cost the same.
- valgrind does not follow the key process, so there are no instruction counts here.
