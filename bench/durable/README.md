# Durable workflows: giong-durable against Restate and DBOS

What does one durable step cost? The same 5-step workflow, run by
[giong-durable](../../giong-durable/README.md) and by Restate and DBOS, on the same machine,
against the same PostgreSQL. Measured 2026-11-29, again after the v1 changes (folded start
and finish records, record and `COMMIT` in one round trip, duplicate checks). Raw data:
[`results/raw.jsonl`](results/raw.jsonl) (one line per run, 3 rounds per cell, 10 s each
after 2 s warm-up); tables: [`results/summary.md`](results/summary.md) (medians).

## Verdict

giong-durable is clearly cheaper per step at every concurrency tried, in both latency and
CPU, against all three engines, including the best of them in each cell. On transactional
steps with the start and finish folded in (B'), durability costs nothing measurable at
conc 1 and 10 to 16% of throughput at conc 8 and 64.

| Plain steps, added per durable step | conc 1 | conc 8 | conc 64 |
|---|---:|---:|---:|
| giong-durable SQLite (A): latency / CPU | 152 µs / 53 µs | 287 µs / 21 µs | 1,198 µs / 12 µs |
| giong-durable PostgreSQL (B): latency / CPU | 235 µs / 117 µs | 352 µs / 46 µs | 560 µs / 12 µs |
| Restate 1.8.1 (TS SDK): latency / CPU | 1,717 µs / 1,430 µs | 3,052 µs / 911 µs | 11,501 µs / 553 µs |
| DBOS 5.7.0 (TypeScript): latency / CPU | 1,687 µs / 1,457 µs | 3,005 µs / 1,160 µs | 29,528 µs / 1,427 µs |
| DBOS 3.7.0 (Python): latency / CPU | 4,619 µs / 4,017 µs | 40,995 µs / 7,192 µs | 314,197 µs / 10,010 µs |
| **Best giong vs best other** | **11x less latency, 27x less CPU** | **10x, 43x** | **21x, 46x** |

CPU counts the workflow process and the server that stores the journal (PostgreSQL, or the
Restate server). "Added per step" is (5-step workflow − 0-step workflow) / 5, so the cost of
starting a workflow (an HTTP call for Restate, start and finish records everywhere) is
taken out.

Whole workflows, 5 steps:

| | giong-durable | Restate | DBOS TS | DBOS Python |
|---|---:|---:|---:|---:|
| Plain steps, conc 64: workflows/s | **14,141** (B) | 638 | 337 | 27 |
| Plain steps, conc 1: p50 latency | **1.08 ms** (A; B: 1.67 ms) | 14.06 ms | 11.14 ms | 27.20 ms |
| PostgreSQL steps, conc 1: workflows/s | **440** (B'; B: 310) | 61 | 52 | 16 |
| PostgreSQL steps, conc 64: workflows/s | **2,964** (B'; B: 2,538) | 465 | 220 | 8 |
| PostgreSQL steps, conc 8: CPU per workflow | **1.42 ms** (B') | 9.54 ms | 11.76 ms | 83.4 ms |
| PostgreSQL steps, conc 8: PostgreSQL server CPU per workflow | **1.09 ms** (B') | n/a | 8.49 ms | 13.8 ms |

The last row does not depend on the language of the SDK: DBOS's design (step record in the
step's transaction) costs PostgreSQL 8x more CPU per workflow than giong-durable doing the
same thing. In DBOS's Python source and profile, each step also reads its outputs table for
an earlier result and checks workflow ownership before recording; giong-durable keeps the
journal of a running workflow in memory and only writes, and sends the record with the
step's `COMMIT` in one round trip.

### What durability costs over no journal at all (giong, PostgreSQL steps)

| Journal | conc 1 | conc 8 | conc 64 |
|---|---:|---:|---:|
| Record inside the step's transaction, start and finish folded in (B'): throughput vs no journal | **100%** | **90%** | **84%** |
| Record inside the step's transaction, start and finish as their own commits (B) | 70% | 69% | 72% |
| Record in SQLite after the step's PostgreSQL commit (A) | 57% | 54% | 63% |

B' (`Durable::start_deferred`, `Run::tx_step`, `Run::tx_finish`) writes nothing of its own:
the start record rides in the first step's transaction, the finish in the last one's, and
each record goes to PostgreSQL with its `COMMIT` in one round trip. Its whole 5-step
workflow costs 0.19 to 0.25 ms more CPU than the same work with no journal, and at conc 1
the same p50 (2.15 ms against 2.21 ms). B pays two more group commits per workflow, for
the start and the finish. A pays a second fsync per step: when the steps write PostgreSQL
anyway, the journal belongs in the same transaction.

## Losses and limits, stated

- **SQLite (A) at high concurrency**: one writer and one fsync queue per worker, so added
  latency per step grows to 1.2 ms at conc 64 (B: 0.56 ms). A wins at low concurrency
  (one fdatasync, 152 µs) and needs no server; B wins from conc 8 up.
- **B' at conc 64 runs at 84% of no-journal throughput**: the records still make each
  step's transaction one row larger, and PostgreSQL is CPU-bound there.
- **Plain steps on PostgreSQL (B)** still pay the start and finish as group commits of
  their own: folding applies only where the steps are transactional.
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
  UIs, versioning). giong-durable has duplicate-start and concurrent-execution checks,
  retention (`compact`, `forget`) and crash injection tests, but no versioning beyond step
  names, no queues and no UI. The comparison is of the per-step mechanism.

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
| `giong/` | the giong side (`--journal none|sqlite|pg|pg-fold`, `--steps plain|tx`, `--nsteps`, `--conc`) |
| `restate/` | the Restate service (TypeScript SDK, `ctx.run` per step), `restate.toml`, an undici load generator |
| `dbos/` | the DBOS Python workflow (`@DBOS.step`, datasource transactions), driven in-process |
| `dbos-ts/` | the same on DBOS Transact for TypeScript |
| `measure.py` | runs one benchmark and adds CPU from `/proc` for the app and the servers, over the measured window only |
| `run.sh`, `summarize.py` | the matrix, and the medians and per-step costs |
