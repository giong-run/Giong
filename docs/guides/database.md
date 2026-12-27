# Use a database

A local database for development in one command, forward-only migrations, and the pool pattern every giong service uses. PostgreSQL is shown; MySQL and Redis work the same way. A project from `giong new` starts on [SQLite](#sqlite), which needs nothing installed or started.

## Put one into your project

`giong new api --db postgres` starts a project with one. A project you have gets it with one command:

```sh
giong add postgres     # or mysql, or redis
```

It adds the crate, `DATABASE_URL` and the files for migrations, and prints the few lines that connect them in your code, with their places. It never edits your Rust code, and never adds a second SQL database: a project on SQLite stays on it, and takes Redis beside it. The [`giong add` page](../../giong-cli/README.md#giong-add) has the details.

## Start one for development

```sh
giong db up            # PostgreSQL, MySQL or Redis in Docker or Podman, for the crates the project uses
giong db new add_users # writes migrations/0002_add_users.sql
giong db migrate       # applies what is new
giong db status        # what is applied
```

`giong db up` gives the database a random password, a free port and a volume, and writes `DATABASE_URL` (or `REDIS_URL`) into `.env`, which only you can read and git ignores. Each checkout of the project gets its own container. `giong dev stop` stops it with the service and keeps its data; `giong db down` removes it, and `--volumes` deletes the data too. The [`giong db` page](../../giong-cli/README.md#giong-db) has every subcommand.

## Migrations

Migrations are plain SQL files, `migrations/NNNN_name.sql`, applied in order and never undone:

- Each PostgreSQL file runs in one transaction, unless its first line is `-- giong:no-transaction` (for `CREATE INDEX CONCURRENTLY` and the like).
- Each applied file is recorded with its SHA-256; changing a file that was already applied is refused. Write a new file instead.
- A file that fails names its line. One without a statement yet, as `giong db new` writes it, is left for when it has one.
- With a `DATABASE_URL` of your own (staging, production), `giong db migrate` and `giong db status` work on that database.

## One pool per worker

Build the pool inside each worker's future, from the environment. Nothing is shared between threads, so nothing is locked:

```rust
use giong_postgres::{Config, Pool};

fn main() -> std::io::Result<()> {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let config = Config::from_url(&url).expect("DATABASE_URL");
    giong::Builder::new().shutdown_on_signals(true).build()?.run(move |_worker| {
        let pool = Pool::new(config.clone(), 4);
        async move {
            let row = pool.query_one("SELECT count(*) FROM orders", &[]).await.unwrap();
            let n: i64 = row.get(0).unwrap();
            println!("{n} orders");
        }
    })
}
```

- `pool.query(..)`, `query_one`, `execute` share connections between tasks and pipeline their statements: a few connections serve hundreds of tasks.
- Transactions, `SET`, `LISTEN` and temporary tables need a connection of their own: `let mut conn = pool.get().await?;`. The pool's shared methods refuse them before sending anything. When `conn` is dropped, an open transaction is rolled back and the session is reset.
- Several writes for one request go in one transaction: `let tx = conn.transaction().await?;`, every statement on `tx`, then `tx.commit().await?`. Sent one by one with `pool.execute(..)` each is kept on its own, so an error between them leaves half of the work done.
- For a list of rows send one statement, not one per row: a join, or in PostgreSQL `WHERE id = ANY($1)` with `&ids` (a slice or a `Vec`). `IN ($1)` takes a single value.
- Size the pool for the transactions that run at once, plus one. Spread the database server's cores over the workers rather than giving each worker many connections.
- Every wait has a limit by default: connecting, a statement, the pool (`GIONG-E3009` when it runs out).

The [giong-postgres](../../giong-postgres/README.md), [giong-mysql](../../giong-mysql/README.md) and [giong-redis](../../giong-redis/README.md) pages have the whole API, the types and the limits.

## Test against the real database

`giong test` reads `.env`, so the tests see the `DATABASE_URL` that `giong db up` wrote. A project from `giong new --db postgres` already has an end to end test that does this, and a CI workflow that starts the same database as a service.

## SQLite

`giong new api` keeps its users in SQLite: the file `data/api.db`, made at the first start, with SQLite compiled in by rusqlite (feature `bundled`). Nothing to install, nothing to start, and `giong db migrate` and `status` work on the file (through the `sqlite3` shell). `giong db reset --yes` moves what is in the file aside, under a name with the time in it, and needs no shell: a running `giong dev` stops the service for it, then starts it on the empty database.

SQLite is a C library that does its reads and writes in the calling thread, so a query on a worker holds up every connection of that worker. The project's `src/db.rs` runs every query on giong's blocking lane instead:

```rust
let user = state
    .db
    .read(move |c| Ok(c.query_row(SELECT_ONE, [id], User::from_row).optional()?))
    .await?;
```

- `db.read(..)` runs the closure with one of a few read connections, `db.write(..)` with the one write connection, both on `giong::spawn_blocking` threads. The closure gets what it needs moved in and gives back owned values.
- The file is in WAL mode: reads run side by side and while a write runs. SQLite runs one write at a time whatever the number of connections, so writes queue for the write connection instead of failing with `database is locked`; `c.transaction()` inside `write` makes several statements one change.
- One `Db` is shared by every worker (it is the one thing a giong service shares, since SQLite allows one writer per file). One copy of the service owns the file: for several copies or machines, `giong new --db postgres` writes the same service on PostgreSQL.
- The tests open a file of their own each in the temporary directory, so they always run and never share rows.

## Not with sqlx or tokio-postgres

Crates that need the Tokio runtime (sqlx, tokio-postgres's runtime, most ORMs built on them) panic on a giong worker with "there is no reactor running". Use the giong crate for each database.
