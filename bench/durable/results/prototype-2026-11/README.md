# The prototype of giong-durable against Restate and DBOS, November 2026

**A record of a prototype.** What is measured here is the giong-durable of commit `2930195` and
before, which was never published. Its engine, its API and its tables have been replaced since,
and its SQLite journal is gone: none of the numbers for giong below are those of the crate today.
Those are in [`bench/durable/`](../../README.md).

What does one durable step cost? The same 5-step workflow, run by
[giong-durable](../../../../giong-durable/README.md) and by Restate and DBOS, on the same machine,
against the same PostgreSQL. Measured 2026-11-29, again after the v1 changes (folded start
and finish records, record and `COMMIT` in one round trip, duplicate checks). Raw data:
[`raw.jsonl`](raw.jsonl) (one line per run, 3 rounds per cell, 10 s each
after 2 s warm-up); tables: [`summary.md`](summary.md) (medians). The same
matrix on bare metal (AMD EPYC 4345P, 2026-11-30) is in its own section below, with its
data in [`bare-metal-epyc-4345p/`](bare-metal-epyc-4345p/).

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

## Bare metal: AMD EPYC 4345P, 2026-11-30

The same matrix on a dedicated machine (commit `7d571ca`, `bench/durable/bare-metal.sh`):
AMD EPYC 4345P (8 cores, 16 threads), 64 GB, KIOXIA data-center NVMe with ext4,
fdatasync 16 µs (`pg_test_fsync`), Ubuntu 24.04 with Linux 6.8, PostgreSQL 16.15, Node
22.23, Python 3.12. Raw data, tables, machine details and the crash run:
[`bare-metal-epyc-4345p/`](bare-metal-epyc-4345p/). The cpufreq governor
read `powersave` under amd-pstate-epp, with the energy-performance preference at
`performance` on cpu0; it was left as Vultr ships it.

| Plain steps, added per durable step | conc 1 | conc 8 | conc 64 |
|---|---:|---:|---:|
| giong-durable SQLite (A): latency / CPU | 18 µs / 8 µs | 35 µs / 4 µs | 154 µs / 3 µs |
| giong-durable PostgreSQL (B): latency / CPU | 25 µs / 15 µs | 36 µs / 6 µs | 116 µs / 3 µs |
| Restate 1.8.1 (TS SDK): latency / CPU | 218 µs / 196 µs | 423 µs / 225 µs | 2,269 µs / 205 µs |
| DBOS 5.7.0 (TypeScript): latency / CPU | 234 µs / 252 µs | 503 µs / 273 µs | 5,257 µs / 364 µs |
| DBOS 3.7.0 (Python): latency / CPU | 833 µs / 865 µs | 8,085 µs / 1,398 µs | 71,276 µs / 1,621 µs |
| **Best giong vs best other** | **12x less latency, 23x less CPU** | **12x, 53x** | **20x, 74x** |

| Whole 5-step workflows | giong-durable | Restate | DBOS TS | DBOS Python |
|---|---:|---:|---:|---:|
| Plain steps, conc 64: workflows/s | **74,368** (B; A: 51,552) | 2,985 | 1,926 | 141 |
| Plain steps, conc 1: p50 latency | **0.13 ms** (A; B: 0.17 ms) | 2.96 ms | 1.61 ms | 4.82 ms |
| PostgreSQL steps, conc 1: workflows/s | **3,307** (B'; B: 2,744) | 313 | 373 | 85 |
| PostgreSQL steps, conc 64: workflows/s | **25,794** (B'; B: 23,213) | 2,053 | 1,250 | 73 |
| PostgreSQL steps, conc 8: CPU per workflow | **0.30 ms** (B') | 2.50 ms | 2.89 ms | 16.1 ms |
| PostgreSQL steps, conc 8: PostgreSQL server CPU per workflow | **0.22 ms** (B') | n/a | 2.21 ms | 2.43 ms |

On PostgreSQL steps the per-step gap is smaller (5x to 9x in latency, 6x in CPU) because
each step's own transaction now dominates: with no journal at all it already costs 51 µs
and 43 µs of CPU at conc 1.

Against the same PostgreSQL steps with no journal (throughput):

| Journal | conc 1 | conc 8 | conc 64 |
|---|---:|---:|---:|
| B' (start and finish folded in) | **85%** | **80%** | **81%** |
| B | 71% | 68% | 72% |
| A | 59% | 53% | 50% |

What changed from the VM: with a 16 µs fdatasync, SQLite (A) costs 18 µs per plain step at
conc 1 (VM: 152 µs), and every system runs about 5x to 8x faster. B' no longer matches
no-journal throughput at conc 1 (85%, VM: 100%): on this machine the no-journal path is
fast enough that the extra row per transaction shows. The ratios against Restate and DBOS
grew rather than shrank.

**Crash injection** on the same machine: 1,000 SIGKILLs per journal over 20,000 workflows,
4 of 4 tests passed in 48 s. PostgreSQL: 1,333 plain steps ran again after a kill, every
transactional step's write happened exactly once, every plain effect keyed with
`Run::key()` exactly once, every workflow finished with the expected output. SQLite: 2,725
steps ran again, same checks. Each kill lands 3 to 43 ms after the child starts (see
`tests/crash.rs`), so 1,000 kills take about 23 s per journal; the steps that ran again
show the kills landed while workflows were running.

Bare-metal losses and caveats:

- **SQLite (A) tail at conc 64 on PostgreSQL steps**: p99 24.05 ms against a p50 of 3.63
  ms (B: 5.21 ms). One writer and one fsync queue per worker; A throughput is 50% of no
  journal there.
- **Restate's p99 at conc 1** is bimodal: in 2 of 3 rounds the 5-step workflow's p99 was
  about 22.6 ms (p50 about 3 ms), in the third 3.5 ms. Not investigated; the p50 and CPU
  numbers above do not depend on it.
- **"giong, no journal" on plain steps** does almost no work (a few nanoseconds per
  workflow), so it is not a baseline there; the plain-step table compares the durable
  engines only.
- **The drive's fsync is fast** (16 µs; data-center NVMe). A drive with a slower fsync
  moves A toward the VM numbers; B and B' depend on PostgreSQL's WAL fsync the same way.
- The load generator runs on the same machine as the engines and PostgreSQL.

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
  design. See the bare-metal section above for the same matrix on a dedicated machine.
- **Defaults**: Restate runs its default configuration (RocksDB WAL fsync on, 24
  partitions, replication 1; only the listen addresses changed, see `restate/restate.toml`),
  which may be tuned for larger machines. DBOS runs with READ COMMITTED transactions (its
  default is SERIALIZABLE) to match giong. PostgreSQL 16 runs its defaults (fsync on,
  synchronous_commit on) plus `shared_buffers = 512MB`, `max_connections = 400`.
- **Cross-process notifications cost about 10% on transactional steps when on**
  (`--journal pg-notify` and `pg-fold-notify`, feature `listen`; same VM, 3 rounds,
  medians, raw data in `notify-2026-11-30.jsonl`). Throughput, off -> on:

  | steps | conc 1 | conc 8 | conc 64 |
  |---|---|---|---|
  | B' (tx steps, folded) | 260 -> 233 (-10.4%) | 1,618 -> 1,448 (-10.5%) | 2,645 -> 2,346 (-11.3%) |
  | B (plain steps) | 395 -> 508 (noise) | 2,680 -> 2,509 (-6.4%) | 11,898 -> 11,661 (-2.0%) |

  Finishes are notified in one extra transaction per worker turn (with
  `synchronous_commit = off`), not inside the finishing transaction: notifying inside it
  cost 45% at conc 64, because PostgreSQL serializes notifying commits on one lock. Off
  (the default), nothing changes.
- **Features are not equal**: Restate and DBOS are complete products (multi-node, queues,
  UIs, versioning). giong-durable has duplicate-start and concurrent-execution checks,
  retention (`compact`, `forget`), crash injection tests and version points
  (`Run::version`), but no queues and no UI. The comparison is of the per-step mechanism.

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
| `giong/` | the giong side (`--journal none|sqlite|pg|pg-fold|pg-notify|pg-fold-notify`, `--steps plain|tx`, `--nsteps`, `--conc`) |
| `restate/` | the Restate service (TypeScript SDK, `ctx.run` per step), `restate.toml`, an undici load generator |
| `dbos/` | the DBOS Python workflow (`@DBOS.step`, datasource transactions), driven in-process |
| `dbos-ts/` | the same on DBOS Transact for TypeScript |
| `measure.py` | runs one benchmark and adds CPU from `/proc` for the app and the servers, over the measured window only |
| `run.sh`, `summarize.py` | the matrix, and the medians and per-step costs |
