# Durable workflows: what giong-durable costs

What does it cost that a workflow survives a crash? The same workflow, run by
[giong-durable](../../giong-durable/README.md), by its own prototype and by
[DBOS for Rust](https://crates.io/crates/dbos) 0.7.0, on one machine against one PostgreSQL.
A workflow is a start, five steps and an end, waited for by its caller; `conc` is how many
callers start one after the other. Steps are *plain* (compute `v + 1`: what durability costs and
nothing else) or *transactional* (each runs one `UPDATE` in a transaction of its own).

Measured 2026-12-25, all tables with one build of giong-durable: 5 rounds of 5 s after 2 s of
warm-up, the systems in another order in every round, medians below. Every run is a line of
[`results/2026-12-25/versus.jsonl`](results/2026-12-25/versus.jsonl); all medians, with p99 and
the split of the CPU time, are in [`results/2026-12-25/summary.md`](results/2026-12-25/summary.md).

That build is of the code before giong-postgres's pool got its waiting queue and
`Pool::max_pipeline`, and before the fixes that came with them. The code with them was compared with it
alone: 8 rounds of 3 s in shuffled order, with five plain and five transactional steps and 1, 8
and 64 callers ([every run](results/2026-12-25/queue.jsonl)). No loss can be shown, with standard
errors of 2 to 8%. The largest differences, both with 8 callers, are 12% more workflows with
transactional steps (from two rounds of the eight; the median is 1% more) and 9% more with plain
ones, with errors of 8% and 4%. The client takes about as many instructions for a
workflow as it did (callgrind, 1% more at most).

The fixes of what happens when a session ends, in giong-postgres and here, were measured in the same
way ([every run](results/2026-12-25/fixes.jsonl), `before` and `after`): the mean difference in
workflows per second over 8 rounds, with its standard error.

| With the fixes | conc 1 | conc 8 | conc 64 |
|---|---:|---:|---:|
| 5 plain steps | -7.6% (3.1) | -3.6% (2.3) | +4.7% (1.9) |
| 5 transactional steps | -7.9% (4.4) | -3.5% (1.5) | -1.0% (1.0) |

With transactional steps a part of it is known. The reset of a session that comes back to the pool
now ends the session if it fails, so that nothing runs behind it. That costs the server 5 us each
time, and a workflow has five. Against the same code with the old reset (`without` and `with` in the
same file) one caller gets 5.6% fewer workflows (2.7), and the server needs 4.3%, 2.6% and 1.9% more
CPU time for a workflow (errors 1.1, 1.7 and 1.5).

With plain steps no session is reset: the server runs the same statements as before, and the client
takes as many instructions for a workflow (callgrind, +0.4% with 1 caller and -0.3% with 64). With 1
caller both used more CPU time for a workflow all the same, the server 6.1% (1.8) and the client 6.8%
(3.1), but that only says again that these runs were slower. A run that gets fewer workflows done
uses more CPU time for each, whatever the build: over the 170 other runs of this cell in the same
directory it goes with the rate to the power of -0.6 for the server and -0.7 for the client
(errors 0.03, within one build).
At the same rate the two builds differ by 0.8% and 0.5% (1.5 and 1.8), though such a comparison
hides a part of a real cost. A part of the CPU time with transactional steps above is of that kind
too. 22 more rounds of 3 s with plain steps and 1 caller, in shuffled order against two copies of the
build before ([every run](results/2026-12-25/fixes-again.jsonl)), show no loss: -1.9% workflows per
second (2.5), where the two copies differ by 1.1% (3.4). A loss of a few percent is not ruled out.

A few fixes came after these runs and are not in them. A task that changes a setting on a pool's
connection now costs one request more when the connection comes back: 7 us on a turn of 116 us (10
pairs of runs, standard error 3.8). The steps of giong-durable change none. And whatever the journal
asks has a write of no rows in it, which a standby refuses: the statement that looks for a message
takes 51 us instead of 47 (pgbench, one client on the same machine, prepared, the median of 6 runs of
4 s in shuffled order, at most 1 us apart). A workflow that only takes steps asks for nothing while
it runs.

## Whole workflows of 5 steps

| Plain steps | conc 1 | conc 8 | conc 64 |
|---|---:|---:|---:|
| giong-durable, PostgreSQL: workflows/s | 1,029 | 4,534 | 16,627 |
| DBOS 0.7.0: workflows/s | 150 | 849 | 801 |
| giong-durable, file: workflows/s | 2,163 | 12,579 | 58,189 |
| giong-durable, PostgreSQL: p50, CPU per workflow | 0.84 ms, 0.63 ms | 1.60 ms, 0.29 ms | 3.69 ms, 0.09 ms |
| DBOS 0.7.0: p50, CPU per workflow | 6.59 ms, 5.80 ms | 9.01 ms, 3.28 ms | 78.2 ms, 3.81 ms |
| giong-durable, file: p50, CPU per workflow | 0.42 ms, 0.22 ms | 0.56 ms, 0.06 ms | 0.93 ms, 0.02 ms |

| Transactional steps | conc 1 | conc 8 | conc 64 |
|---|---:|---:|---:|
| no journal at all: workflows/s | 786 | 3,122 | 4,260 |
| giong-durable, PostgreSQL (`tx_step`): workflows/s | 534 | 2,119 | 2,794 |
| giong-durable, file: workflows/s | 549 | 1,928 | 3,492 |
| DBOS 0.7.0: workflows/s | 107 | 601 | 526 |
| giong-durable, PostgreSQL: p50, CPU per workflow | 1.72 ms, 1.40 ms | 3.55 ms, 1.29 ms | 22.5 ms, 1.19 ms |
| DBOS 0.7.0: p50, CPU per workflow | 9.28 ms, 7.99 ms | 12.9 ms, 4.45 ms | 117 ms, 5.67 ms |

CPU is that of the program and of the PostgreSQL server together.

The transactional rows do not promise the same. giong-durable's `tx_step` commits the record of
the step in the step's own transaction, so that its write happens exactly once. DBOS for Rust has
no such step in 0.7.0, and neither has the journal on a file: there the step commits first and is
recorded after, and a crash between the two runs it again.

## Where it loses

- **Against its own prototype** (commit `2930195`, never published; journal `pg` for plain steps,
  `pg-fold` for transactional ones); the percentages compare with it:

  | Workflows/s | conc 1 | conc 8 | conc 64 |
  |---|---:|---:|---:|
  | no step: prototype | 3,549 | 20,494 | 60,269 |
  | no step: giong-durable | 6,511 (+83%) | 25,698 (+25%) | 75,264 (+25%) |
  | 5 plain steps: prototype | 1,046 | 5,294 | 17,754 |
  | 5 plain steps: giong-durable | 1,029 (-2%) | 4,534 (-14%) | 16,627 (-6%) |
  | 5 transactional steps: prototype | 566 | 2,455 | 3,110 |
  | 5 transactional steps: giong-durable | 534 (-6%) | 2,119 (-14%) | 2,794 (-10%) |

  It is behind in every round with 5 plain steps and 1 or 8 callers, and in 14 of 15 with
  transactional ones. With 5 plain steps and 64 callers it is ahead in 3 rounds of 5, though the
  medians say 6% less; there the client takes 20 us of CPU time for a workflow where the
  prototype takes 15, and the server 70 us for both.

  What is behind it: the engine of today keeps a row for each workflow (its state, owner, input
  and outcome, which is what lets other processes take it over and what a query can show), and
  the prototype kept none. A workflow with steps writes that row twice, with four index entries,
  and the second time can never be a HOT update, since the end is what two of the indexes are
  about. With transactional steps there is a commit more as well, six instead of five: the
  prototype's caller put the end of the workflow into the last step's transaction by hand. A
  workflow without a step is one row in one commit, where the prototype makes two commits.

  What the changes since the engine's first build brought. The first three were measured one after
  the other, 5 rounds of 3 s, medians ([every run](results/2026-12-25/changes.jsonl), `2026-12-24`
  is that first build):

  - One commit for a workflow without a step: 6,054 instead of 3,035 of them a second with 1
    caller, 24,413 instead of 12,461 with 8 and 64,856 instead of 34,581 with 64. It had seemed to
    cost workflows of five plain steps 3 to 6%. Against two copies of the build before it no
    difference can be shown with 1 and 8 callers; with 64 a loss of about 2% remains possible
    ([every run](results/2026-12-25/one-commit.jsonl); `four arrays where it can` is a variant
    that was not kept).
  - A step's record as a plain insert, without a look whether it is there: 15,104 workflows of five
    plain steps a second with 64 callers instead of 11,488, from uneven rounds (9,877 to 16,128 and
    8,853 to 13,856). With 1 and 8 callers no clear difference.
  - A pool that uses its last connection first: 489 workflows of five transactional steps a second
    with 1 caller instead of 318. With 8 and 64 no difference.
  - Three changes in the client (a step's key is made without a format string, a workflow holds no
    room for what records it as stuck, fewer copies and wake-ups), against two copies of the build
    before them (`joined first statements`): 7% more workflows of five plain steps with 64 callers
    (standard error 2%, 10 rounds) and a fifth less of the client's CPU time; with 1 and 8 callers
    no clear difference ([every run](results/2026-12-25/client.jsonl)).
  - Sorting a batch by numbers was not measured alone. Statements that join the `BEGIN` of their
    transaction save a round trip, which shows over a network and not here, over the loopback.
  - Two commits of a worker on their way at a time won nothing clear and are not kept
    ([every run](results/2026-12-25/dropped.jsonl)).
- **Against no journal**, transactional steps run at 68%, 68% and 66% of the workflows per second
  with the journal in PostgreSQL. A short `UPDATE` is about the least that a step can do; the
  cost is per step, not a share: 0.4 to 0.5 ms of CPU time for the five and the start and end.
- **The file is one process's.** It is the fastest journal for plain steps, but no other process
  can take over what it holds, and a transactional step waits for two commits with it, the
  database's and the file's: with 8 callers it is behind the journal in PostgreSQL.

## Workflows that wait

20,000 workflows on one worker, each waiting for a message, 3 runs of
the same build ([`results/2026-12-25/waiting.jsonl`](results/2026-12-25/waiting.jsonl)):

| | PostgreSQL | file |
|---|---:|---:|
| memory per waiting workflow | 3.5 KB | 3.4 KB |
| CPU while they wait, of one core | 0.8% | 0.3% |
| CPU of the PostgreSQL server meanwhile, of one core | 5.3% | |
| a timer of 10 ms fires late by at most | 1.9 ms | 0.3 ms |
| all sent their message and finished in | 0.73 s | 0.17 s |

## Limits of these numbers

- **The machine**: a cloud VM with 4 vCPUs (Intel Xeon at 2.1 GHz, Linux 6.18, ext4 on virtio)
  that holds the callers, the engine and PostgreSQL 16.16. At `conc` 64 it is full: those cells
  measure CPU time as much as design. The slowest of the five rounds of a cell lies 9% to 43%
  below the fastest, so differences of a few percent say nothing; the raw data has all five.
- **Defaults**: PostgreSQL runs with its own (fsync and synchronous_commit on), but for
  `shared_buffers = 512MB` and `max_connections = 400`. DBOS runs with its own, but for a pool of
  a connection per caller and four more, as giong's side has. Both run on 2 worker threads.
- **DBOS is a larger product**: queues, a scheduler, a console and SDKs for other languages. What
  is compared is the cost of a durable step.
- **The same comparison a day earlier**, with the engine as it was then, is in
  [`results/2026-12-24/`](results/2026-12-24/).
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
