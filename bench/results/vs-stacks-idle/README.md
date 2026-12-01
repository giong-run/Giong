# Idle keep-alive connections after #629

[`vs-stacks`](../vs-stacks/README.md) found one loss on memory: Bun held an idle keep-alive
connection for 0.28 KiB against giong-web's 1.19 KiB, so past about 39,000 idle
connections Bun would use less memory in total. #629 parks idle HTTP/1.1 connections out
of their task (`Server::park_idle_after`, default 1 s; raw data in
[`../idle-park/`](../idle-park/README.md)). This run measures the idle scenarios again for
every stack on `main` at ecf00c8, which has #629 but is not in a release yet.

`SCENARIOS="warm idle1k idle10k" OUT=results/vs-stacks-idle SERVERS="giong-web fastify bun bun-hono deno fastapi go-nethttp go-gin spring-boot" bench/vs-stacks.sh 3`,
2026-12-01. Same apps, versions and method as `vs-stacks`: one giong worker, every server
pinned to CPUs 0-1 and `bench/hold` to CPUs 2-3, keep-alive 60 s everywhere, RSS read 3 s
after the last connection is open (so giong's connections have parked), every connection
checked to be still open. Median of three rounds, a fresh server per scenario. This VM is
a 4-vCPU Xeon at 2.8 GHz, not the 2.1 GHz one of `vs-stacks`.
[`machine.txt`](machine.txt), [`raw.csv`](raw.csv), [`summary.txt`](summary.txt).

| Server | Warm, no traffic (MiB) | 10,000 idle conns (MiB) | Per idle conn |
|---|---:|---:|---:|
| **giong-web** | **3.8** | **5.6** | **190 B** |
| Bun + Hono | 39.2 | 42.4 (7.6x) | 337 B |
| Bun (`Bun.serve`) | 35.5 | 38.8 (7.0x) | 349 B |
| Python, FastAPI | 53.4 | 160.4 (29x) | 11,221 B |
| Node + Fastify | 89.4 | 204.5 (37x) | 12,072 B |
| Java, Spring Boot | 247.1 | 384.7 (69x) | 14,430 B |
| Deno | 43.8 | 201.6 (36x) | 16,543 B |
| Go `net/http` | 14.1 | 201.4 (36x) | 19,637 B |
| Go + Gin | 17.2 | 205.3 (37x) | 19,722 B |

"Per idle conn" is (10,000 idle − warm) / 10,000, from the medians.

- **giong-web now holds an idle connection for less than Bun** (190 against 349 B; the
  `vs-stacks` run had Bun at 287 B). The loss in `vs-stacks` is gone on `main`.
- With 10,000 idle connections giong-web uses 5.6 MiB, against 15.3 MiB in `vs-stacks`
  before #629.
- Per-connection cost is the difference of two medians from separate server starts, so a
  few tens of bytes either way are noise (Bun's idle-10,000 rounds spread 38.0 to
  38.9 MiB).
- Measured 1 s or less after the connections go idle, giong's connections are not parked
  yet and cost about 1.2 KiB each, as before.
