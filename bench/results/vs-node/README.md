# giong against Node: memory and deploy size

[`bench/vs-node.sh`](../../vs-node.sh) `3`, 2026-11-30: the same JSON API (`GET /json`,
`/users` with 100 users built per request, `/users/:id`) on giong-web and giong-http 1.6.3
and on Node 26.13.1 (the current LTS) with plain `node:http`, Fastify 5.12.8 and Express
5.3.0. Every server keeps its defaults, except that the Node servers keep idle keep-alive
connections for 60 s, as giong-http does (Node closes them after 5 s otherwise; every
connection was checked to be still open when counted). Median of three rounds, a fresh
server for each scenario. Machine: 4-vCPU cloud VM (Xeon 2.1 GHz), Linux 6.18, glibc
2.39, Rust 1.100.1, loopback; [`machine.txt`](machine.txt). Raw rows:
[`raw.csv`](raw.csv), [`size.csv`](size.csv); the full table: [`summary.txt`](summary.txt).

One giong worker is compared with one Node process (pinned to CPUs 0-1, the load
generators to CPUs 2-3), and four giong workers with Fastify in four `node:cluster`
processes.

## Resident memory (RSS, MiB)

| Server | Just started | Warm, no traffic | 1,000 idle conns | 10,000 idle conns | 2,000 req/s steady | Peak, saturated |
|---|---|---|---|---|---|---|
| **giong-web**, 1 worker | **3.4** | **3.7** | **4.9** | **15.2** | **3.9** | **4.5** |
| giong-http, 1 worker | 3.7 | 4.0 | 5.1 | 15.6 | 4.2 | 18.7 (see below) |
| Node `node:http` | 51.0 | 78.4 | 87.3 | 190.9 | 79.6 | 114.7 |
| Fastify | 72.6 | 91.7 | 101.3 | 205.9 | 99.1 | 156.4 |
| Express | 68.9 | 92.6 | 101.9 | 218.5 | 97.8 | 126.5 |
| **giong-web**, 4 workers | **4.0** | **5.0** | **6.4** | **16.8** | **5.6** | **6.9** |
| Fastify, 4 cluster processes | 337.5 | 405.6 | 410.2 | 523.3 | 402.5 | 526.7 |

How many times more memory Node uses than giong:

| Pair | Warm | 1,000 idle | 10,000 idle | 2,000 req/s | Peak, saturated |
|---|---|---|---|---|---|
| Fastify / giong-web | 24.7x | 20.8x | **13.5x** | **25.3x** | 34.6x |
| Express / giong-web | 24.9x | 20.9x | 14.4x | 25.0x | 28.0x |
| `node:http` / giong-http | 19.4x | 17.0x | 12.3x | 19.2x | 6.1x |
| Fastify cluster ×4 / giong-web 4 workers | 81.5x | 64.3x | 31.2x | 72.3x | 76.3x |

PSS, which splits pages shared between processes and so does not count the node binary
once per cluster process, gives the 4-process Fastify 211 MiB warm and 323 MiB with
10,000 idle connections against giong-web's 3.4 and 15.1 (`summary.txt`).

## Throughput and latency (indicative)

At the fixed 2,000 req/s every server kept up with no errors; p99 was 0.52 ms for
giong-web, 0.42 ms for giong-http, 0.74 ms for `node:http`, 0.82 ms for Fastify and
1.13 ms for Express. Saturated (wrk, 2 threads, 256 connections, `/users`): giong-web
31.5k req/s on one worker, giong-http 49.8k, `node:http` 12.9k, Fastify 13.0k, Express
9.8k; four giong-web workers 96.7k against Fastify on four processes 49.7k. The load
generator shares the machine, so these rates are only indicative; [`bench/run.sh`](../../run.sh)
measures throughput properly.

## Deploy size

| | Bytes |
|---|---|
| giong-web binary, stripped (links only glibc) | **1.30 MB** |
| giong-http binary, stripped (includes TLS) | 2.75 MB |
| `node` 26.13.1 binary (official build) | 150.35 MB (116.98 MB stripped) |
| `node_modules` for Express + Fastify | 10.90 MB in 2,695 files |

A Node service ships the runtime plus its `node_modules`: about 161 MB here against
1.3 MB for giong-web, 124 times more.

## Limits and losses

- **The gap is smallest with many idle connections**: 13.5x at 10,000 against Fastify,
  because there the connections themselves dominate (about 1.1 KiB each on giong, 11 to
  13 KiB on Node) rather than the runtime's fixed cost.
- **giong-http's peak of 18.7 MiB is the benchmark program, not the library**: at start it
  writes a 16 MiB file for its `/file` route from a buffer in memory
  (`bench/giong-http/src/main.rs`, `bench_file`), which sets its VmHWM before any request.
  Its steady memory under load is 4.2 MiB.
- One small VM on loopback, one API with small JSON bodies. A service with real state
  (caches, pools, larger bodies) adds the same data to both sides, so its ratio would be
  smaller than these.
- Node runs with its defaults (no `--max-old-space-size` or semi-space tuning); a tuned
  Node may use less under load, not tested here.
