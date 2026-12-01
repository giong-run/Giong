# giong against Node, Bun, Deno, Python, Go and Java: memory and deploy size

[`bench/vs-stacks.sh`](../../vs-stacks.sh) `3`, 2026-11-30: the same JSON API as
[`bench/results/vs-node`](../vs-node/README.md) (`GET /json`, `/users` with 100 users built
per request, `/users/:id`) on giong-web and on the stacks most often picked for a web API,
each at its latest release: Node 26.13.1 LTS + Fastify 5.12.8, Bun 1.4.5 (`Bun.serve`, and
Hono 4.13.23), Deno 2.9.6 (`Deno.serve`), Python 3.14.6 + FastAPI 0.165.0 on uvicorn 0.55.0
(uvloop, httptools), Go 1.27.4 (`net/http`, and Gin 1.12.0), Java 21.0.13 + Spring Boot
4.2.0 (Spring MVC on Tomcat). Every server keeps its defaults, except that idle keep-alive
connections stay open 60 s everywhere (giong-http's default) and Tomcat accepts 20,000
connections instead of 8,192, so that 10,000 can be held; every connection was checked to
be still open when counted. One giong worker; every server pinned to CPUs 0-1, the load
generators to CPUs 2-3 (Go and the JVM size their thread pools from those two CPUs).
Median of three rounds, a fresh server per scenario. 4-vCPU cloud VM (Xeon 2.1 GHz), Linux
6.18, loopback; [`machine.txt`](machine.txt). Raw rows: [`raw.csv`](raw.csv),
[`size.csv`](size.csv); the full table: [`summary.txt`](summary.txt).

giong is `main` at 2b6b8b6: 1.6.3 plus the unreleased #583 (adaptive receive). Its warm,
idle and steady numbers match the 1.6.3 run in `vs-node` to 0.1 MiB; its saturated peak is
7.3 MiB here against 4.5 there.

## Resident memory (RSS, MiB)

| Server | Warm, no traffic | 10,000 idle conns | 2,000 req/s steady | Peak, saturated | Per idle conn |
|---|---:|---:|---:|---:|---:|
| **giong-web** | **3.7** | **15.3** | **3.9** | **7.3** | 1.19 KiB |
| Bun (`Bun.serve`) | 38.4 (10.2x) | 41.1 (2.7x) | 38.6 (9.9x) | 40.3 (5.5x) | **0.28 KiB** |
| Bun + Hono | 42.4 (11.3x) | 45.1 (2.9x) | 43.1 (11.0x) | 46.3 (6.4x) | **0.28 KiB** |
| Go `net/http` | 14.3 (3.8x) | 199.6 (13.0x) | 14.8 (3.8x) | 19.9 (2.7x) | 19.0 KiB |
| Go + Gin | 17.6 (4.7x) | 206.4 (13.5x) | 18.1 (4.6x) | 24.7 (3.4x) | 19.3 KiB |
| Deno | 46.7 (12.5x) | 205.0 (13.4x) | 47.4 (12.1x) | 65.0 (8.9x) | 16.2 KiB |
| Python, FastAPI | 55.4 (14.8x) | 162.3 (10.6x) | 56.0 (14.3x)* | 58.4 (8.0x) | 10.9 KiB |
| Node + Fastify | 89.9 (24.0x) | 205.1 (13.4x) | 96.4 (24.6x) | 154.5 (21.2x) | 11.8 KiB |
| Java, Spring Boot | 274.7 (73.3x) | 385.8 (25.2x) | 283.4 (72.4x) | 544.9 (74.8x) | 11.4 KiB |

\* FastAPI could not serve 2,000 req/s of `/users` on one worker: it reached 1,021 req/s
with a p99 of 89 ms. Every other server kept up with no errors (p99 0.69 ms for giong,
0.82 to 2.97 ms for the others).

"Per idle conn" is (10,000 idle − warm) / 10,000.

## Deploy size

What the service needs on disk besides the OS, as each stack is installed here (no slimmed
image, no jlink):

| Stack | What ships | MB |
|---|---|---:|
| **giong-web** | stripped binary | **1.30** |
| Go `net/http` | binary, `-ldflags="-s -w"` | 6.70 (5x) |
| Go + Gin | binary, `-ldflags="-s -w"` | 15.02 (12x) |
| Deno | `deno` binary | 95.60 (73x) |
| Bun | `bun` binary | 107.39 (82x) |
| Bun + Hono | `bun` + `node_modules` | 108.72 (83x) |
| Python, FastAPI | CPython 3.14 install (uv) + site-packages | 144.14 (111x) |
| Node + Fastify | `node` + `node_modules` | 158.93 (122x) |
| Java, Spring Boot | JDK 21 + fat jar | 319.59 (245x) |

## Throughput (indicative)

Saturated (wrk, 2 threads, 256 connections, `/users`), the load generator on the same
machine: giong-web 29.6k req/s on one worker, Go `net/http` 17.9k, Bun 17.7k, Gin 15.6k,
Bun + Hono 14.6k, Deno 13.8k, Spring Boot 12.6k, Fastify 12.4k, FastAPI 1.0k. Go and the JVM
used two cores, the others one. [`bench/run.sh`](../../run.sh) measures throughput properly.

## Latency at a rate every server handles

Asked on X after the first run: how does p99 compare at a rate every server can serve?
At 2,000 req/s FastAPI could not keep up. So the `rate` scenario was run again on its own,
same machine and versions, 30 s each, 50 connections, `GET /users`, servers interleaved
within each round:

- `RATE=500 SCENARIOS=rate bench/vs-stacks.sh 5`: [`../vs-stacks-500/`](../vs-stacks-500/summary.txt)
  (giong at 819e2d4 and 4d76ed3)
- `RATE=1000 SCENARIOS=rate bench/vs-stacks.sh 10`: [`../vs-stacks-1000/`](../vs-stacks-1000/summary.txt)
  (giong at 1effeb9; the earlier 3-round run it replaces is in
  [`raw.csv` at 1c98c22](https://github.com/giong-run/giong/blob/1c98c2228b747a714d9284cbbb77806047a3575f/bench/results/vs-stacks-1000/raw.csv))

Both giong commits carry the runtime code of 2b6b8b6; only an error code and
giong-postgres changed. A first 1,000 req/s run of three rounds put giong's p99 at 1.41 ms,
behind Deno, Go and Bun; ten rounds (this table) and a separate twelve-round run of giong,
Go and Bun on another VM (giong 0.87, Go 1.02, Bun 1.08 ms;
[`../vs-stacks-1000-recheck/`](../vs-stacks-1000-recheck/README.md)) did not reproduce that gap.
Every server's p99 moved by 0.4 ms or more between rounds, so three rounds were too few.

Latency in ms, median over rounds (p99 range in parentheses):

| Server | 500 req/s p50 | 500 req/s p99 | 500 req/s p99.9 | 1,000 req/s p50 | 1,000 req/s p99 | 1,000 req/s p99.9 |
|---|---:|---:|---:|---:|---:|---:|
| **giong-web** | **0.22** | 0.81 (0.50-1.03) | 5.17 | **0.24** | **1.02** (0.75-1.66) | 5.12 |
| Deno | 0.26 | **0.73** (0.56-0.81) | 4.03 | 0.29 | 1.06 (0.71-1.39) | **3.65** |
| Go + Gin | 0.33 | 0.76 (0.73-0.86) | 3.20 | 0.33 | 1.06 (0.91-1.26) | 3.67 |
| Go `net/http` | 0.33 | 0.90 (0.71-0.98) | 3.85 | 0.34 | 1.08 (0.87-1.32) | 4.10 |
| Bun | 0.25 | 0.78 (0.76-0.88) | 4.80 | 0.29 | 1.17 (0.96-1.80) | 6.45 |
| Node + Fastify | 0.30 | 0.84 (0.66-0.99) | 5.09 | 0.34 | 1.23 (0.85-3.14) | 5.88 |
| Bun + Hono | 0.27 | 0.94 (0.89-1.01) | **3.09** | 0.30 | 1.41 (1.08-1.52) | 4.49 |
| Java, Spring Boot | 0.41 | 2.15 (1.78-2.60) | 5.32 | 0.45 | 2.74 (2.20-3.44) | 8.62 |
| Python, FastAPI | 1.69 | 4.46 (3.31-10.67) | 20.42 | 1.94 | 70.23 (50.36-79.81) | 109.38 |

- **p99 is a tie.** At 1,000 req/s giong's median p99 is the lowest (1.02 ms), but Deno,
  Gin and `net/http` are within 0.06 ms and every range overlaps. At 500 req/s Deno, Gin
  and Bun are a little lower. Neither run ranks them.
- **giong has the lowest p50 at both rates** (0.22 and 0.24 ms).
- **giong's p99.9 is not the best**: 5.12 to 5.17 ms, against 3.1 to 4.1 ms for Deno, Go
  and Bun + Hono.
- FastAPI held 1,000 req/s in all ten rounds this time, but with a p99 of 70 ms.
- p99 on a shared 4-vCPU VM with the load generator on the same machine is noisy (see the
  ranges); these are indications, not a ranking.

## Losses and limits

- **Bun holds an idle connection for less than giong**: 0.28 KiB against 1.19 KiB. Its
  fixed cost is 35 MiB higher, so giong uses less memory up to about 39,000 idle
  connections, and Bun less beyond that. At 10,000 the gap is only 2.7x.
  On `main` after #629 (not released yet) giong parks idle connections and holds one for
  190 B against Bun's 349 B: [`../vs-stacks-idle/`](../vs-stacks-idle/README.md).
- **Go starts close**: 3.8x at rest and under load, and its binary is only 5x bigger. The
  gap grows with idle connections (19 KiB each: a goroutine and its buffers).
- giong's saturated peak (7.3 MiB) is higher than in the 1.6.3 run (4.5 MiB). An A/B of
  the same binary (main at 2b6b8b6, one worker, 256 unthrottled connections on `/users`,
  two rounds) puts #583's adaptive receive at about +1.6 MiB of peak (VmHWM 7,776 and
  7,696 KiB against 6,084 and 6,068 KiB with plain multishot receive), within the 2 MiB
  bound #583 documents. The rest of the gap comes from comparing two separate runs.
- Spring Boot with a 256 MiB heap cap and as a GraalVM native image, run after this one:
  [`../vs-stacks-java/`](../vs-stacks-java/README.md). The cap barely moves steady RSS;
  the native image brings it to 87 MiB at 2,000 req/s (23x giong-web).
- One small VM, loopback, small JSON bodies, defaults. A service holding real data adds it
  to every stack, so its ratios are smaller. Tuning (a JVM heap limit, Node heap flags,
  `GOMEMLIMIT`, a slim image or jlink) changes the others' numbers and was not tested.
