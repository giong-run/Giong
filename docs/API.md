# The API at a glance

The main parts of giong, area by area, with the names to look up on [docs.rs](https://docs.rs/giong). For how to put them together, read [best practices](BEST_PRACTICES.md); for which crate does which job, [choose a crate](guides/choosing-crates.md).

## Five things to remember

1. `recv()` returns a `RecvBuf` borrowed from the worker's pool. **An empty buffer means
   the peer closed the connection.** Copy what you need and drop it; do not hold it across
   an `.await`.
2. `recv()`, `recv_from()` and `accept()` are cancel safe: a `timeout` around them loses no
   data, datagram or connection. The one-off operations (`read`, `read_from`, `read_at` on
   a pipe) are not: one that is dropped mid-flight can still take data that arrives before
   the kernel has processed the cancellation.
3. A datagram received with `recv_from()` lives in a pool buffer, so its longest payload is
   the buffer size minus 44 bytes (16 KiB − 44 by default). Longer ones are cut off and
   `is_truncated()` says so; raise `.recv_buffers(count, size)` or use `read_from()` with a
   buffer of your own. Do not mix the two kinds on one socket.
4. A `File` has no cursor: every read and write names its offset. Opened with
   `append(true)`, writes go to the end whatever the offset.
5. Timers fire at their deadline, to the precision of the kernel's wake-up (a 1 ms sleep
   takes about 1.05 ms on Linux), and never early.

## The runtime

| Area | API |
|---|---|
| Starting | `giong::block_on(fut)` for one thread; `Builder::new().workers(n).build()?.run(\|i\| async { .. })` for one worker per core |
| Configuration | `.workers(n)`, `.driver(DriverKind)`, `.pin_cores(bool)`, `.spin_before_park(duration)`, `.spin_when_busy(duration)`, `.max_send_delay(duration)`, `.precise_timers(bool)`, `.ring_entries(n)`, `.recv_buffers(count, size)`, `.raise_open_files_limit(bool)` (on by default), `.shutdown_on_signals(bool)`, `.shutdown_grace(duration)`, `.max_blocking_threads(n)`, `.compute_threads(n)`, `.compute_backlog(n)`; opt-in protections: `.hang_guard(duration)` (a worker that stays in one poll is reported on stderr with the task, `GIONG-E0027`), `.wait_guard(duration)` (a task stuck waiting in `giong::sync` is reported with the reason and the task that holds the lock, futurelocks included, `GIONG-E0029`), `.memory_limit(bytes)` (stay under the cgroup's or a given limit by giving memory back, pausing, refusing and cutting work, `GIONG-E0082`/`E0083`), `.short_polls_first(bool)` (short requests before CPU-heavy polls), `.lifo_slot(bool)` (a task woken by the running task is polled right after it, for request/response services with long run queues), `.recv_bundles(bool)` (one receive may fill several buffers, for bulk uploads and proxies), `.balance_by_cpu_time(bool)` (`TcpListener::bind_balanced` places a connection by how busy each worker is); `giong::driver_kind()` |
| Tasks | `spawn(fut) -> JoinHandle<T>`, `handle.abort()`, `yield_now()`; futures need not be `Send` |
| Blocking and CPU work | `spawn_blocking(f)` (blocking calls: `std::fs`, C libraries; up to 128 threads), `spawn_compute(f)` (CPU-heavy work on one thread per CPU, below the workers' priority), `try_spawn_compute(f)` (sheds with `GIONG-E0014` when the lane is behind); all `-> BlockingHandle<T>`; `Handle::spawn_blocking` / `spawn_compute` from any thread, `Handle::lane_stats()` |
| Time | `time::sleep`, `sleep_until`, `timeout(duration, fut)`, `interval(period)` / `interval_at(start, period)` (`Interval::tick`; missed ticks skipped by default, `MissedTickBehavior` to burst or delay) |
| Shutdown | `shutdown_signal()`, `until_shutdown(fut)`, `is_shutting_down()`, `Handle::shutdown()` |
| Scopes and groups | `task::Scope` (children that may borrow; none outlives `run`, and the first error cancels the rest; `Scope::with_timeout(duration)`, `Scope::with_deadline(at)`), `task::TaskGroup` (`spawn`, `join_next`; dropping it aborts them all), `task_local!`, `task::deadline()` |
| Across threads | `Handle::spawn_on(worker, \|\| async { .. }) -> RemoteJoinHandle<T>` (await or abort it from any thread), `Handle::spawn_balanced(\|\| async { .. })` (the first idle worker starts it), `Handle::least_loaded_worker()`, `sync::mpsc::unbounded()`, `sync::mpsc::bounded(n)` (senders wait when full), `sync::oneshot::channel()` (one value), `sync::broadcast::channel(n)` (every receiver gets every value), `sync::watch::channel(v)` (the latest value), `sync::Mutex`, `RwLock`, `Semaphore` and `Notify` (waiting as a task; 1.2 to 2.5 times as fast as Tokio's within a worker, 0.95 to 0.96 times across threads, [results](../bench/results/sync/vm-2026-12-08/README.md)) |
| Signals | `signal::listen(SignalKind::HANGUP)` and `.recv().await`, for any signal a program may handle; works alongside `shutdown_on_signals` |
| Processes | `process::Command` (the standard library's builder) `.spawn()` / `.status()` / `.output()`; `Child::wait` / `try_wait` / `wait_with_output` / `signal` / `kill`, watched through a pidfd on the ring (no thread, no `SIGCHLD` handler); piped stdio as `PipeReader` / `PipeWriter`; `process::pipe()`; this process's own `process::stdin()` / `stdout()` / `stderr()` |
| Errors | Every error giong raises starts with a code (`GIONG-E0102: no address found for …`) and links to its page in [docs/errors](errors/README.md); `error::code(&err)` returns it as a `Code` to match on |

## Network and files

| Area | API |
|---|---|
| TCP | `TcpListener::bind` / `bind_balanced` (busy workers hand new connections to idle ones) / `accept`, on an IP address (a host name is refused: `lookup_host` first), shared by the workers of one process and refused to any other; `TcpStream::connect` (host names resolved without blocking, Happy Eyeballs) / `recv` / `read` / `write` / `write_all` / `write_all_vectored` / `send_file` / `splice_to` / `shutdown` / `set_nodelay` / `set_keepalive` / `set_user_timeout` (Linux) |
| Names | `net::lookup_host("host:port")`; `net::Resolver` (`/etc/hosts`, then DNS over UDP and TCP, search list, cache) |
| UDP | `UdpSocket::bind` / `connect` (IP addresses); `recv_from` / `recv` (multishot, pool buffer); `read_from` / `read` (your buffer); `send_to` / `send`; `set_broadcast`; with the `unstable-udp-offload` feature, GSO (`send_segments_to`), GRO (`set_gro`), ECN and the local address of a datagram |
| Unix sockets | `UnixListener::bind` / `bind_addr` (abstract names too) / `accept`; `UnixStream::connect` / `pair`, with the same read and write methods as `TcpStream`, and `peer_cred`; `UnixDatagram::bind` / `unbound` / `pair` / `send_to` / `recv_from`; passing open descriptors to another process with `send_with_fds` / `recv_with_fds` on either (copies taken for the send, received ones never leaked when a future is dropped) |
| Between processes (Linux) | `ipc::IpcListener::bind(path, max_capacity)` / `accept`, `ipc::connect(path, capacity)`: messages through shared memory, set up over a Unix socket |
| Socket activation | `net::activated_sockets()`: the sockets systemd passes (`LISTEN_FDS`), by name; `.tcp_listener()` (and `unix_listener`, `udp_socket`, `unix_datagram`) on each worker |
| Files | `fs::File::open` / `create` / `options`; `read_at` / `write_at` / `write_all_at` / `sync_all` / `sync_data` / `allocate` / `metadata` / `len` / `close`; `fs::read`, `write`, `metadata`, `rename`, `remove_file`, `create_dir`, `remove_dir`, `read_dir`; `fs::Root::new(dir)` / `open` / `create` / `read` / `metadata` / `open_root` and `OpenOptions::open_in` for paths from requests or uploads: opened beneath the directory, with `..`, absolute paths and symbolic links refused by the kernel during the open (`openat2` `RESOLVE_BENEATH`, an io_uring operation) |

## Protection and diagnosis

| Area | API |
|---|---|
| Looking inside | `Handle::pulse(worker)` (counters and the task being polled, from any thread), `observe::snapshot()` (live tasks by the line that spawned them, timers, I/O, pools), `Handle::set_profiling` and `observe::take_profile()`, `observe::worker_stats()` (the current worker's counters, for leak checks in tests), `observe::install_panic_hook()` (a panic on a worker writes its backtrace from a thread of its own, without holding the worker up), `Handle::hangs()` (the hang guard's last reports), `Handle::memory()` (the memory limit, use, pressure and stage); [`giong-mcp`](../giong-mcp/README.md) serves them to AI agents over MCP; `metrics::Registry` writes the workers' and the process's counters, and the program's own, as OpenMetrics text for Prometheus (giong-web's `metrics::route` serves it) |
| Tenants | `budget::Budget::new(name, Limits::new().tasks(n).memory(bytes).io(n).compute(n))`; `budget.spawn(fut).await`, `budget.reserve(bytes).await`, `budget.spawn_compute(f).await`, `budget.enter(fut)`; `try_spawn` / `try_reserve` / `try_spawn_compute` refuse with `GIONG-E0080`; `budget::current()`, `budget.stats()`. Spawns and compute closures inside a budgeted task are charged to it; an I/O slot is held until the kernel completes the operation, even when its future was dropped; the compute lane serves budgets fairly by compute time and weight |
| Sandbox | `Builder::sandbox(Sandbox::best_effort().files(FileAccess::ReadOnly))` (or `require`, `audit`): each worker's io_uring ring runs only the operations giong submits (`IORING_REGISTER_RESTRICTIONS`); on Linux 7.0 every ring a covered thread creates later too, and opens for writing are refused by BPF filters; operations by path the sandbox does not allow fail with `GIONG-E0051`; `sandbox::report()` says which layers a worker got. io_uring stays on, where seccomp profiles block it |
| Record and replay | with the `unstable-record` feature, `Builder::record(dir)` or `GIONG_RECORD=dir` writes what each worker sees (task order, I/O results with the bytes received, clock reads) to one file per worker; `Builder::replay(file)` or `GIONG_REPLAY=file` runs the same program against it without the kernel, exactly as recorded, and stops at the first difference with `GIONG-E0042`; `record::Recording` reads, dumps and compares recordings |

## Behind a feature flag

| Area | API |
|---|---|
| Capability grants | With the `grants` feature, what a piece of work may use: `grant::Grant::builder(label)` with `connect`, `connect_private`, `listen`, `files`, `run`, or rules as text, and `grant.scope(\|\| work())`; what no rule gives fails with `GIONG-E0053` ([guide](guides/grants.md)). `grant::check`, `Effect` and `is_refusal` are in every build |
| Channels within one thread | with the `unstable-local-sync` feature, `sync::local::unbounded()` and `sync::local::bounded(n)`: the `mpsc` API for tasks of one worker, halves not `Send`, no lock and no atomic operation per value (one producer, unbounded: 7.0 ns a value against 11.3 for `local-sync`, by Monoio's authors, on Monoio, [results](../bench/results/core/local-2026-12-06/README.md)) |
| Arenas | With the `allocator-api` feature (Rust 1.100): `arena::Arena::new()` / `with_capacity(bytes)`, a per-request bump arena that implements the standard `Allocator` trait (`Vec::new_in(arena.clone())`), its blocks reused by the worker; the database clients' `query_in(sql, params, &arena)` puts a result's rows in it |

## The companion crates

| Area | API |
|---|---|
| HTTP | [`giong-http`](../giong-http/README.md): `Server::serve` / `serve_unix` / `serve_tls`, `Request`, `Response`, `BodySender` and `Trailers` for streamed bodies; `Server::max_queue_delay(d)` (admit only part of new requests while work waits longer than `d`, `503` with `GIONG-E1135`), `Server::spread_connections(true)` (a worker with more to do than the others closes connections, so that clients open new ones elsewhere); with `rescue`, `Server::rescue_after(d)` (an idle worker answers the requests waiting behind a worker held up in one handler; Linux); with `websocket`, WebSocket for servers and clients; with `acme`, certificates from Let's Encrypt that renew themselves (`acme::Acme`); with the `client` feature, `client::Client` (`get`, `post`, ... `send`, `preconnect`, `ping_idle_http2`), `client::Response`; with `http3`, `Server::serve_h3` and `ClientBuilder::http3` (Rust 1.85) |
| Web services | [`giong-web`](../giong-web/README.md): `Router`, `App`, `Req`, `Error`, `Middleware`; `middleware::{RequestId, Logger, Cors, Compression, Timeout, Metrics, RateLimit}`, `middleware::Jwt` (feature `jwt`), `middleware::Otlp` (feature `otlp`, OpenTelemetry traces); `Req::multipart`; `Req::cookie`, `SetCookie`, `Response::redirect`; `files::Dir` and `files::send` (static files: ranges, `304`); `metrics::route`; `json`, `Req::json`, `Req::form` and `Req::query` with `serde` |
| gRPC | [`giong-grpc`](../giong-grpc/README.md): `Server`, `Service`, `Channel`, `Status`, `Metadata`; `health::Health`, `reflection::Reflection`; code generated by [`giong-grpc-build`](../giong-grpc-build/README.md) in `build.rs` (no `protoc`) |
| Protocol Buffers | [`giong-proto`](../giong-proto/README.md): generated `…View::decode(&buf)?` views that borrow from the input; message structs and `Encode` for writing |
| QUIC | [`giong-quic`](../giong-quic/README.md) (Rust 1.85): `Endpoint::server` / `client`, `Connection`, `SendStream`, `RecvStream`, 0-RTT |
| TLS | [`giong-tls`](../giong-tls/README.md): `TlsAcceptor`, `TlsConnector`, `TlsStream` |
| PostgreSQL | [`giong-postgres`](../giong-postgres/README.md): `Client`, `Pool`, `Config`, `Row`, `Transaction`; one-dimensional arrays as `&[T]` and `Vec<T>`; several hosts with failover and `target_session_attrs`; TLS behind `tls` (on by default); with `stream`, `query_stream` (rows as they arrive, in about 256 KiB); with `listen`, `Pool::listen` and `Listener` (`LISTEN`/`NOTIFY`); with `copy`, `COPY` in and out |
| MySQL, MariaDB | [`giong-mysql`](../giong-mysql/README.md): `Client`, `Pool`, `Config`, `Row`, `Transaction`; `query_sets` (every result set of a stored procedure); with `stream`, `query_stream` |
| Redis | [`giong-redis`](../giong-redis/README.md): `Client`, `Pool`, `Config`, `cmd`, `Pipeline`, `PubSub`; TLS (`rediss://`) behind `tls` (on by default); with `cluster`, `Cluster` (Redis Cluster); with `sentinel`, `Config::sentinels` and `redis+sentinel://` |
| JSON | [`giong-json`](../giong-json/README.md): `parse`, `json!`, `Value`, `Options` (the limits); with `serde`, `giong_json::serde::from_slice` / `to_vec` for typed values |
| gzip, zlib, deflate | [`giong-flate`](../giong-flate/README.md): in one call or in steps, with a limit on the output |
| AI models | [`giong-gateway`](../giong-gateway/README.md): one OpenAI- and Anthropic-compatible address in front of local engines and the providers' own APIs; a program (`giong gateway`, `giong serve`) or a library |
| MCP servers | [`giong-mcp-server`](../giong-mcp-server/README.md): `Mcp`, `Tool`, `Prompt`, `Resource`, `Template`, `Updates`; `Call::ask` and `Call::once`; over HTTP and stdio, for MCP 2026-07-28 and the three versions before it |
| Tokio-ecosystem crates | [`giong-compat`](../giong-compat/README.md): `Compat::new(stream)` implements `AsyncRead`, `AsyncWrite` and `AsyncBufRead` from `tokio::io` and `futures_io` for `TcpStream`, `UnixStream` and `TlsStream`, for crates that take a stream and are driven by you (h2, tokio-rustls, tokio-tungstenite, hyper's `conn`, tokio-util's codecs) |

## Small programs

An HTTP service on every core, with [`giong-http`](../giong-http/README.md):

```rust,no_run
use std::time::Duration;
use giong::net::TcpListener;
use giong_http::{Request, Response, Server};

async fn handler(req: Request) -> Response {
    match (req.method(), req.path()) {
        ("GET", "/health") => Response::text("ok"),
        ("POST", "/echo") => Response::new(200).body(req.body().to_vec()),
        _ => Response::new(404),
    }
}

fn main() -> std::io::Result<()> {
    giong::Builder::new()
        .shutdown_on_signals(true)                  // Ctrl-C / SIGTERM stop it gracefully
        .shutdown_grace(Duration::from_secs(10))    // requests in progress are answered
        .build()?
        .run(|_worker| async {
            // Every worker binds its own listener on the same port (another process
            // cannot take it); the kernel spreads connections across cores.
            let listener = TcpListener::bind("0.0.0.0:8080").expect("bind");
            Server::new().serve(listener, handler).await;
        })
}
```

For HTTPS, turn on the `tls` feature and call `serve_tls` with a
[`giong_tls::TlsAcceptor`](../giong-tls/README.md).

A TCP echo server on every core, with the runtime alone:

```rust,no_run
use giong::net::TcpListener;

fn main() -> std::io::Result<()> {
    giong::Builder::new()
        .shutdown_on_signals(true)
        .build()?
        .run(|_worker| async {
            let listener = TcpListener::bind("0.0.0.0:8080").expect("bind");
            while let Some(Ok(stream)) = giong::until_shutdown(listener.accept()).await {
                giong::spawn(async move {
                    loop {
                        let Ok(data) = stream.recv().await else { return };
                        if data.is_empty() { return }       // peer closed
                        let reply = data.to_vec();
                        drop(data);                          // buffer back to the pool
                        if stream.write_all(reply).await.0.is_err() { return }
                    }
                });
            }
        })
}
```

UDP and files: receiving borrows a buffer from the worker's pool, and whatever you hand
to the kernel goes in by value and comes back with the result.

```rust
use giong::{fs, fs::File, net::UdpSocket};

async fn demo() -> std::io::Result<()> {
    let socket = UdpSocket::bind("127.0.0.1:9000")?;
    let (datagram, peer) = socket.recv_from().await?;      // multishot, cancel safe
    let reply = datagram.to_vec();
    drop(datagram);                                        // buffer back to the pool
    socket.send_to(reply, peer).await.0?;

    let file = File::create("log.txt").await?;
    file.write_all_at(b"hello\n".to_vec(), 0).await.0?;
    file.sync_all().await?;
    let text = fs::read("log.txt").await?;
    assert_eq!(text, b"hello\n");
    fs::rename("log.txt", "log.old").await
}
```

For a latency-sensitive service on dedicated cores:

```rust,no_run
fn main() -> std::io::Result<()> {
    let runtime = giong::Builder::new()
        .spin_before_park(std::time::Duration::from_micros(200))
        .build()?;
    runtime.run(|_worker| async { /* ... */ })
}
```

More to run, from a clone of the repository:

```bash
cargo run --release --example echo                # TCP echo server on port 7000
cargo run --release --example http                # hand-written HTTP/1.1 server on port 3006
cargo run --release --example udp_echo            # UDP echo server on port 7001
cargo run --release --example cat -- Cargo.toml   # read a file through the ring
```

A whole service, with PostgreSQL, a Redis cache and HTTPS, is in [examples/rest-api](../examples/rest-api/README.md).
