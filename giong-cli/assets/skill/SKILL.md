---
name: giong
description: Write, review and debug Rust services on the giong async runtime and its crates (giong-http, giong-web, giong-grpc, giong-tls, giong-quic, giong-postgres, giong-mysql, giong-redis, giong-json, giong-mcp, giong-mcp-server, giong-gateway), and port Tokio code to giong. Use whenever a Cargo.toml depends on a giong crate or the user asks for giong.
---

# giong

giong is a thread-per-core async runtime for Rust: one worker per core, each with its own
io_uring ring (epoll where io_uring is blocked; kqueue on macOS; I/O completion ports on
Windows), and its own crates for a whole service with no Tokio
underneath. The API is strict and stays on major version 1: one way to do each thing,
coded errors that say how to fix them, releases that only add.

Read the README of the crate you are using before writing code against it. Once a project
was built, the one of the exact version it uses is on disk, beside the crate's source:
`ls ~/.cargo/registry/src/*/giong*/README.md` (`$CARGO_HOME` instead of `~/.cargo` when it is
set). The `references/` folder next to this file, when there is one (the zip from
`https://giong.run/skills/giong.zip` has it), holds the same READMEs, the best practices, the
deployment notes and the error code index. With neither, read
`https://giong.run/docs/<crate>.md`. The API reference is on docs.rs
(`https://docs.rs/<crate>`); the index for models is `https://giong.run/llms.txt`.

## Rules that are easy to get wrong

1. **No macros.** Start with `giong::Builder::new().shutdown_on_signals(true).build()?.run(|_worker| async { .. })`
   (one future per worker) or `giong::block_on(fut)` (one thread, and in tests). There is no
   `#[giong::main]` and no `#[giong::test]`.
2. **Build per-worker things inside the worker's future**: listeners, `Router`s (an `App`
   is not `Send`), database pools (`Pool::new(config.clone(), 4)`), HTTP clients. Clone
   configuration into the closure.
3. **Futures need not be `Send`.** A task stays on its worker. Per-worker state is
   `Rc<RefCell<T>>`, never borrowed across an `.await`; across workers use `Arc` of
   immutable data, atomics, or `giong::sync`: channels (`mpsc`, `oneshot`, `broadcast`,
   `watch`) and `Mutex`, `RwLock`, `Semaphore`, `Notify`, which wait as tasks and serve
   every worker. Tokio's `sync` module is not needed.
4. **Never block a worker.** No `std::fs`, `std::net`, `std::thread::sleep` or long loops
   on it. Use `giong::fs`, `giong::net`, `giong::time`. Blocking calls go to
   `giong::spawn_blocking(f).await`, CPU-heavy work to `giong::spawn_compute(f).await`
   (threads below the workers' priority). Call `giong::yield_now().await` in long loops.
5. **`bind` takes IP addresses**: `TcpListener::bind("0.0.0.0:8080")`, never
   `"localhost:8080"` (`GIONG-E0100`). Every worker binds the same port. `TcpStream::connect`
   resolves names itself; `giong::net::lookup_host` resolves them without blocking.
6. **Buffers move.** `stream.recv().await?` lends a pool buffer: copy what you need, drop it,
   do not hold it across an `.await`; an empty buffer means the peer closed. A write takes
   its buffer by value and gives it back: `let (result, buf) = stream.write_all(buf).await;`.
7. **Cancel safety**: `recv`, `recv_from`, `accept` are cancel safe (a `timeout` around them
   loses nothing); `read`, `read_from`, `read_at` on a pipe are not; a dropped `write_all`
   may have sent part of its buffer. Wrap every wait for another party in
   `giong::time::timeout(duration, fut)`.
8. **Errors**: every giong error starts with a code (`GIONG-E0102: ... Fix: ...`) and links to
   its page. Match on `giong::error::code(&err)`, never on the message. When you meet a code,
   read its page (`giong explain <CODE>`, `references/errors.md`, or
   `https://github.com/giong-run/Giong/blob/main/docs/errors/<CODE>.md`) and apply its fix.
9. **Database pools**: `pool.query(..)`, `query_one`, `execute` for standalone statements
   (they pipeline across tasks). Transactions, `SET`, `LISTEN`, temporary tables and `USE`
   are refused on the pool: run them on `let mut conn = pool.get().await?;`, which comes back
   with its session reset. Redis: `pool.take()` for `WATCH` and blocking commands.
   Writes that belong together go in one transaction, or an error between them leaves half:
   `let tx = conn.transaction().await?;`, every statement on `tx`, then `tx.commit().await?`
   (dropped without it, all is rolled back). In PostgreSQL send the last writes with the
   commit, in one round trip: `tx.commit_with([(sql1, &[&a]), (sql2, &[&b])]).await?`. Run
   before it what decides whether to commit. For a list of rows send one statement, not one per
   row: a join, or in PostgreSQL `WHERE id = ANY($1)` with `&ids`.
10. **giong-web handlers** are `async fn(Req<S>) -> Result<Response, Error>`. Use `?`: a giong
    error becomes the right status (an unreachable database is a `503`), anything else a
    `500` whose cause is logged, never sent. `req.param::<T>("id")?`, `req.query::<T>()?`,
    `req.json::<T>()?`, `req.form::<T>()?`, `json(200, &value)`, `Error::not_found("code", msg)`.
11. **Shutdown**: `shutdown_on_signals(true)` and `shutdown_grace(Duration)` on the builder;
    `giong::until_shutdown(fut)` around waits in your own accept loops.
12. **A request can arrive twice.** A client that gets no answer sends the same request again,
    also after the service crashed and restarted; the result must be as if it had been sent once.

## Which crate for which job

Take the first that fits:

| Job | Use | Not |
|---|---|---|
| HTTP/1.1, HTTP/2 server | `giong-http` (`Server::serve`, `serve_tls` with feature `tls`) | hyper, axum |
| Routing, JSON, middleware | `giong-web` (`Router`, `RequestId`, `Logger`, `Cors`, `Compression`, `Timeout`, `RateLimit`, `Metrics`; `Jwt` with feature `jwt`, `Otlp` with feature `otlp`; `Req::multipart` for uploads, `Req::cookie` and `SetCookie`, `Response::redirect`) | axum, tower-http, jsonwebtoken, multer, opentelemetry-otlp |
| WebSocket | `giong-http` feature `websocket` (`giong_web::websocket` with giong-web's) | tokio-tungstenite |
| Static files, downloads | giong-web's `files::Dir` (`.route()`, `.send(&req, path)`) and `files::send` | tower-http's `ServeDir` |
| Metrics for Prometheus | `giong::metrics::Registry` and giong-web's `metrics::route` | prometheus, metrics |
| Locks, semaphores, notifications | `giong::sync::{Mutex, RwLock, Semaphore, Notify, watch, broadcast}` | `tokio::sync` |
| HTTP client | `giong-http`, feature `client` (`client::Client`, one per worker) | reqwest |
| TLS | `giong-tls` (`TlsAcceptor`, `TlsConnector`) | tokio-rustls |
| Certificates from Let's Encrypt | `giong-http` feature `acme` (`acme::Acme`): got and renewed by the server | certbot, rustls-acme |
| gRPC | `giong-grpc`, code from `giong-grpc-build` in `build.rs` (no `protoc`) | tonic |
| Protocol Buffers | `giong-proto` (views over the buffer) | prost |
| HTTP/3, QUIC | `giong-http` feature `http3`, `giong-quic` (Rust 1.85) | quinn, h3 |
| PostgreSQL | `giong-postgres` (`Pool` per worker) | sqlx, tokio-postgres |
| SQLite | rusqlite (feature `bundled`), every call inside `giong::spawn_blocking`: one write connection and a few read connections in WAL mode, shared by the workers (`src/db.rs` of `giong new`) | sqlx, a query on a worker |
| MySQL, MariaDB | `giong-mysql` | sqlx, mysql_async |
| Redis | `giong-redis` | redis-rs, fred |
| Files, timers, names | `giong::fs`, `giong::time`, `giong::net::lookup_host` | `tokio::fs`, `tokio::time` |
| An MCP server: tools, prompts and data for AI agents | `giong-mcp-server` (`Mcp`, `Tool`, `Call::ask`) | rmcp |
| One address in front of local models and paid APIs | `giong-gateway`, `giong serve <model>` | LiteLLM |
| Looking inside a running service | `giong-mcp` | |

Crates that need no runtime (serde, rustls, `futures::join!`/`select!`) work as they are.
A crate generic over a Tokio or futures-io stream (h2, tokio-rustls, hyper's `conn`) runs
through `giong_compat::Compat::new(stream)`, only for a protocol giong has no crate for
(WebSocket has one: giong-http's `websocket` feature). **A crate that needs the Tokio runtime (sqlx, reqwest,
tonic's transport, most cloud SDKs) panics on a giong worker** with "there is no reactor
running": replace it, or run it on a Tokio runtime in a thread of its own behind a channel.

## Porting from Tokio

| Tokio | giong |
|---|---|
| `#[tokio::main]` | `giong::Builder::new().build()?.run(\|_\| async { .. })` or `giong::block_on` |
| `tokio::spawn` | `giong::spawn` (stays on the worker; no `Send`); `Handle::spawn_on` / `spawn_balanced` for other workers |
| `tokio::join!`, `select!` | `futures::join!`, `futures::select!` |
| `spawn_blocking` | `giong::spawn_blocking` for blocking calls, `giong::spawn_compute` for CPU-heavy work |
| `Arc<Mutex<T>>` in handlers | `Rc<RefCell<T>>` per worker, or a channel |
| `tokio::time::interval` | `giong::time::interval(period)` (missed ticks skipped by default; `MissedTickBehavior::Burst` for Tokio's) |
| `tokio::sync::{Mutex, Semaphore, Notify, watch, broadcast}` | `giong::sync::{..}`, the same shape; `watch` hands out `Arc<T>` snapshots |
| `tokio::signal::ctrl_c()` | `Builder::shutdown_on_signals(true)` + `giong::shutdown_signal().await` |
| `read(&mut buf)` / `write_all(&buf)` | `recv()` lends a buffer; `write_all(buf)` returns `(result, buf)` |

## A service, start to finish

```rust
use giong::net::TcpListener;
use giong_web::middleware::{Logger, RequestId};
use giong_web::{json, Error, Req, Response, Router, Server, Sink};
use serde::Serialize;

#[derive(Serialize)]
struct User { id: u64, name: String }

async fn get_user(req: Req<()>) -> Result<Response, Error> {
    let id: u64 = req.param("id")?;   // "abc" is a 400 that names `id`
    json(200, &User { id, name: "Ada".into() })
}

fn main() -> std::io::Result<()> {
    giong::Builder::new()
        .shutdown_on_signals(true)
        .build()?
        .run(|_worker| async {
            let app = Router::new()
                .get("/users/{id}", get_user)
                .layer(RequestId::new())
                .layer(Logger::new(Sink::Stdout))
                .build(());
            let listener = TcpListener::bind("0.0.0.0:8080").expect("bind");
            Server::new().serve(listener, app).await;
        })
}
```

`cargo add giong giong-web serde --features serde/derive,giong-web/serde`, then `giong dev --background`
(see Local development below; `cargo run` without the giong command).

## The giong command

`cargo install giong-cli` installs `giong`: one command per job, the same on every
project. Every command takes `--json` and reports each problem with a `GIONG-E50xx` code,
the cause and the fix.

| You want | Run |
|---|---|
| Start a project | `giong new api` (a users API on SQLite; templates `web`, `grpc`, `worker`; `--db postgres`, `mysql`, `sqlite`, `redis`, comma-separated, or `none`; `--tls`) |
| A store in the project I have | `giong add postgres`, `mysql` or `redis` (crate, variable, files; put the lines it prints, `snippets` with `--json`, into the code, the last of each file first) |
| Teach this project to your agent | `giong ai init` (`giong new` does it) |
| Work on it | `giong dev --background`, once (see Local development) |
| Is my machine right? | `giong doctor` |
| What is wrong with my code? | `giong check --json`, then `giong fix` |
| What does this error mean? | `giong explain GIONG-E0102` |
| Run the tests | `giong test` (on io_uring, then on epoll; reads `.env`) |
| A database | `giong db up`, `giong db migrate` |
| A newer giong release | `giong upgrade` (all giong crates at once; `--dry-run` first) |

`giong new` writes a project that builds and passes its tests: the service, an end to end
test, migrations, `.env.example`, a Dockerfile, a CI workflow and fast dev builds. Extend it
rather than starting from an empty `main.rs`. `giong fix` applies only fixes that need no
judgement (the compiler's, clippy's, `giong check`'s own, `cargo fmt`'s); the rest needs a decision.
In the build sandbox, which is on in new projects on Linux 5.19 or newer, it shows what the
compiler and clippy suggest and does not apply it when macros of other crates, such as serde's, are
in the build (`GIONG-E5082`): read each change, and make it by hand if it is right.

## Local development

One project folder, one runner, on this machine, like `npm run dev`:

1. At the start, run `giong dev --background`. It builds, starts the service, waits until
   it serves, prints its address (`http://127.0.0.1:PORT`) and returns; if one already runs
   for this project, it reports that one, or fails with `GIONG-E5022` when you asked for
   another binary or address than it serves. A failed build says why (`GIONG-E5009`) and keeps
   watching: fix the code.
2. Edit the code. `giong dev` rebuilds and swaps the service by itself, without refusing a
   connection. `giong dev restart` starts it again without a change to the code.
3. After each edit, `giong dev wait --json` returns once the build of the files as they are
   now serves (exit 0), or with the error that stopped it (exit 1); then try it with `curl`
   on the printed address.
4. `giong dev status --json` says whether it is building, serving or failed (`state`) and its
   `urls`; when it failed, `failure` says why (`code`, the compiler's text or the service's last
   lines in `detail`, `fix`). After a `500`, `recent_errors` has the cause, which the response
   leaves out. `giong dev logs --lines 100` shows the service's output and requests.
5. `giong dev stop` when you are done. `giong dev status --all` lists every project on this
   machine.

Do not run the service with `cargo run`, `cargo build --release`, Docker or a second
terminal. One `giong dev` per checkout: in a git worktree, start its own and leave the
runners you did not start. It takes the next free port when the project's is in use, and
prints it.

## Testing

- `giong::block_on(async { .. })` in a plain `#[test]`.
- giong-web without a socket: `app.handle(Request::from_bytes(b"GET /users/7 HTTP/1.1\r\nHost: t\r\n\r\n").unwrap())`,
  then check `resp.status()` and `giong_web::Error::of(&resp)`.
- Run the suite again with `GIONG_DRIVER=epoll`: containers without io_uring use it.

## Debugging a running service

When a giong service is slow, stuck or leaking, ask it instead of guessing. The service
keeps `let _mcp = giong_mcp::start_from_env(&runtime.handle());` alive; run it with
`GIONG_MCP=127.0.0.1:7777 GIONG_MCP_TOKEN=<16+ characters>` and connect:

```sh
claude mcp add --transport http giong http://127.0.0.1:7777/mcp --header "Authorization: Bearer $GIONG_MCP_TOKEN"
```

Tools: `overview` (memory, descriptors, each worker, warnings such as a blocked worker with
the line that spawned the task), `workers`, `tasks` (live tasks by spawn line: a count that
keeps growing is a leak), `sources` (database pools), `profile` (where the workers spend their
time), `slow_requests` (why each route is slow) and, with giong-web, `routes`.
Log `giong::driver_choice()` at start-up to see which driver each worker got and why.

## Platforms and deployment

- Production: Linux. io_uring needs 6.0+ and the three io_uring system calls; otherwise
  epoll, by itself. macOS (kqueue) and Windows (I/O completion ports) run every crate,
  correct, tuned less than Linux: for developing, and for services that have to run there. Unix
  sockets on Windows need Windows 10 version 1803 or later.
- Docker works with no settings (epoll under the default seccomp profile). For io_uring,
  use the seccomp profile from `references/deployment.md`; `GIONG_DRIVER=io_uring` refuses
  to start without it. Workers follow the container's CPU quota.
- Rust 1.80+, 1.85 for giong-quic and giong-http's `http3`, 1.89 for giong-gateway's `jobs`.

## Before finishing a change

1. Nothing blocks a worker. 2. Every wait has a deadline. 3. No `RefCell` borrow across an
`.await`. 4. Pools, clients and routers are per worker. 5. Errors matched by code. 6.
Transactions on `pool.get()`, and several writes for one request are one transaction. 7.
No Tokio-runtime crate on a worker. 8. Tests pass with `GIONG_DRIVER=epoll` too. 9. `giong
check --json` reports nothing new.
