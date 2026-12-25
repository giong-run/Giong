# `create` when a commit waits for the disk

The insert numbers of [`examples/rest-api`](../../../../examples/rest-api/README.md#performance)
were measured with PostgreSQL's `fsync` off, so that they measure the two servers. Here is the same
request with the wait put back. 2026-12-25, 4-vCPU cloud VM, Linux 6.18, PostgreSQL 16, `create`
only, 50 HTTPS connections, one server core, 3 rounds of 3 s after 2 s of warm-up, the order turned
round every other round. Requests per second, median (range):

| server, connections to PostgreSQL | `fsync` off (`off.csv`) | this VM's disk, 0.06 ms a flush (`on.csv`) | 1 ms a flush (`1ms.csv`) |
|---|---:|---:|---:|
| giong, 2 (the example's default) | 66.4k (63.5–70.0k) | 12.9k (10.6–13.0k) | **0.82k** (0.82–0.90k) |
| giong, 32 | 44.3k (43.5–44.6k) | 22.4k (17.8–25.4k) | 12.8k (12.3–13.9k) |
| axum, 32 | 24.4k (24.3–24.9k) | 17.7k (11.8–20.6k) | 13.9k (13.3–14.1k) |

- **With two connections and a slow commit giong does 6% of axum's inserts.** Each insert is a
  transaction of its own. Statements of many requests wait in line on one connection, and
  PostgreSQL commits one before it starts the next. Commits of different connections share a flush.
- **With 32 connections both are close**: giong 8% behind at 1 ms, the ranges overlap.
- So the example's default of 2 connections per worker fits reads. A service that writes to a
  database whose commits take time needs more: `DB_POOL=32` here, at the price of a third of the
  inserts when a commit costs nothing.

The 1 ms is made by a library loaded into PostgreSQL that lengthens each flush of the log to that
time. A network disk or a synchronous replica takes about as long or longer. The rows
`giong-2-share` in the files are a prototype that is in no release. The server was built from
main of that day (1.6.37) with the prototype compiled in, which the other rows leave off.
