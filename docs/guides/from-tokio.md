# Coming from Tokio

What changes when a Tokio service moves to giong: the runtime model, the names, and the crate for each job. Most code keeps its shape; the differences are where tasks run and who owns buffers.

## The model

- **Thread per core.** Each worker owns its ring, its tasks and its buffers. A task never moves to another thread, so futures need not be `Send`.
- **State per worker.** Build listeners, routers, pools and clients inside each worker's future. Per-worker state is an `Rc<RefCell<T>>`, never borrowed across an `.await`, rather than an `Arc<Mutex<T>>`.
- **Never block a worker.** One blocked call stops every task on that worker. Use `giong::fs`, `giong::net` and `giong::time`; calls that wait go to `giong::spawn_blocking`, and work that keeps a CPU busy to `giong::spawn_compute`.
- **Buffers by value.** The kernel uses a buffer after the call, so it is passed in and handed back: `stream.write_all(buf).await` returns `(io::Result<()>, buf)`.

## How a task starts, ends and is cancelled

Runtimes that all say `async`/`await` still differ in what a task is promised. The nine choices below are the ones named in "A Design Space Exploration of Async/Await" (Gray, Krishnamurthi and Crichton, OOPSLA 2026, [arXiv 2608.20677](https://arxiv.org/abs/2608.20677)), with the paper's name for each answer in capitals. `giong::spawn` answers every one as `tokio::spawn` does, except that a ready `.await` on a lock, a semaphore or a `oneshot` never yields; `giong::task::Scope` and `TaskGroup` are where the answers differ, on purpose.

| Choice | `giong::spawn` | `task::Scope` and `TaskGroup` |
|---|---|---|
| Eagerness: does calling an `async fn` run it? | LAZY. The call builds a future and runs nothing. `spawn` queues the task: its first poll comes with the worker's next batch of tasks, never inside `spawn`. | The same. A scope's children are polled only while `scope.run(..)` is awaited. |
| Suspension: does `.await` always yield? | DYNAMIC. An `.await` whose future is ready goes on without yielding, until the task has used up a budget of 128 for each poll, much as with Tokio's cooperative budget: then the next one that counts yields. What counts are the `mpsc`, `broadcast` and `watch` channels, sleeps that are already over, and I/O that a system call finishes at once. `Mutex`, `RwLock`, `Semaphore`, `Notify`, `oneshot` and futures of your own do not. A loop over those holds its worker: call `giong::yield_now().await` in it. | The same. |
| Extent: how long may a task live? | INDEFINITE. Until its worker's main future ends, then for `Builder::shutdown_grace`. | DYNAMIC. No child of a `Scope` outlives `run`; no task of a `TaskGroup` outlives the group. |
| Reference strength: does the runtime keep a task alive? | STRONG. Dropping the `JoinHandle` detaches the task; it keeps running. | The scope or the group owns its tasks. |
| Destruction: what happens to a task at the end of its extent? | CANCELLED. Tasks still alive when the grace period ends are dropped. | `Scope::run` AWAITS: it returns once the body and every child have finished. A `TaskGroup` that is dropped CANCELS (aborts) what still runs. |
| Propagation: where does a failure in a task nobody awaits go? | NEVER to another task. A panic is caught, printed by the panic hook and kept for the `JoinHandle` (`JoinError::is_panic`); the worker goes on. A panic in a worker's main future shuts the runtime down and reaches the caller of `run`. | To the parent. A child of a `Scope` that returns `Err` cancels the other children and `run` returns that error; a child's panic unwinds out of `run`. A `TaskGroup` hands each result to `join_next`. |
| Awareness: can a task react to being cancelled? | UNAWARE. Cancelling is dropping the future at an `.await`: no error is delivered and no code runs after it except `Drop`. The task's I/O in flight is cancelled and its buffers are taken back. Shutdown is the one thing a task is told: `giong::shutdown_signal()` and `until_shutdown` resolve, and the task has the grace period to finish. | The same. A scope's deadline also arrives as a drop; `run` returns `Cancelled` (`GIONG-E0024`). |
| Direction: which way does cancelling travel? | TOP-DOWN. Dropping a future drops everything it awaits. A task started with `spawn` is not awaited by its spawner, so it is not cancelled with it: `JoinHandle::abort` cancels it. | Top-down through the whole tree: cancelling a scope drops its children, and their scopes with them. |
| Persistence: does a cancellation last? | Nothing to choose: a dropped future is never polled again. `giong::is_shutting_down()` stays true once set. | The same; `Scope::is_cancelled` stays true. |

What follows for a port: code that relied on Tokio's budget to interleave a busy loop over what giong's does not count (locks, semaphores, `Notify`, `oneshot`) needs a `yield_now`; cleanup belongs in `Drop`, or after a `shutdown_signal` for work that must finish; and work whose parts must all end together belongs in a `Scope`, not in detached tasks.

## Name for name

| With Tokio | On giong |
|---|---|
| `#[tokio::main]` | `giong::block_on(fut)` for one thread; `Builder::new().workers(n).build()?.run(\|i\| async { .. })` runs the closure's future on every worker |
| `tokio::spawn(fut)` | `giong::spawn(fut)`: the task stays on the worker that spawned it, so the future need not be `Send`. From another thread or for another worker: `Handle::spawn_on`, `Handle::spawn_balanced` |
| `JoinHandle`, `abort()` | the same: `handle.await` is `Err` for a task that panicked or was aborted |
| `tokio::join!`, `tokio::select!` | `futures::join!` and `futures::select!` from the `futures` crate, which need no runtime |
| `spawn_blocking(f).await` | `giong::spawn_blocking(f).await` for calls that wait, and `giong::spawn_compute(f).await` for work that keeps a CPU busy: compute threads run below the workers' priority, so network work keeps its latency. A worker that blocks holds up every connection it owns |
| `Arc<Mutex<T>>` shared by handlers | state per worker in an `Rc<RefCell<T>>`, built inside `run(\|_\| async { .. })` and not borrowed across an `.await`. What every worker must see goes through atomics or a channel |
| `tokio::sync::{Mutex, RwLock, Semaphore, Notify, watch, broadcast}` | `giong::sync::{Mutex, RwLock, Semaphore, Notify, watch, broadcast}`, the same shape; the differences are under the table |
| `tokio::time::{sleep, sleep_until, timeout}` | `giong::time::{sleep, sleep_until, timeout}` |
| `tokio::time::interval` | `giong::time::interval`. Missed ticks are skipped by default; `set_missed_tick_behavior(MissedTickBehavior::Burst)` for Tokio's default |
| `tokio::signal::ctrl_c()` | `Builder::shutdown_on_signals(true)`, then `giong::shutdown_signal().await`, or `giong::until_shutdown(fut)` around a wait |
| `tokio::signal::unix::signal(SignalKind::hangup())` | `giong::signal::listen(SignalKind::HANGUP)?`, then `.recv().await` |
| `tokio::process::Command` | `giong::process::Command`: the same builder, `spawn`, `status().await`, `output().await`; a child's pipes are `PipeReader` / `PipeWriter`, read and written with owned buffers |
| `tokio::io::{stdin, stdout}` | `giong::process::{stdin, stdout}` |
| `stream.read(&mut buf)`, `stream.write_all(&buf)` | `stream.recv().await?` lends a buffer from the worker's pool; a write takes its buffer by value and hands it back: `let (result, buf) = stream.write_all(buf).await;` |
| tonic and prost | `giong-grpc` with `giong-grpc-build` in `build.rs` (no `protoc`), messages as `giong-proto` views |
| quinn, h3 | `giong-quic`; giong-http's `http3` feature for HTTP/3 |
| sqlx, tokio-postgres, redis-rs, reqwest, axum | `giong-postgres`, `giong-mysql`, `giong-redis`, `giong-http`'s client, `giong-web`. Crates that are handed a stream (h2, tokio-rustls, tokio-tungstenite) run through `giong_compat::Compat::new(stream)`; see [Choose a crate for the job](choosing-crates.md) |
| `TcpListener::bind("localhost:8080")` | `TcpListener::bind("127.0.0.1:8080")`: IP addresses only (`GIONG-E0100`) |

`giong::sync` has most of what Tokio's `sync` module has: `mpsc`, `oneshot`, `broadcast` and `watch` channels, and `Mutex`, `RwLock`, `Semaphore` and `Notify`, which wait as tasks, serve every worker and plain threads, and are 1.2 to 2.5 times as fast as Tokio's within a worker (level across threads). Two differences on purpose: `watch::Receiver::borrow()` returns an `Arc<T>` snapshot rather than a read guard, and `watch::Sender::send` always stores the value, even with no receiver. `Barrier`, `OnceCell`, `SetOnce`, `try_acquire_many` and mapped guards are not there.

## The crate for each job

| Job | Instead of | Use |
|---|---|---|
| HTTP server | hyper, axum | [giong-http](../../giong-http/README.md) |
| Routing, JSON, middleware | axum, tower-http | [giong-web](../../giong-web/README.md) |
| HTTP client | reqwest | giong-http with feature `client` |
| TLS | tokio-rustls | [giong-tls](../../giong-tls/README.md) |
| gRPC | tonic | [giong-grpc](../../giong-grpc/README.md) |
| PostgreSQL | sqlx, tokio-postgres | [giong-postgres](../../giong-postgres/README.md) |
| MySQL | sqlx | [giong-mysql](../../giong-mysql/README.md) |
| Redis, Redis Cluster, Sentinel | redis-rs, fred | [giong-redis](../../giong-redis/README.md) (features `cluster`, `sentinel`) |
| WebSocket | tokio-tungstenite | giong-http with feature `websocket` |
| Locks, semaphores, `watch`, `broadcast` | `tokio::sync` | `giong::sync` |
| Metrics for Prometheus | prometheus, metrics | `giong::metrics`, giong-web's `middleware::Metrics` and `metrics::route` |
| File uploads, JWT, rate limits, traces | multer, jsonwebtoken, tower_governor, opentelemetry-otlp | giong-web: `Req::multipart`, `middleware::Jwt` (feature `jwt`), `middleware::RateLimit`, `middleware::Otlp` (feature `otlp`) |
| HTML forms, cookies, redirects | axum's `Form` and `Redirect`, axum-extra's `CookieJar` | giong-web: `Req::form` (feature `serde`), `Req::cookie` and `Response::cookie(SetCookie::new(..))`, `Response::redirect` |

Crates that need no runtime (serde, rustls) work as they are. WebSocket is giong-http's `websocket` feature. For a protocol giong has no crate for, a crate generic over a Tokio or futures-io stream runs through [giong-compat](../../giong-compat/README.md) (`giong_compat::Compat::new(stream)`), at the cost of a copy per byte. Crates that need the Tokio runtime itself (sqlx, reqwest, tonic's transport, most cloud SDKs) panic on a giong worker with "there is no reactor running".

## Let the tools find the rest

`giong check` reports the mistakes a port usually leaves: a blocking call inside async code (`GIONG-E5006`), a listener bound to a host name (`GIONG-E5007`), a `RefCell` borrow held across an `.await` (`GIONG-E5008`). It lists the dependencies that need the Tokio runtime too (`GIONG-E5004`), as `giong doctor` does.
