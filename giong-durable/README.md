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
use giong_durable::{Durable, Journal, Run, Error};

async fn checkout(run: &mut Run<impl Journal>) -> Result<u64, Error> {
    let order: u64 = run.input()?;
    let total = run.step("price", || price(order)).await?;
    let key = run.key(); // the same in every execution: an idempotency key
    let charge = run.step("charge", || payments.charge(order, total, key)).await?;
    run.step("ship", || warehouse.ship(order)).await?;
    Ok(charge)
}

// One per worker:
let durable = Durable::new(SqliteJournal::open(format!("data/journal-{worker}.db"))?);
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

## Retention

Finished workflows stay in the journal until the application removes them:
`journal().compact(older_than)` deletes the step records of workflows finished more than
`older_than` ago and keeps their start and finish, so a second start of the id is still
refused and `Durable::output(id)` still returns the output; `journal().forget(older_than)`
deletes them entirely, freeing the ids. Each journal stamps records with its database's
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

- Versioning is per change point (`Run::version`). Nothing tells when the last workflow on
  an old branch has finished, so the application decides when to drop that branch.
- Steps are explicit: `run.step`, `run.tx_step`, `run.http`. There is no journaling below
  the step level, for the reason given under "Why requests".
- The `sqlite` feature needs Rust 1.89 (rusqlite 0.41 and later, the first with a current
  bundled SQLite); the rest builds on giong's 1.80. `scripts/msrv.sh` checks both.

## Crash injection

`tests/crash.rs` runs workflows in a child process and kills it with SIGKILL at random
moments, again and again, until a run finishes them all, then checks that each
transactional step's write happened exactly once, that each plain step's effect (keyed with
`Run::key()`) exists exactly once however often the step ran, and that every workflow
finished with the right output. Measured 2026-11-29 with 20,000 workflows of 5 steps:
1,000 kills on the SQLite journal (4,873 steps ran again after a kill) and 1,000 on the
PostgreSQL journal (2,381 plain steps ran again; every transactional step exactly once), no
violation. The default run is 40 kills of 200 workflows:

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
