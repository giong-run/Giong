# Durable workflows: what giong-durable costs

What does it cost that a workflow survives a crash? The same workflow, run by
[giong-durable](../../giong-durable/README.md), by its own prototype and by
[DBOS for Rust](https://crates.io/crates/dbos) 0.7.0, on one machine against one PostgreSQL.
A workflow is a start, five steps and an end, waited for by its caller; `conc` is how many
callers start one after the other. Steps are *plain* (compute `v + 1`: what durability costs and
nothing else) or *transactional* (each runs one `UPDATE` in a transaction of its own).

Measured 2026-12-24: 5 rounds of 5 s after 2 s of warm-up, the systems in another order in every
round, medians below. Every run is a line of
[`results/2026-12-24/versus.jsonl`](results/2026-12-24/versus.jsonl); all medians, with p99 and
the split of the CPU time, are in [`results/2026-12-24/summary.md`](results/2026-12-24/summary.md).

## Whole workflows of 5 steps

| Plain steps | conc 1 | conc 8 | conc 64 |
|---|---:|---:|---:|
| giong-durable, PostgreSQL: workflows/s | 678 | 3,038 | 9,408 |
| DBOS 0.7.0: workflows/s | 130 | 665 | 569 |
| giong-durable, file: workflows/s | 1,621 | 10,398 | 41,101 |
| giong-durable, PostgreSQL: p50, CPU per workflow | 1.25 ms, 0.93 ms | 2.53 ms, 0.47 ms | 6.50 ms, 0.16 ms |
| DBOS 0.7.0: p50, CPU per workflow | 7.50 ms, 6.83 ms | 11.51 ms, 4.28 ms | 106 ms, 5.33 ms |
| giong-durable, file: p50, CPU per workflow | 0.54 ms, 0.29 ms | 0.69 ms, 0.08 ms | 1.31 ms, 0.03 ms |

| Transactional steps | conc 1 | conc 8 | conc 64 |
|---|---:|---:|---:|
| no journal at all: workflows/s | 694 | 2,710 | 3,551 |
| giong-durable, PostgreSQL (`tx_step`): workflows/s | 356 | 1,690 | 2,392 |
| giong-durable, file: workflows/s | 427 | 1,849 | 2,894 |
| DBOS 0.7.0: workflows/s | 118 | 570 | 503 |
| giong-durable, PostgreSQL: p50, CPU per workflow | 2.75 ms, 2.41 ms | 4.54 ms, 1.72 ms | 26.0 ms, 1.43 ms |
| DBOS 0.7.0: p50, CPU per workflow | 8.34 ms, 7.49 ms | 13.6 ms, 4.85 ms | 122 ms, 6.10 ms |

CPU is that of the program and of the PostgreSQL server together.

The transactional rows do not promise the same. giong-durable's `tx_step` commits the record of
the step in the step's own transaction, so that its write happens exactly once. DBOS for Rust has
no such step in 0.7.0, and neither has the journal on a file: there the step commits first and is
recorded after, and a crash between the two runs it again.

## Where it loses

- **Against its own prototype** (commit `2930195`, never published; journal `pg` for plain steps,
  `pg-fold` for transactional ones):

  | Workflows/s of 5 steps | conc 1 | conc 8 | conc 64 |
  |---|---:|---:|---:|
  | plain: prototype | 647 | 3,679 | 12,461 |
  | plain: giong-durable | 678 (no difference) | 3,038 (-17%) | 9,408 (-25%) |
  | transactional: prototype | 566 | 2,227 | 2,844 |
  | transactional: giong-durable | 356 (-37%) | 1,690 (-24%) | 2,392 (-16%) |

  The prototype wrote one table that only it could read. The engine of today keeps a row for each
  workflow (its state, owner, input and outcome, which is what lets other processes take it over
  and what a query can show), so a workflow writes that row twice, with four index entries. And
  the prototype's caller put the end of the workflow into the last step's transaction by hand; it
  is a commit of its own now, six for a workflow of five transactional steps instead of five. With
  one caller PostgreSQL then uses 1.8 ms of CPU time for a workflow, against 0.9 ms.
- **Against no journal**, transactional steps run at 51%, 62% and 67% of the workflows per second
  with the journal in PostgreSQL. A short `UPDATE` is about the least that a step can do; the
  cost is per step, not a share: 0.5 to 1.4 ms of CPU time for the five and the start and end.
- **The file is one process's.** It is the fastest journal here, and no other process can take
  over what it holds.

## Workflows that wait

20,000 workflows on one worker, each waiting for a message, 3 runs
([`results/2026-12-24/waiting.jsonl`](results/2026-12-24/waiting.jsonl)):

| | PostgreSQL | file |
|---|---:|---:|
| memory per waiting workflow | 8.6 KB | 3.4 KB |
| CPU while they wait, of one core | 1% | 0.3% |
| CPU of the PostgreSQL server meanwhile, of one core | 6.7% | |
| a timer of 10 ms fires late by at most | 1.9 ms | 1.6 ms |
| all sent their message and finished in | 1.1 s | 0.24 s |

## Limits of these numbers

- **The machine**: a cloud VM with 4 vCPUs (Intel Xeon at 2.1 GHz, Linux 6.18, ext4 on virtio)
  that holds the callers, the engine and PostgreSQL 16.16. At `conc` 64 it is full: those cells
  measure CPU time as much as design. The slowest of the five rounds of a cell lies 9% to 52%
  below the fastest, so differences of a few percent say nothing; the raw data has all five.
- **Defaults**: PostgreSQL runs with its own (fsync and synchronous_commit on), but for
  `shared_buffers = 512MB` and `max_connections = 400`. DBOS runs with its own, but for a pool of
  a connection per caller and four more, as giong's side has. Both run on 2 worker threads.
- **DBOS is a larger product**: queues, a scheduler, a console and SDKs for other languages. What
  is compared is the cost of a durable step.
- **Restate and DBOS for TypeScript and Python** were measured against the prototype in November,
  not against the engine of today: [`results/prototype-2026-11/`](results/prototype-2026-11/).

## Running it

```bash
bench/durable/pg.sh start                              # PostgreSQL on 127.0.0.1:5433
export BUILD=$PWD/target/durable                       # where the two are built
ROUNDS=1 SECS=2 SYSTEMS="giong dbos-rs" OUT=/dev/null bench/durable/run.sh   # builds both, and a first try
ROUNDS=5 SECS=5 bench/durable/versus.sh                # about 25 min; BEFORE=<an older durable-bench> to compare with it
python3 bench/durable/summarize.py bench/durable/results/versus.jsonl summary.md
target/durable/giong/release/waiting --journal pg --n 20000 --secs 10
```

| File | What |
|---|---|
| `giong/` | the giong side (`--journal none\|file\|pg\|pg-notify`, `--steps plain\|tx`, `--nsteps`, `--conc`), and `waiting` |
| `dbos-rs/` | the same on DBOS for Rust |
| `dbos/`, `dbos-ts/`, `restate/` | the same on DBOS for Python and TypeScript and on Restate, as measured in November |
| `measure.py` | runs one benchmark and adds the CPU time of the program and of the servers, over the measured time only |
| `versus.sh` | the comparison above; `run.sh` is the matrix over all five systems |
| `summarize.py` | medians, and what each step adds |
