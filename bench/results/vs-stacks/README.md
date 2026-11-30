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

## Losses and limits

- **Bun holds an idle connection for less than giong**: 0.28 KiB against 1.19 KiB. Its
  fixed cost is 35 MiB higher, so giong uses less memory up to about 39,000 idle
  connections, and Bun less beyond that. At 10,000 the gap is only 2.7x.
- **Go starts close**: 3.8x at rest and under load, and its binary is only 5x bigger. The
  gap grows with idle connections (19 KiB each: a goroutine and its buffers).
- giong's saturated peak (7.3 MiB) is higher than in the 1.6.3 run (4.5 MiB). The likely
  cause is #583's adaptive receive, which keeps more receive buffers while a worker is
  saturated.
- One small VM, loopback, small JSON bodies, defaults. A service holding real data adds it
  to every stack, so its ratios are smaller. Tuning (a JVM heap limit, Node heap flags,
  `GOMEMLIMIT`, a slim image or jlink) changes the others' numbers and was not tested.
