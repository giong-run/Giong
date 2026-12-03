# giong-durable

Durable workflows inside a giong service: no workflow server, no sidecar. A workflow is an
ordinary async function that does its work in named steps; each step's result is journaled
before the workflow goes on, and after a crash the workflow runs again with its finished
steps replayed from the journal.

**Status: unstable.** A workspace member, tested in CI, not published yet; the API may
still change. The prototype answered one question first: what does a durable step cost
here, compared with Restate and DBOS on the same machine? The answer, with raw data, is in
[`bench/durable/`](../bench/durable/README.md).

```rust
use giong_durable::{file::FileJournal, Durable, Journal, Run, Error};

async fn checkout(run: &mut Run<impl Journal>) -> Result<u64, Error> {
    let order: u64 = run.input()?;
    let total = run.step("price", || price(order)).await?;
    let key = run.key(); // the same in every execution: an idempotency key
    let charge = run.step("charge", || payments.charge(order, total, key)).await?;
    run.step("ship", || warehouse.ship(order)).await?;
    Ok(charge)
}

// One per worker:
let durable = Durable::new(FileJournal::open(format!("data/journal-{worker}.log"))?);
let mut run = durable.start(order_id, &order_id).await?;
let out = checkout(&mut run).await?;
run.finish(out).await?;

// After a restart:
for mut run in durable.recover().await? {
    giong::spawn(async move { let out = checkout(&mut run).await?; run.finish(out).await });
}
```

## Journals

| Journal | Feature | How a record becomes durable |
|---|---|---|
| `file::FileJournal` | | giong's own: one append-only log file per worker, written through giong's file I/O (io_uring on Linux), no database and no blocking threads. The appends of one worker turn share one write and one `fdatasync`; records carry a CRC-32C, and a batch a crash tore is cut off on open. |
| `sqlite::SqliteJournal` | `sqlite` | One SQLite file per worker, WAL, `synchronous = FULL`. The appends of one worker turn share one transaction (one fsync), run on giong's blocking lane. |
| `postgres::PgJournal` | `postgres` | The same group commit as one multi-row `INSERT` into `giong_durable_journal`. |
| `Run::tx_step` on `PgJournal` | `postgres` | The record is inserted **inside the step's own transaction**: the step's writes and its record commit together, so the step never runs twice and never half-happens. |
| `MemoryJournal` | | In memory, for tests. |

The `http` feature adds `Run::http` (below), on any journal.

A workflow made only of transactional steps needs no durable write of its own:
`Durable::start_deferred` writes the start record in the first step's transaction (a plain
step still makes it durable before it runs), `Run::tx_finish` writes the finish in the last
step's, and each step's records go to PostgreSQL with its `COMMIT` in one round trip
(giong-postgres `Transaction::commit_after`).

Every journal refuses a second record at the same place: a second start of an id fails
alone with `GIONG-E0705` (the rest of its batch is written), and when two executions of one
workflow race, the second to record a step gets `GIONG-E0706`.

Group commit per worker tick: the first append of a batch spawns a flusher task that yields
once, so every other task that is ready in the same turn appends to the same batch, then
commits the batch and wakes every task waiting on it. While a commit is in flight, new
appends gather in the next batch, so batches grow with load and a lone workflow pays one
commit per step.

## HTTP requests as steps

With the `http` feature, `Run::http` sends a request through a giong-http `Client` as the
next step:

```rust
let charge = run
    .http(&client, "POST", "https://payments.internal/charges", |req| req.json(body))
    .await?;
```

The step is named `"{method} {url}"` and the request carries the step's `Run::key()` in an
`Idempotency-Key` header. Any response, whatever its status, is recorded and returned again
on replay without sending anything. A request that gets no response (refused, timed out)
records nothing and fails with `GIONG-E0707`. Calling again, or recovering later, sends it
again with the same key, so a server that honours the header acts once.

PostgreSQL requests to the journal's own database are steps already, with no key needed:
`Run::tx_step` commits the step's writes and its record together.

### Why requests, and not every I/O completion

The prototype planned to journal below the step level, from giong's own I/O completions
through the record/replay hooks (giong's `unstable-record`). That would replay a crashed
workflow exactly, but it could not go on from there. The workflow's sockets, TLS sessions
and open transactions died with the process. Code that resumed after replaying their
completions would go on using connections that no longer exist. Replay without the kernel
works for debugging (giong's record/replay stops with `GIONG-E0044` where the recording
ends), not for recovery. A request on a pooled client opens, uses and returns its
connection within the step. A step boundary is a point where nothing live crosses, so that
is where replay can stop and the workflow can go on for real. To debug a workflow that
failed, record its worker with giong's record/replay and replay it there.

## Waiting: durable sleep and messages

A workflow can wait for days, through restarts, without holding anything but its task:

```rust
// Remind the customer in three days, counted from the first time the workflow got here.
run.sleep("reminder", Duration::from_secs(3 * 86_400)).await?;
run.step("remind", || mail.remind(order)).await?;

// Wait up to a week for an approval; None if it does not come.
let approved: Option<bool> = run.recv("approval", Duration::from_secs(7 * 86_400)).await?;

// From the approval webhook (retried by its sender, hence the key):
durable.send(order_id, "approval", &true, Some(&webhook_delivery_id)).await?;
```

- `Run::sleep(name, duration)` records the deadline (wall clock, milliseconds) as a step the
  first time the workflow gets there. A workflow recovered after a crash waits only for what
  is left; one recovered after the deadline does not wait.
- `Run::recv(topic, timeout)` records its deadline the same way, then the message (or its
  absence) as a step. Messages are taken in the order they were stored, each once: the
  receiver records the message, then marks it consumed; a message recorded but not marked
  (a kill between the two) is marked when the step replays.
- `Durable::send(to, topic, value, key)` stores the message durably; a second send with the
  same key stores nothing. `Run::send(to, topic, value)` sends from inside a workflow as a
  step, keyed with that step, so a workflow that runs the step again does not send twice.
- Receivers in the same process, on any worker, wake as soon as a message is stored.
  Messages stored by other processes are found at the next poll: once a second by default,
  `Durable::with_poll` to change it; each poll is one query per waiting workflow. With
  PostgreSQL, the `listen` feature removes the wait (below).
- `Run::start_child(id, input)` starts another workflow as a step and returns its `Run`
  to run, or `None` when an earlier execution started it already (it is then finished, or
  `Durable::recover` hands it back). `Run::join(child, timeout)` waits for its output with
  a recorded deadline, then records the output (or its absence) as a step. Workflows
  finishing in the same process wake the parent at once.
- Across processes, with PostgreSQL (feature `listen`): journals built with
  `PgJournal::new(pool).with_notifications()` send a `pg_notify` on the `giong_durable`
  channel, with the workflow's id, for every message they store and every finish they
  record, in the same statement. `PgJournal::listener()`, spawned once per process, listens
  on its own connection and wakes only the workflows waiting on the id it hears, on every
  worker; when its connection is opened again (notifications may have been lost), it wakes
  every waiting workflow, which looks again. With a listener running, the poll only covers
  that case and can be set much longer. Off by default, notifications cost nothing. On,
  they cost about 10% of throughput on transactional steps (B') at conc 1, 8 and 64, and
  2-6% on plain steps at conc 8 and 64 (4-vCPU VM, `bench/durable/README.md`): finishes
  are notified a batch per worker turn, because notifying inside each finishing
  transaction cost 45% at conc 64 (PostgreSQL serializes notifying commits).
- Messages live in the journal (records in the log file, `messages` in the SQLite file,
  `giong_durable_messages` in PostgreSQL) and are deleted with their workflow by
  `compact` and `forget`.

## The file journal

`FileJournal` needs no database and no dependency beyond giong. Its format, recovery and
limits:

- The file starts with `GIONGJL1`; each record is framed with its length and a CRC-32C.
  One batch (the appends of one worker turn, ended by a commit record that names where the
  batch starts) is one write and one `fdatasync`, and the next batch is written only after
  that, so a crash can tear only the last batch. On open the log is read batch by batch up
  to the first record that is cut short or fails its CRC. If no later batch follows, that
  is the torn last batch: it is zeroed (`cut_on_open` says how many bytes), and every
  acknowledged record survives.
- The file is grown with zeros a few MiB ahead of the log, so that each `fdatasync`
  flushes data blocks only, with no file size or extent change to journal.
- The index of live records is in memory (about 40 bytes per entry and per message, plus
  topics and keys); the values stay in the file and are read when asked for. `compact` and
  `forget` append delete records, and once dead bytes outweigh live ones (and pass 1 MiB)
  the log is rewritten with only its live records into `<path>.new`, made durable and
  renamed over the old file.
- One journal per file: opening takes an exclusive lock on `<path>.lock` (Unix), and a
  second open fails.
- Damage before the last batch (a flipped bit on the disk, say) is told apart from a tear
  by the commit records of the batches after it: those batches were written after the
  damaged one was acknowledged. The journal then refuses to open with `GIONG-E0700` and
  leaves the file as it is, rather than drop acknowledged records. Damage in the last
  batch cannot be told from a tear and is cut like one.

Against the SQLite journal on the same disk, 5-step workflows with plain steps on one
worker (`bench/durable-journal.sh`, medians of 5 rounds in
`bench/results/durable-journal`): the same workflows per second at conc 1 (1.02x, within
the disk's noise), 1.19x at conc 8 and 1.50x at conc 64, with 7%, 17% and 39% less CPU
per workflow and a lower p99 at every concurrency.

## Retention

Finished workflows stay in the journal until the application removes them:
`journal().compact(older_than)` deletes the step records of workflows finished more than
`older_than` ago and keeps their start and finish, so a second start of the id is still
refused and `Durable::output(id)` still returns the output; `journal().forget(older_than)`
deletes them entirely, freeing the ids. Both also delete the finished workflows'
messages. Each journal stamps records with its database's
clock (`at`, milliseconds) and indexes finish records by it.

## Rules a workflow follows

- The choice of steps depends only on the input and on earlier steps' values. On replay,
  a step whose name differs from the recorded one stops the workflow with `GIONG-E0701`
  instead of corrupting it.
- A plain step's effects outside the journal may happen again if the process dies between
  the effect and its record. Give them an idempotency key: `Run::key()` names the next step
  the same way in every execution. `tx_step` has no such gap for writes to the journal's
  own database.
- A step's return type is part of the journal: changing it for workflows in flight is a
  `GIONG-E0702` decode error. Rename the step instead.
- To change the steps of a workflow while some are in flight, branch on
  `run.version("change", latest)` where the code changed. A workflow that older code
  recorded past that point gets 0 and keeps to its recorded path. A workflow that reaches
  it for the first time records `latest` and takes the new path, on every replay too.
  `Durable::versions("change")` counts the unfinished workflows that recorded each version,
  and those that recorded none, to tell when a branch can go.

## Error codes

`GIONG-E0700` to `GIONG-E0719` belong to this crate: the `Durable*` variants of
`giong::error::Code`, each with a page under [`docs/errors/`](../docs/errors/README.md).
`Error::code()` returns it, and an `Error` turned into an `io::Error` keeps it for
`giong::error::code`. Used so far:

| Code | Meaning |
|---|---|
| E0700 | The journal could not be read or written |
| E0701 | Replay divergence: the workflow asked for a different step than it recorded |
| E0702 | A recorded value does not decode as the type the step asks for |
| E0703 | A transactional step's own statements failed; it was rolled back, nothing recorded |
| E0705 | A workflow with this id was already started |
| E0706 | Another execution of the same workflow recorded this step first (two processes recovered it, say); the losing step's transaction is rolled back |
| E0707 | A request step (`Run::http`) failed before it had a response; nothing recorded |

## Known limits

- Versioning is per change point (`Run::version`). `Durable::versions` cannot tell a
  workflow that older code took past the change point from one that has not reached it
  yet: both count as `unrecorded`. Version 0's branch can go once every workflow it counts
  was started by the new code.
- Deadlines follow the wall clock: setting it back lengthens every wait by as much.
- A message is stored in the journal it is sent through. With a log file or SQLite (one file per worker),
  send through the worker that runs the receiving workflow; with PostgreSQL, any worker.
- Without the `listen` feature (and always with a log file or SQLite), messages and finished children
  from other processes are found at the waiting workflow's next poll, not at once.
- Steps are explicit: `run.step`, `run.tx_step`, `run.http`. There is no journaling below
  the step level, for the reason given under "Why requests".
- The `sqlite` feature needs Rust 1.89 (rusqlite 0.41 and later, the first with a current
  bundled SQLite); the rest builds on giong's 1.80. `scripts/msrv.sh` checks both.

## Crash injection

`tests/crash.rs` runs workflows in a child process and kills it with SIGKILL at random
moments, again and again, until a run finishes them all, then checks that each
transactional step's write happened exactly once, that each plain step's effect (keyed with
`Run::key()`) exists exactly once however often the step ran, and that every workflow
finished with the right output. Each workflow also sends itself a message, sleeps, and
receives it: the test checks that it got it exactly once, and that one message per
workflow was stored. Measured 2026-11-30 with 20,000 workflows of 5 steps: 1,000 kills on
the SQLite journal (2,115 steps ran again after a kill) and 1,000 on the PostgreSQL journal
(1,121 plain steps ran again; every transactional step exactly once), no violation, no
message received twice or left unmarked. On bare metal (AMD EPYC 4345P, before messages
were added): 1,000 kills on each, passed. The default run is 40 kills of 200 workflows:

```bash
GIONG_DURABLE_CRASH_KILLS=1000 GIONG_DURABLE_CRASH_WORKFLOWS=20000 \
GIONG_DURABLE_PG=postgres://postgres@127.0.0.1:5433/postgres cargo test --release --all-features --test crash
```

## Tests

```bash
cargo test -p giong-durable --all-features
```

The PostgreSQL tests start a throwaway server (a fresh cluster on a Unix socket, killed
when the test binary exits) from `GIONG_PG_BIN`, `/usr/lib/postgresql/<version>/bin` or
`PATH`, and are skipped with a message when there is none (a failure with
`GIONG_PG_REQUIRED=1`, as in CI). `GIONG_DURABLE_PG` points them at a running server
instead, such as the one `bench/durable/pg.sh start` runs on port 5433.
