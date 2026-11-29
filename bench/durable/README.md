# Durable workflows: giong-durable against Restate and DBOS

What does one durable step cost? The same 5-step workflow, run by the
[giong-durable prototype](../../giong-durable/README.md) and by Restate and DBOS, on the
same machine, against the same PostgreSQL. Measured 2026-11-29. Raw data:
[`results/raw.jsonl`](results/raw.jsonl) (one line per run, 3 rounds per cell, 10 s each
after 2 s warm-up); tables: [`results/summary.md`](results/summary.md) (medians).

## Verdict

giong-durable is clearly cheaper per step at every concurrency tried, in both latency and
CPU, against all three engines, including the best of them in each cell.

| Plain steps, added per durable step | conc 1 | conc 8 | conc 64 |
|---|---:|---:|---:|
| giong-durable SQLite (A): latency / CPU | 199 µs / 67 µs | 366 µs / 28 µs | 1,195 µs / 12 µs |
| giong-durable PostgreSQL (B): latency / CPU | 442 µs / 198 µs | 576 µs / 72 µs | 811 µs / 16 µs |
| Restate 1.8.1 (TS SDK): latency / CPU | 1,857 µs / 1,517 µs | 3,559 µs / 1,037 µs | 12,040 µs / 594 µs |
| DBOS 5.7.0 (TypeScript): latency / CPU | 1,607 µs / 1,436 µs | 2,937 µs / 1,121 µs | 29,579 µs / 1,431 µs |
| DBOS 3.7.0 (Python): latency / CPU | 5,896 µs / 4,800 µs | 40,367 µs / 7,259 µs | 314,881 µs / 10,503 µs |
| **Best giong vs best other** | **8x less latency, 21x less CPU** | **8x, 37x** | **15x, 50x** |

CPU counts the workflow process and the server that stores the journal (PostgreSQL, or the
Restate server). "Added per step" is (5-step workflow − 0-step workflow) / 5, so the cost of
starting a workflow (an HTTP call for Restate, start and finish records everywhere) is
taken out.

Whole workflows, 5 steps:

| | giong-durable B | Restate | DBOS TS | DBOS Python |
|---|---:|---:|---:|---:|
| Plain steps, conc 64: workflows/s | **11,069** | 607 | 330 | 27 |
| Plain steps, conc 1: p50 latency | **2.84 ms** (A: 1.32 ms) | 15.29 ms | 10.63 ms | 34.08 ms |
| PostgreSQL steps, conc 1: workflows/s | **287** | 52 | 51 | 16 |
| PostgreSQL steps, conc 64: workflows/s | **2,389** | 402 | 224 | 7 |
| PostgreSQL steps, conc 8: CPU per workflow | **1.86 ms** | 10.87 ms | 11.55 ms | 88.3 ms |
| PostgreSQL steps, conc 8: PostgreSQL server CPU per workflow | **1.40 ms** | n/a | 8.37 ms | 15.5 ms |

The last row does not depend on the language of the SDK: DBOS's design (step record in the
step's transaction) costs PostgreSQL 6x more CPU per workflow than giong-durable doing the
same thing. In DBOS's Python source and profile, each step also reads its outputs table for
an earlier result and checks workflow ownership before recording; giong-durable keeps the
journal of a running workflow in memory and only writes.

### What durability costs over no journal at all (giong, PostgreSQL steps)

| Journal | conc 1 | conc 8 | conc 64 |
|---|---:|---:|---:|
| Record inside the step's transaction (B): throughput vs no journal | 89% | 65% | 72% |
| Record in SQLite after the step's PostgreSQL commit (A): throughput vs no journal | 67% | 51% | 65% |

Per step, B's record costs almost nothing over the step's own transaction (added p50 498 µs
vs 566 µs without a journal at conc 1, within noise; +10 to +80 µs CPU). The loss is the
start and finish records (two more group commits per workflow). A pays a second fsync per
step: when the steps write PostgreSQL anyway, the journal belongs in the same transaction.

## Losses and limits, stated

- **SQLite (A) at high concurrency**: one writer and one fsync queue per worker, so added
  latency per step grows to 1.2 ms at conc 64 (B: 0.8 ms). A wins at low concurrency
  (one fdatasync, 199 µs) and needs no server; B wins from conc 8 up.
- **B at conc 8 runs at 65% of no-journal throughput** on PostgreSQL steps: the start and
  finish records. Fixes to try: fold the start record into the first step's transaction,
  send the record and `COMMIT` in one round trip (needs a giong-postgres call that
  pipelines them).
- **The machine**: a 4-vCPU cloud VM (Intel Xeon 2.1 GHz, Linux 6.18, ext4 on virtio,
  fdatasync about 194 µs), with the load generator on the same machine. Restate, DBOS and
  PostgreSQL saturate the CPU at conc 64, so those cells measure CPU limits as much as
  design. Not bare metal: rerun there before quoting absolute numbers outside this report.
- **Defaults**: Restate runs its default configuration (RocksDB WAL fsync on, 24
  partitions, replication 1; only the listen addresses changed, see `restate/restate.toml`),
  which may be tuned for larger machines. DBOS runs with READ COMMITTED transactions (its
  default is SERIALIZABLE) to match giong. PostgreSQL 16 runs its defaults (fsync on,
  synchronous_commit on) plus `shared_buffers = 512MB`, `max_connections = 400`.
- **Features are not equal**: Restate and DBOS are complete products (multi-node, queues,
  UIs, versioning, retention). The prototype has none of that: no duplicate-start check, no
  compaction, no versioning beyond step names. The comparison is of the per-step mechanism.

## Running it

```bash
bench/durable/pg.sh start                         # PostgreSQL 16 on 127.0.0.1:5433
psql -h 127.0.0.1 -p 5433 -U postgres -c "CREATE DATABASE dbos_app"
(cd bench/durable/restate && npm ci) && (cd bench/durable/dbos-ts && npm ci)
python3 -m venv /home/user/dbos-venv && /home/user/dbos-venv/bin/pip install -r bench/durable/dbos/requirements.txt
bench/durable/run.sh                              # about 50 min; SYSTEMS="giong" for one system
python3 bench/durable/summarize.py                # results/summary.md
```

| File | What |
|---|---|
| `giong/` | the giong side (`--journal none|sqlite|pg`, `--steps plain|tx`, `--nsteps`, `--conc`) |
| `restate/` | the Restate service (TypeScript SDK, `ctx.run` per step), `restate.toml`, an undici load generator |
| `dbos/` | the DBOS Python workflow (`@DBOS.step`, datasource transactions), driven in-process |
| `dbos-ts/` | the same on DBOS Transact for TypeScript |
| `measure.py` | runs one benchmark and adds CPU from `/proc` for the app and the servers, over the measured window only |
| `run.sh`, `summarize.py` | the matrix, and the medians and per-step costs |
