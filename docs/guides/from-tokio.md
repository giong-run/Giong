# Coming from Tokio

What changes when a Tokio service moves to giong: the runtime model, the names, and the crate for each job. Most code keeps its shape; the differences are where tasks run and who owns buffers.

## The model

- **Thread per core.** Each worker owns its ring, its tasks and its buffers. A task never moves to another thread, so futures need not be `Send`.
- **State per worker.** Build listeners, routers, pools and clients inside each worker's future. Per-worker state is an `Rc<RefCell<T>>`, never borrowed across an `.await`, rather than an `Arc<Mutex<T>>`.
- **Never block a worker.** One blocked call stops every task on that worker. Use `giong::fs`, `giong::net` and `giong::time`; heavy work goes to `std::thread::spawn` and comes back through `giong::sync::oneshot`.
- **Buffers by value.** The kernel uses a buffer after the call, so it is passed in and handed back: `stream.write_all(buf).await` returns `(io::Result<()>, buf)`.

## How a task starts, ends and is cancelled

Runtimes that all say `async`/`await` still differ in what a task is promised. The nine choices below are the ones named in "A Design Space Exploration of Async/Await" (Gray, Krishnamurthi and Crichton, OOPSLA 2026, [arXiv 2608.20677](https://arxiv.org/abs/2608.20677)), with the paper's name for each answer in capitals. `giong::spawn` answers every one as `tokio::spawn` does, except that giong never makes a ready `.await` yield; `giong::task::Scope` and `TaskGroup` are where the answers differ, on purpose.

| Choice | `giong::spawn` | `task::Scope` and `TaskGroup` |
|---|---|---|
| Eagerness: does calling an `async fn` run it? | LAZY. The call builds a future and runs nothing. `spawn` queues the task: its first poll comes with the worker's next batch of tasks, never inside `spawn`. | The same. A scope's children are polled only while `scope.run(..)` is awaited. |
| Suspension: does `.await` always yield? | DYNAMIC. An `.await` whose future is ready goes on without yielding, and giong has no budget that forces a yield, as Tokio's cooperative budget does. A loop that never waits holds its worker: call `giong::yield_now().await` in it. | The same. |
| Extent: how long may a task live? | INDEFINITE. Until its worker's main future ends, then for `Builder::shutdown_grace`. | DYNAMIC. No child of a `Scope` outlives `run`; no task of a `TaskGroup` outlives the group. |
| Reference strength: does the runtime keep a task alive? | STRONG. Dropping the `JoinHandle` detaches the task; it keeps running. | The scope or the group owns its tasks. |
| Destruction: what happens to a task at the end of its extent? | CANCELLED. Tasks still alive when the grace period ends are dropped. | `Scope::run` AWAITS: it returns once the body and every child have finished. A `TaskGroup` that is dropped CANCELS (aborts) what still runs. |
| Propagation: where does a failure in a task nobody awaits go? | NEVER to another task. A panic is caught, printed by the panic hook and kept for the `JoinHandle` (`JoinError::is_panic`); the worker goes on. A panic in a worker's main future shuts the runtime down and reaches the caller of `run`. | To the parent. A child of a `Scope` that returns `Err` cancels the other children and `run` returns that error; a child's panic unwinds out of `run`. A `TaskGroup` hands each result to `join_next`. |
| Awareness: can a task react to being cancelled? | UNAWARE. Cancelling is dropping the future at an `.await`: no error is delivered and no code runs after it except `Drop`. The task's I/O in flight is cancelled and its buffers are taken back. Shutdown is the one thing a task is told: `giong::shutdown_signal()` and `until_shutdown` resolve, and the task has the grace period to finish. | The same. A scope's deadline also arrives as a drop; `run` returns `Cancelled` (`GIONG-E0024`). |
| Direction: which way does cancelling travel? | TOP-DOWN. Dropping a future drops everything it awaits. A task started with `spawn` is not awaited by its spawner, so it is not cancelled with it: `JoinHandle::abort` cancels it. | Top-down through the whole tree: cancelling a scope drops its children, and their scopes with them. |
| Persistence: does a cancellation last? | Nothing to choose: a dropped future is never polled again. `giong::is_shutting_down()` stays true once set. | The same; `Scope::is_cancelled` stays true. |

What follows for a port: code that relied on Tokio's budget to interleave a busy loop needs a `yield_now`; cleanup belongs in `Drop`, or after a `shutdown_signal` for work that must finish; and work whose parts must all end together belongs in a `Scope`, not in detached tasks.

## Name for name

| Tokio | giong |
|---|---|
| `#[tokio::main]` | `giong::Builder::new().build()?.run(\|_\| async { .. })` or `giong::block_on` |
| `tokio::spawn` | `giong::spawn` (stays on the worker; no `Send`); `Handle::spawn_on` or `spawn_balanced` for other workers |
| `tokio::join!`, `select!` | `futures::join!`, `futures::select!` |
| `spawn_blocking` | `std::thread::spawn` + `giong::sync::oneshot` |
| `Arc<Mutex<T>>` in handlers | `Rc<RefCell<T>>` per worker, or a channel |
| `tokio::time::interval` | `giong::time::interval(period)`; missed ticks are skipped by default (`MissedTickBehavior::Burst` for Tokio's behaviour) |
| `tokio::signal::ctrl_c()` | `Builder::shutdown_on_signals(true)` + `giong::shutdown_signal().await` |
| `read(&mut buf)` / `write_all(&buf)` | `recv()` lends a buffer; `write_all(buf)` returns `(result, buf)` |
| `TcpListener::bind("localhost:8080")` | `TcpListener::bind("127.0.0.1:8080")`: IP addresses only (`GIONG-E0100`) |

`giong::sync` has what Tokio's `sync` module has: `mpsc`, `oneshot`, `broadcast` and `watch` channels, and `Mutex`, `RwLock`, `Semaphore` and `Notify`, which wait as tasks, serve every worker and plain threads, and are 1.2 to 2.5 times as fast as Tokio's within a worker (level across threads). Two differences on purpose: `watch::Receiver::borrow()` returns an `Arc<T>` snapshot rather than a read guard, and `watch::Sender::send` always stores the value, even with no receiver. `try_acquire_many` and mapped guards are not there.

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

Crates that need no runtime (serde, rustls) work as they are. WebSocket is giong-http's `websocket` feature. For a protocol giong has no crate for, a crate generic over a Tokio or futures-io stream runs through [giong-compat](../../giong-compat/README.md) (`giong_compat::Compat::new(stream)`), at the cost of a copy per byte. Crates that need the Tokio runtime itself (sqlx, reqwest, tonic's transport, most cloud SDKs) panic on a giong worker with "there is no reactor running".

## Let the tools find the rest

`giong check` reports the mistakes a port usually leaves: a blocking call inside async code (`GIONG-E5006`), a listener bound to a host name (`GIONG-E5007`), a `RefCell` borrow held across an `.await` (`GIONG-E5008`). `giong doctor` lists dependencies that need the Tokio runtime.
