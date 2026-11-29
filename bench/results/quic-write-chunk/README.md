# giong-quic's `SendStream::write_chunk`: owned bytes sent without a copy

`bench/results/quic-send-path/` left one QUIC loss against quinn that the send path could
not close: bulk transfer. `perf record` put `memmove` at 22.7% of giong-quic's server
against 4.4% of quinn's, because `write_all(&[u8])` copies every answer into quinn-proto's
send buffer, while quinn's `write_chunk(Bytes)` hands quinn-proto the `Bytes` themselves (a
reference count). quinn writing from a slice (`quinn-copy`) was as slow as giong-quic.

This change adds `SendStream::write_chunk(Bytes)` to giong-quic. It goes through
quinn-proto's `SendStream::write_chunks`, which keeps the `Bytes` in the stream's send
buffer until the peer acknowledges them (a chunk larger than the window is split, without a
copy, and the rest waits). `write_all` and `write_chunk` share one poll loop
(`Shared::write_from` in `giong-quic/src/proto.rs`); `write_all` behaves exactly as before.

Machine: 4-vCPU cloud VM (Intel Xeon @ 2.10 GHz), Linux 6.18, rustc 1.97.0, 2026-11-29
([`env.txt`](env.txt)). Servers on CPUs 0-1, quinn's client (`bench/quic`) on 2-3, one
worker per server, all five servers interleaved in each of 5 rounds of 5 s:
[`vm-ab-raw.csv`](vm-ab-raw.csv), script [`ab.sh`](ab.sh) (run as
`ab.sh 5 5 "gq-base giong-quic giong-quic-chunk quinn quinn-copy" "bulk bulk1 rr" out.csv`).

- `gq-base`: `bench/quic/src/bin/server-giong-quic.rs` built on main (a51d257), `write_all`.
- `giong-quic`: the same server with this change, still `write_all`.
- `giong-quic-chunk`: the same server with `--chunk 1`: each 64 KiB piece of the answer
  handed over as `Bytes::from_static`, as `server-quinn` does.
- `quinn`: quinn 0.11 on Tokio, `write_chunk(Bytes)`; `quinn-copy`: quinn with `write_all`.

`bulk` is 4 connections each asking for 16 MiB answers one after another, `bulk1` one
connection, `rr` 8 connections × 16 streams with 100-byte answers.

## Bulk transfer (median of 5; min-max in brackets)

| case | metric | gq-base | giong-quic | **giong-quic-chunk** | quinn | quinn-copy |
|---|---|---:|---:|---:|---:|---:|
| `bulk` | Gbit/s | 6.12 | 6.25 | **8.35** (8.08-8.59) | 7.33 (6.98-7.73) | 5.77 |
| `bulk` | server ns CPU / KiB | 1,304 | 1,273 | **970** (938-1,004) | 1,109 (1,051-1,171) | 1,414 |
| `bulk1` | Gbit/s | 5.31 | 5.34 | 6.87 (5.96-7.38) | **7.25** (6.93-8.29) | 7.01 |
| `bulk1` | server ns CPU / KiB | 1,239 | 1,233 | **1,029** (983-1,185) | 1,072 (970-1,140) | 1,151 |
| `bulk1` | server CPU % | 79.4 | 81.0 | 87.6 | 97.0 | 97.4 |

- With four connections, `write_chunk` takes **24% less CPU per KiB than `write_all`**
  (970 against 1,273 ns) and **13% less than quinn** (1,109 ns), and sends **14% more
  Gbit/s than quinn** (8.35 against 7.33). The ranges do not overlap: giong-quic's worst
  round used less CPU per KiB than quinn's best.
- With one connection it takes 17% less CPU per KiB than `write_all` and 4% less than quinn
  (the ranges overlap), and sends 29% more than `write_all`.
- `write_all` did not get slower with the shared loop: `giong-quic` against `gq-base` is
  level in every case (1,273 against 1,304 ns/KiB in `bulk`).

## Request/response (`rr`, no change expected)

| metric (median) | gq-base | giong-quic | giong-quic-chunk | quinn | quinn-copy |
|---|---:|---:|---:|---:|---:|
| req/s | 201,564 | 205,950 | 204,979 | 202,013 | 204,511 |
| server µs CPU / request | 4.57 | 4.52 | 4.53 | 4.58 | 4.59 |

Level within the noise: the server is CPU-bound and shares the VM with its client.

## Losses, stated plainly

- **One connection: quinn still sends 5% more Gbit/s** (7.25 against 6.87, median; the
  ranges overlap), with a lower p99 per 16 MiB answer (28 against 37 ms). giong-quic's
  server is not CPU-bound there (88% of its core against quinn's 97%) and uses less CPU per
  KiB, so the gap is waiting, not work: the next thing to look at is how often giong-quic's
  driver acknowledges and hands transmits to quinn-proto on a single busy connection
  (`quic-send-path` saw it acknowledge the client half as often as quinn in bulk).
- Only callers whose bytes are already in `Bytes` gain: `write_all(&[u8])` still copies.
  giong-http's HTTP/3 server still writes response bodies with `write_all`; moving its
  owned bodies to `write_chunk` is a separate change.
- A VM measurement only; the bare-metal rows of the 1.5.x run (10.5 against 14.8 Gbit/s)
  were `bench/quic`'s own engine and need the next rental to re-measure with giong-quic.
