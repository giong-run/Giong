# giong-durable

Durable workflows inside a [giong](../README.md) service. A workflow is an async function that does its work in named steps. The result of each step is in a journal before the workflow goes on, so after a crash or a deploy it goes on from the step it had reached. The journal is your own PostgreSQL, or a file; there is no workflow server and no sidecar.

**Not published yet.** It is a member of the workspace and tested in CI; crates.io does not have it.

```toml
[dependencies]
giong = "1.6.37"
giong-durable = { version = "1.6.37", features = ["postgres"] } # and "http", "json", "listen"
giong-postgres = "1.6.37"
```

```rust,no_run
use giong_durable::postgres::PgJournal;
use giong_durable::{Durable, Failure, Run};
use giong_postgres::{Config, Pool};
use std::time::Duration;

type W = Run<PgJournal>;

async fn checkout(run: &mut W, order: i64) -> Result<String, Failure> {
    // In one transaction with its record: it happens once.
    let total: i64 = run
        .tx_step("reserve", async |tx| {
            let row = tx
                .query_one("UPDATE orders SET reserved = true WHERE id = $1 RETURNING total", &[&order])
                .await?;
            Ok(row.get("total")?)
        })
        .await?;

    // On another service: `key` is the same each time this step runs, and no other step has it.
    let charge = run.step("charge", async |key| Ok(charge(order, total, key).await?)).await?;

    // For days, through restarts, for a message.
    let cancelled: Option<String> = run.recv("cancel", Duration::from_secs(3 * 86_400)).await?;
    if cancelled.is_some() {
        run.step("refund", async |key| Ok(refund(&charge, key).await?)).await?;
        run.tx_step("release", async |tx| {
            tx.execute("UPDATE orders SET reserved = false WHERE id = $1", &[&order]).await?;
            Ok(())
        })
        .await?;
        return Err(Failure::new("cancelled by the customer"));
    }
    run.step("ship", async |key| Ok(ship(order, key).await?)).await?;
    Ok(charge)
}

async fn serve(url: &str) -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::new(Config::from_url(url)?, 16);
    PgJournal::migrate(&pool).await?;

    // One per worker. It goes on with the workflows that were left unfinished.
    let durable = Durable::builder(PgJournal::new(pool))
        .workflow("checkout", checkout)
        .open()
        .await?;

    // Durable when it returns: the order goes through, whatever happens to this process.
    // The input has the type that `checkout` takes, an i64: a plain 1042 would be refused.
    durable.start("checkout", "DH-1042", &1042i64).await?;
    // From another request, on any worker or process. A webhook that is delivered twice
    // stores one message.
    durable.send_once("checkout", "DH-1042", "cancel", "webhook-7", &"too slow".to_string()).await?;
    // The output, or the failure (GIONG-E0708).
    let charge: String = durable.call("checkout", "DH-1042", &1042i64).await?;
    println!("{charge}");

    // Before the process ends: other processes take over within a second.
    durable.shutdown(Duration::from_secs(10)).await?;
    Ok(())
}
# async fn charge(_: i64, _: i64, _: &str) -> std::io::Result<String> { Ok("ch_1".into()) }
# async fn refund(_: &str, _: &str) -> std::io::Result<()> { Ok(()) }
# async fn ship(_: i64, _: &str) -> std::io::Result<()> { Ok(()) }
```

What a workflow needs besides its input (a client, a URL, settings) is captured where it is registered, by an `async move` closure that calls the function:

```rust,no_run
# use giong_durable::{Durable, Failure, MemoryJournal, Run};
# use giong_http::client::Client;
use std::rc::Rc;

struct Shop {
    client: Client,
    payments: String,
}

async fn checkout(run: &mut Run<MemoryJournal>, shop: &Shop, order: i64) -> Result<(), Failure> {
    // ...
#   let _ = (run, &shop.client, &shop.payments, order);
    Ok(())
}

# async fn open(client: Client) -> Result<(), giong_durable::Error> {
let shop = Rc::new(Shop { client, payments: "https://payments.internal".into() });
let durable = Durable::builder(MemoryJournal::new())
    .workflow("checkout", async move |run, order| checkout(run, &shop, order).await)
    .open()
    .await?;
# let _ = durable;
# Ok(()) }
```

## What happens how often

| | |
|---|---|
| A workflow that was started | finishes, with an output or a failure, as long as some process runs its code |
| `tx_step`: what it writes to the journal's own database | once: the writes and the step's record are one transaction |
| `step`, `http` | once it is recorded, never again. When the process dies between the effect and the record, or another one took the workflow over there, it runs again with the same key: a service that honours idempotency keys has the effect once. A database that cannot store the record for a while (its disk is full, say) repeats nothing |
| A message | received once, in the order one sender sent them |
| Starting the same id again | with the same input, starts nothing and is answered by the first start; with another input, `GIONG-E0705`. On PostgreSQL that holds for all processes; a file journal knows the ids of its own worker only |

A failing step is tried 5 times over 15 seconds (`Retry` changes that per step, and `Failure::permanent` stops it). What it fails with is then recorded and returned to the workflow, which handles it or fails with it. A step that has failed three times and is tried again is reported on standard error, once a minute for each workflow and step name.

**To try for longer, give the step more attempts**, not the workflow a loop around it: `run.step_with("charge", Retry::new().attempts(u32::MAX), ..)` tries for as long as it takes, always with the same key. Each turn of a loop is another step with another key, and a service that had taken the money, and whose answer was lost, takes it again.

## Rules for a workflow's code

After a crash the code runs again from its beginning, with the steps it had finished answered from the journal. What it does between steps must therefore come out the same each time. The clock, random numbers, a configuration and other services belong in steps, and so does the order of a `HashMap`, which differs from process to process: use a `BTreeMap`, also in inputs, which are compared byte for byte.

- **Await each step where it is made.** `recv` and `join` have a timeout of their own; a step that a `select` or a timeout dropped leaves the workflow stuck, because nobody can say whether it happened.
- **Changing the code while workflows are under way:** branch on `run.version("change", 1)`. Workflows that older code took past that place get 0 and keep to their recorded path; those that reach it for the first time get 1, now and after every crash. The first answer holds for the whole workflow, in every turn of a loop. `Durable::versions` counts who still follows which. A step that was running when the old code stopped keeps its key, whatever steps the new code has before it, as long as it keeps its name.
- **An engine that finds the code on another path than the journal** stops that workflow, prints `GIONG-E0701`, and lists it in `Durable::stuck`; so it does when the code panics (`GIONG-E0713`). It guesses nothing and deletes nothing: the workflow is tried again when the process starts next, with the code fixed. Until then `Durable::status` says `Stuck` and calls for it get the error, on every worker, and `SELECT key, stuck FROM giong_durable_workflows WHERE stuck IS NOT NULL` lists all there are.
- **An error that a step returns is recorded**, so the workflow may act on it. A journal that does not answer is not told to the workflow: the code stops at that await and runs again from the journal.
- **Context:** a workflow runs in the context the engine was opened in, not in that of the task that starts it, which is gone after a crash. A budget or a capability grant that should bind a workflow is entered in the workflow's code ([an example](../docs/guides/grants.md#a-grant-in-a-durable-workflow)). A step that a grant refuses fails at once, and is not tried again. The journal's own file is written under the grants it was opened under.

## Waiting

`Run::sleep`, `Run::recv` and `Run::join` record until when they wait the first time the workflow gets there. A workflow that goes on after a crash waits for what is left. A waiting workflow is a task and an entry in a map; it holds no connection and no timer in the database.

`Run::start` starts another workflow as a step, and `Run::join` waits for its output. Messages and finishes in the same process wake the workflows that wait for them at once, on any worker. Those of other processes are looked for once a second (`Builder::poll`), with one query for up to 1,000 waiting workflows. With the `listen` feature and `PgJournal::with_notifications`, PostgreSQL's `NOTIFY` brings them at once.

## Journals

| Journal | |
|---|---|
| `postgres::PgJournal` (feature `postgres`) | Four tables in your own database, shared by any number of processes and workers. Any of them answers for any id. |
| `file::FileJournal` | One append-only log file per worker, written through giong's file I/O (io_uring on Linux), for a service of one process with no PostgreSQL. With several workers, each has its own workflows: send the requests for one id to one worker, and keep the number of files, since nobody goes on with a file that is not opened. |
| `MemoryJournal` | For tests. `tx_step` is there with `PgJournal` only: a workflow that uses it is tested on a PostgreSQL database. One without it can be written for any journal, `async fn checkout<J: Journal>(run: &mut Run<J>, ..)`. |

Both durable ones commit in groups: the records of one worker turn share one write and one flush, so throughput grows with the load.

**PostgreSQL.** Each engine holds a lease on the workflows it runs: one row, renewed three times in 30 seconds (`Builder::lease`). After `Durable::shutdown` the others take its workflows over within a second (`Builder::poll`), and within a lease one that began with a `tx_step` whose commit was still under way. When a process dies, they wait until its lease has run out, 30 seconds at most; so does a process that restarts alone. While the database does not answer, workflows wait where they are, and no step begins once the lease is in doubt. When it answers again, the workers keep what they had, also if every lease ran out meanwhile: nobody takes over from another before all had the time to renew. Workflows wait as well while the database's name leads to a standby, as it may during a failover: the journal believes nothing that a standby answers, and a `tx_step` does not begin on a server that says that it is one, as they do from PostgreSQL 14 on unless a pooler hides it. With `target_session_attrs=read-write` in the URL of its pool the journal does not connect to one at all; behind a pooler that is checked only as a connection opens, and the pooler may lead it to a standby later. If two executions meet all the same (a process that was suspended for a minute, say), the primary key of a step's record decides: the first stands, and the other stops. A message, the end of the workflow and a `tx_step` are taken only from the one that has the workflow. Every process that shares the journal must register the workflows it may take over; workflows nobody has registered wait. Before the database goes back to an earlier state (a backup is restored, a standby that was behind is promoted), stop every process that uses the journal: a workflow that is running goes on from what it remembers, and would report as done what the database has lost.

The database needs the encoding UTF8. `PgJournal::migrate` needs the right to create tables in the first schema of the connection's `search_path`; after that `SELECT`, `INSERT`, `UPDATE` and `DELETE` on the four tables are enough, and they are found in any schema of the path. Three of the tables have 400 rows named `filler` that are no workflow's (3 MB in all), from which PostgreSQL knows even in an empty table to look rows up by an index. `migrate` puts them back after a `TRUNCATE`; queries of your own leave them out with `WHERE key NOT LIKE 'filler %'`. `VACUUM` keeps the pages of these tables for what comes next (`vacuum_truncate` is off); `VACUUM FULL` gives them back to the disk, and workflows stand still while it runs. To load a dump that has only the data, `TRUNCATE` the four tables before it and run `migrate` after it. Through PgBouncer in transaction mode the journal works without `with_notifications`: `LISTEN` hears nothing there. A time limit of PgBouncer's own that a `tx_step` runs into (`idle_transaction_timeout`, say) looks like a connection that failed: the step runs eight times before that counts as a failed attempt.

**File.** The log is read batch by batch when it is opened. A last batch that a crash tore is cut off; damage before that is reported, and the file left as it is, since cutting there would lose acknowledged records. A failed write or `fdatasync` is never taken for a successful one: the journal opens the file again and makes sure of what is on the disk before it writes on. The log is written anew when most of it is dead. The format and what follows from it are in the documentation of `giong_durable::file`.

Finished workflows stay for 30 days (`Builder::forget_after`), so that their output can be read and a repeated start is recognised. After that they are deleted in small batches and their ids are free.

## Values

An input, an output, a step's result and a message are any of `()`, `bool`, the integers `u8` to `u64`, `i32` and `i64`, `f64`, `String`, `Vec<u8>`, an `Option` or a tuple of up to four of these, or, with the `json` feature, `Json<T>` for any serde type:

```rust,ignore
#[derive(Serialize, Deserialize)]
struct Order { id: i64, lines: Vec<Line> }

async fn checkout(run: &mut W, Json(order): Json<Order>) -> Result<String, Failure> { … }
```

The journal keeps the type with the value: code that asks for another one gets `GIONG-E0702` rather than a wrong number. In a `Json<T>`, give a new field `#[serde(default)]`, and old values still read. In an input, also leave the field out while it has nothing to say, `#[serde(default, skip_serializing_if = "Option::is_none")]`: inputs are compared byte for byte, and a request that is repeated after the deploy would be another one (`GIONG-E0705`).

## HTTP requests as steps

With the `http` feature, `Run::http` sends a request through a giong-http `Client` as a named step, with the step's key in an `Idempotency-Key` header:

```rust,no_run
# use giong_durable::{Failure, MemoryJournal, Run};
# use giong_http::client::Client;
# async fn w(run: &mut Run<MemoryJournal>, client: Client) -> Result<(), Failure> {
let answer = run
    .http("charge", &client, "POST", "https://payments.internal/charges", |req| req.body("42"))
    .await?;
match answer.status {
    200..=299 => {}
    402 => return Err(Failure::new("the card was declined")),
    // Nobody knows whether it was charged: that is not a decline.
    status => return Err(Failure::new(format!("no answer about the charge: {status}"))),
}
# Ok(()) }
```

A request that got no response, or one that says "not now" (408, 425, 429, 500, 502, 503, 504), is tried again with the same key, 5 times over 15 seconds; `Run::http_with` takes a `Retry`. The last response is recorded, whatever its status, and returned again on every replay.

## Error codes

`GIONG-E0700` to `GIONG-E0719` belong to this crate, each with a page under [`docs/errors/`](../docs/errors/README.md): what happened, and how to fix it.

| Code | Meaning |
|---|---|
| E0700 | the journal could not be read or written |
| E0701 | the workflow's code took another path than the journal has |
| E0702 | a recorded value does not decode as the type asked for, or is too large |
| E0703 | a step failed, and its attempts have run out |
| E0705 | a workflow with this id was started with another input |
| E0706 | another execution recorded this step first, or has the workflow now |
| E0707 | an HTTP step got no response |
| E0708 | the workflow finished with a failure |
| E0709 | a message for a workflow that is not running |
| E0710 | no workflow is registered under this name |
| E0711 | a name, an id or a topic that cannot be a key |
| E0712 | the engine was shut down |
| E0713 | the workflow panicked |

## Limits

- One value (an input, an output, a step's result, a message) has at most 256 MiB. A workflow's name and id have at most 511 bytes together.
- Waits follow the wall clock: setting it back lengthens them by as much.
- A workflow's recorded steps are read back into memory when it goes on after a crash. One that loops for ever grows its journal for ever: let it start its successor and finish.
- A file belongs to one worker: its ids are its own, and `Durable::send` reaches the workflows of its own journal only. With PostgreSQL, any worker reaches all of them.
- There are no queues with rate limits, no schedules and no user interface.
- A workflow is not cancelled from outside: let it `recv` a message for that. One that no code can finish any more is removed by hand, while no process that runs it is up:

  ```sql
  WITH gone AS (DELETE FROM giong_durable_workflows WHERE key = 'checkout/DH-1042' RETURNING run),
       s AS (DELETE FROM giong_durable_steps WHERE run IN (SELECT run FROM gone))
  DELETE FROM giong_durable_inbox WHERE run IN (SELECT run FROM gone);
  ```
- Rust 1.85, for async closures; giong itself builds on 1.80.

## Tests

```bash
cargo test -p giong-durable --all-features
```

The PostgreSQL tests start a server of their own from `GIONG_PG_BIN`, `/usr/lib/postgresql/<version>/bin` or `PATH`, and are skipped with a message when there is none (`GIONG_PG_REQUIRED=1`, as in CI, makes that a failure). `GIONG_DURABLE_PG` points them at a running one.

Beside the behaviour every journal must have (`tests/common/suite.rs`, run on each), there are:

- **Crashes** (`tests/crash.rs`): processes that run workflows are killed with `SIGKILL` at random moments, on PostgreSQL several of them on the same tables, until every workflow has finished. Each `tx_step` must have happened exactly once, each plain step's effect once under its key, and every message arrived once.
- **A journal that fails** (`src/tests.rs`, `src/tests/answers.rs`): every call may fail before or after it took effect, on three engines of which some lose their lease or are shut down.
- **Journals that answer alike** (`src/alike.rs`): random calls on a file and on PostgreSQL, compared with the same calls on the journal in memory.
- **Power loss** (`src/file/tests/power_loss.rs`): what a disk may hold after a power loss, for random sets of writes that were not flushed, against a model of what was acknowledged.

```bash
# More of each, for a change to the engine or a journal.
GIONG_DURABLE_CRASH_KILLS=1000 GIONG_DURABLE_CRASH_WORKFLOWS=20000 cargo test --release -p giong-durable --all-features --test crash
GIONG_DURABLE_SEEDS=0,1000 cargo test --release -p giong-durable --all-features --lib random_faults
GIONG_DURABLE_POWER_LOSS=0,400 cargo test --release -p giong-durable --all-features --lib power_loss
```

What a workflow costs, against DBOS for Rust on the same machine and against no journal at all, with raw data: [`bench/durable/`](../bench/durable/README.md).
