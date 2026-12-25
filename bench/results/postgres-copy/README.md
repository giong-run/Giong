# PostgreSQL COPY: giong-postgres against Bun 1.4.4, psql and batched INSERT

`bench/postgres-copy.sh 3` on a 4-vCPU VM (Xeon 2.1 GHz, Linux 6.18; `machine.txt`):
PostgreSQL 16 on three cores (fsync and synchronous_commit off), each client on the fourth,
one connection, over TCP on 127.0.0.1. Data: a 1000 MiB text-format file, 13.9 million rows
of five columns (`id, name, email, score, created`, about 75 bytes each), into a table with
no index. Medians of 3 rounds, range in brackets; every run is in `raw.csv`, the table in
`summary.txt`.

| | giong-postgres | Bun 1.4.4 | psql `\copy` (libpq) |
|---|---|---|---|
| COPY FROM STDIN, MiB/s | 69 (68-72) | 63 (59-67), with a `count(*)` | 62 (61-71) |
| client CPU for 1000 MiB | **0.49 s** | 1.05 s | 1.19 s |
| client peak RSS | **4.5 MiB** | 36.3 MiB | 13.0 MiB |
| COPY TO STDOUT, MiB/s | 114 (106-127) | 124 (104-130) | ~123 |
| client CPU for 1000 MiB | **1.34 s** | 1.63 s | 1.33 s |
| client peak RSS | **4.3 MiB** | 38.4 MiB | 13.0 MiB |

- **The server is the limit for every client**: its one backend is busy for the whole copy
  (server CPU seconds about equal to wall seconds), so the speeds differ by what the client
  costs the server between reads, within run-to-run noise for COPY TO (the ranges overlap;
  Bun's median is 8% higher there).
- **Bun's COPY FROM time is not comparable**: it includes a `count(*)` of the 13.9 million
  rows just loaded, which giong-postgres and psql do not run.
- **What the client costs**: giong-postgres uses half of Bun's CPU to send 1000 MiB, and a
  tenth of its memory both ways: the copy buffers at most 256 KiB each way, and the rest of
  the 4.5 MiB is the runtime.
- **Bun's own figure** (255 MiB/s at 59 MiB peak RSS, from its 1.4.4 announcement) was
  taken on a machine and table it does not name; on this VM Bun's COPY FROM, with the count,
  runs at 63 MiB/s and 36 MiB. Speeds here are this VM's server, not a ceiling of either client.

COPY against batched INSERT, the same rows (the file's first million; INSERT of 1000 rows
per statement, 5000 parameters, 4 statements in flight on the connection):

| | rows/s | server CPU per million rows |
|---|---|---|
| giong-postgres `copy_in` | **960k** (953k-995k) | **1.06 s** |
| giong-postgres batched INSERT | 290k (237k-333k) | 2.24 s |

COPY takes half the server CPU per row of a batched INSERT. The INSERT time includes reading
the whole 1000 MiB file and parsing its first million rows, so the 290k is too low, and the
client's peak RSS of 1.2 GB is that file. Bun's INSERT runs are in `raw.csv` only: its script
splits all 13.9 million lines inside the time, so it does not do the same work.

Client CPU per statement, 200,000 statements, 64 at a time on one connection (Bun 1.4.4
reports user-space instructions; this VM exposes no hardware counters to `perf`, so this is
CPU time from `getrusage` / `process.cpuUsage`):

| statement | giong-postgres | Bun 1.4.4 | giong / Bun |
|---|---|---|---|
| point `SELECT` by key | 7.8 us | 8.5 us | 0.91 |
| 100-row `SELECT` | 20.0 us | 61.3 us | 0.33 |
| one-row `INSERT` | 8.4 us | 14.0 us | 0.60 |

A loss to report: on this one shared connection, Bun ran the point `SELECT`s at 104k/s
(68k-111k) against giong-postgres's 50k/s (48k-53k), with the server spending about half as
much CPU per statement for Bun (1.8 s against 4.0 s for 200,000). Both send one `Sync` per
statement (checked with strace); Bun's writes carry more statements each, so the server
answers more of them per wake-up. Unpinned, outside the script, the order flipped (giong
123k/s, Bun 56k/s for 20,000), so it depends on how the client's and server's scheduling line
up; it is the single-connection case the README already reports as giong-postgres's weak
spot, and a pool is the recommended setup. The cause is the server waking giong-postgres's
reader once per reply; with `Config::gather_answers(true)` (off by default) the reader lets
replies gather while statements are in flight, and the same test gives 196.5k/s against
Bun's 146.8k/s, at less server CPU: see
[`bench/results/postgres-gather/`](../postgres-gather/README.md).
