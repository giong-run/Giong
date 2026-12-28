# Where the code is

The crates of the workspace and the files of the runtime. [AGENTS.md](../../AGENTS.md) has the
rules; this page is for finding the place.

## Crates

| Path | Crate | What it is |
|---|---|---|
| `.` | `giong` | the runtime: executor, io_uring and epoll drivers, TCP/UDP/Unix sockets, files, timers, channels, child processes, pipes, signals |
| `giong-http/` | `giong-http` | a strict HTTP/1.1 and HTTP/2 server library (bodies whole or streamed both ways; HTTP/2 through ALPN or prior knowledge, `src/h2/`), HTTPS behind the `tls` feature; an HTTP/1.1 and HTTP/2 client (proxies, gzip, streamed bodies; HTTP/2 in `src/client/h2.rs`) behind `client`; HTTP/3 for both behind `http3` (Rust 1.85; `unstable-http3` is its old name); WebSocket for both behind `websocket` (`src/websocket/`, `src/client/websocket.rs`; Autobahn in `autobahn/`); certificates that renew themselves behind `acme` (`src/acme/`, tests in `tests/acme.rs` and `scripts/acme-pebble.sh`; the answer to the authority's check is giong-tls' `src/acme.rs`) |
| `giong-tls/` | `giong-tls` | TLS on rustls' handshake, with its own TLS 1.3 record layer and its own ML-KEM, ML-DSA, X25519 and P-384 (`src/pq/`) beside *ring*; post-quantum key exchange on by default |
| `giong-postgres/` | `giong-postgres` | a PostgreSQL client and per-worker pool |
| `giong-mysql/` | `giong-mysql` | a MySQL and MariaDB client and per-worker pool |
| `giong-redis/` | `giong-redis` | a Redis client (RESP3) with Pub/Sub and a per-worker pool |
| `giong-web/` | `giong-web` | a router, middleware (request ids, JSON-line logs, CORS, gzip, timeouts; `tracing` spans behind `tracing`) and JSON on giong-http |
| `giong-mcp/` | `giong-mcp` | an MCP server that lets agents read a running service's workers, tasks, pools and profiles |
| `giong-mcp-server/` | `giong-mcp-server` (new in 1.6.39) | a library for writing MCP servers: a tool, prompt or resource is an `async fn`, its JSON Schema is asked of the argument type's `Deserialize` (`src/schema.rs`), arguments are read strictly (`src/de.rs`); prompts, resources and URI templates (`src/prompt.rs`, `src/resource.rs`), news of changed resources (`src/updates.rs`); questions to the user, with what the client holds meanwhile signed (`src/ask.rs`, `src/seal.rs`); JSON-RPC and both generations of MCP in `src/protocol.rs`, Streamable HTTP in `src/http.rs`, stdio in `src/stdio.rs`; codes `GIONG-E4500`-`E4519`. `scripts/mcp-conformance.sh` runs MCP's official suite against `examples/conformance.rs`, with the known gaps in `conformance/` |
| `giong-compat/` | `giong-compat` | `Compat`: Tokio and futures-io `AsyncRead`/`AsyncWrite`/`AsyncBufRead` for giong's streams, for transport-generic crates (h2, tokio-rustls, tokio-tungstenite, hyper's `conn`) |
| `examples/rest-api/` | `rest-api` (not published) | a complete REST API: PostgreSQL, a Redis cache, HTTPS; its test needs PostgreSQL and redis-server; `Dockerfile` and `compose.yaml` run it in containers |
| `giong-proto/` | `giong-proto` (new in 1.1) | Protocol Buffers decoded as views over the receive buffer (no copy, no allocation); message structs for encoding; codes `GIONG-E4001`-`E4008`. `conformance/` holds Google's conformance testee and the differential tests against prost |
| `giong-grpc-build/` | `giong-grpc-build` (new in 1.1) | generates giong-proto messages and giong-grpc service traits, servers and clients from `.proto` files at build time, parsed in Rust by protox (no `protoc`) |
| `giong-grpc/` | `giong-grpc` (new in 1.1) | gRPC servers and clients on giong-http's HTTP/2: the four kinds of call, deadlines, cancellation, metadata, gzip, health and reflection; codes `GIONG-E4101`-`E4110`. `interop/run.sh` runs gRPC's interoperability cases against grpc-go (needs Go); `tests/generated/` and `src/generated/` hold generated code that `tests/generated.rs` keeps current (`GIONG_GRPC_REGENERATE=1` rewrites it) |
| `giong-quic/` | `giong-quic` (new in 1.3) | QUIC on giong's UDP sockets, one endpoint per worker, TLS 1.3 from rustls, the engine underneath its own (`src/native/`), or quinn-proto with `GIONG_QUIC_ENGINE=quinn`; codes `GIONG-E3601`-`E3605`. Needs Rust 1.85, the one crate above giong's 1.80 |
| `examples/proto-hello/` | `proto-hello` (not published) | giong-grpc-build and giong-proto in one small program |
| `examples/grpc-hello/` | `grpc-hello` (not published) | a gRPC server and client: a unary method and a server stream, health and reflection |
| `giong-cli/` | `giong-cli` (new in 1.5) | the `giong` command (`new`, `dev`, `check`, `test`, `db`, `top`, `bench`, `mcp` and the rest in `src/cmd/`; `gateway` and `serve` run giong-gateway's command); project templates in `templates/` |
| `giong-json/` | `giong-json` (new in 1.6.9) | strict JSON with limits and coded errors, insertion-ordered objects, exact numbers, safe Rust, no dependencies |
| `giong-flate/` | `giong-flate` (new in 1.6.9) | deflate, zlib and gzip, compression and decompression in safe Rust (vector checksums and a BMI2 decode loop aside), limits against decompression bombs |
| `giong-gateway/` | `giong-gateway` (new in 1.6.23) | an OpenAI- and Anthropic-compatible gateway in front of local model engines (llama.cpp, Ollama, MLX, vLLM, SGLang): passthrough of both APIs with SSE, Anthropic requests translated for engines that speak only OpenAI's API (`src/translate.rs`), slots and a late-binding queue per model, routing that keeps a conversation on the engine holding its prompt cache (`src/route.rs`, policies in `src/pool.rs`), failing engines set aside and requests sent again, engines loading a model waited for and health checks (`src/health.rs`), engines it starts itself (`src/launch.rs`), the `giong-gateway` command that `giong gateway` and `giong serve` run (`src/bin/giong-gateway/`, engine picking in `serve.rs`), cancellation, API keys checked by SHA-256 digest (`src/auth.rs`), rate limits per model and key set right from the engine's `usage` (`src/limit.rs`), OpenAI's and Anthropic's own APIs as engines and the marks for their prompt caches (`src/cloud.rs`), runs of jobs in bulk with a log on disk and the cost of each accepted answer (`src/jobs.rs`, `src/jobs/log.rs`, and `src/jobs/batch.rs` for the providers' batch APIs, each in `src/jobs/batch/`; cargo feature `jobs`), the endpoint picker of the Gateway API Inference Extension for Kubernetes (`giong-gateway epp`, `src/epp/`: Envoy's ext_proc service generated from `proto/` into `src/epp/generated.rs`, the choice of a pod in `pick.rs`, a request's exchange with the proxy in `process.rs`, the Kubernetes client in `kube.rs`; `scripts/epp-envoy.sh` and `scripts/epp-kube.sh` run it behind a real Envoy and against a real API server), `GET /metrics` (`src/metrics.rs`) and its models and engines in giong-mcp's `sources`, errors in each API's form; codes `GIONG-E4400`-`E4449` (its own `ErrorKind`). It does not run models |
| `giong-durable/` | `giong-durable` (not published) | durable workflows: an engine (`src/engine.rs`, `src/run.rs`) that starts, resumes and hands over workflows, journaled in the application's PostgreSQL (`src/postgres.rs`, steps inside its transactions) or in a log file of its own (`src/file/`); codes `GIONG-E0700`-`E0719`. Needs Rust 1.85 |

`bench/` holds separate workspaces (the servers giong is compared with). Do not build them
unless the task is about benchmarks.

## The runtime

| File | Holds |
|---|---|
| `src/runtime.rs` | `Builder`, workers, `block_on`, `run`, shutdown, `observe::worker_stats()`, load hints and `spawn_balanced` |
| `src/executor.rs` | tasks, `spawn`, `JoinHandle`, `RemoteJoinHandle` (for `Handle::spawn_on`) |
| `src/taskbox.rs` | `TaskBox`: a spawned task's memory, an `Rc` without weak references in a block from the thread's cache of free blocks (bounded in bytes), so bursts of spawns skip the allocator |
| `src/driver/mod.rs` | the driver facade: `Io` (one operation, driver-neutral), `DriverKind`, choosing a driver and falling back |
| `src/driver/uring.rs` | io_uring setup, submission and completion, the ring tiers |
| `src/driver/epoll.rs` | the epoll driver: readiness, edge-triggered registration, the per-task budget |
| `src/driver/readiness.rs`, `src/driver/kqueue.rs` | the readiness driver that epoll and kqueue share; kqueue, for macOS |
| `src/driver/iocp.rs`, `src/driver/iocp/` | I/O completion ports, for Windows |
| `src/sys/` | the system calls outside the drivers, one module per operating system |
| `src/kbox.rs` | heap memory the kernel uses while an operation is in flight |
| `src/driver/blocking.rs` | the epoll driver's file-operation pool (an instance of `src/pool.rs`) and its completions |
| `src/pool.rs`, `src/lane.rs` | the growable thread pool (FIFO, or fair queues per budget for the compute lane); the public blocking and compute lanes on it (`spawn_blocking`, `spawn_compute`) |
| `src/arena.rs` | `Arena` (feature `allocator-api`, Rust 1.100): a per-request bump arena that implements `std::alloc::Allocator`; first blocks on a per-thread free list, larger ones from `taskbox`'s cache. The database clients' `query_in` puts rows in it (each crate's `src/store.rs`, the only module there that needs Rust 1.100) |
| `src/budget.rs` | `Budget`: per-tenant limits on tasks, memory, I/O in flight and compute closures; the thread-local current budget, inherited by `spawn` |
| `src/op.rs` | `Op`: an in-flight operation that owns its buffers until the kernel is done |
| `src/task/` | `giong::task`: `Scope` and its deadline (`scope.rs`; the thread-local deadline and task-locals in `context.rs`), `TaskGroup` (`group.rs`), `task_local!` (`local.rs`); io_uring links the deadline in `Driver::start` and `Uring::submit_op_linked` |
| `src/net.rs`, `src/net/` | TCP, UDP, Unix sockets; `src/net/addr.rs` for addresses and `ToSocketAddrs`, `src/net/dns.rs` for `lookup_host` and `Resolver`, `src/net/share.rs` for the ports `bind` shares between workers only, `src/net/balance.rs` for `TcpListener::bind_balanced` |
| `src/net/spread.rs`, `src/net/udp_spread.rs` | one port shared by several workers on Windows, which has no `SO_REUSEPORT` |
| `src/fs/windows.rs` | files on Windows |
| `src/ipc.rs`, `src/ipc/` | messages between processes through shared memory (Linux) |
| `src/record.rs`, `src/record/` | record and replay (`unstable-record`) |
| `src/fs.rs`, `src/time.rs`, `src/buf.rs` | files, timers (`time::interval` too), buffer pool |
| `src/sync.rs`, `src/sync/` | channels (`mpsc` in `sync.rs` and `bounded.rs`, `oneshot.rs`, `broadcast.rs`, `watch.rs`, `local.rs` behind `unstable-local-sync`) and the waiting primitives (`mutex.rs`, `rwlock.rs`, `semaphore.rs`, `notify.rs`, on the waiter queue in `wait.rs`); each cross-thread handshake has a loom model in `loom_models.rs` |
| `src/metrics.rs` | `giong::metrics`: `Registry`, counters, gauges and histograms with one set of cells per CPU, the workers' and the process's families, OpenMetrics and Prometheus text |
| `src/process.rs`, `src/process/` | `Command` and `Child` (waited for through a pidfd), pipes and the process's own stdio (`pipe.rs`), the Linux calls (`sys.rs`) |
| `src/signal.rs` | `signal::listen`: the process-wide handlers and the `giong-signal` thread that wakes listeners |
| `src/net/fds.rs`, `src/net/activation.rs` | passing descriptors over Unix sockets (`SCM_RIGHTS`), Unix addresses and peer credentials; socket activation (`LISTEN_FDS`) |
| `src/error.rs` | `Code`: every `GIONG-Exxxx` code, of every crate |
| `src/notify.rs` | the cross-thread wake-up handshakes, model-checked with loom |
| `src/sandbox.rs`, `src/sandbox/` | `Builder::sandbox`: io_uring restrictions on each worker's ring, Linux 7.0's per-task restrictions and open filters (`linux.rs`), the check `giong::fs` makes before an operation by path, audit mode; `sandbox::seal()`: Landlock (`landlock.rs`) and seccomp (`seccomp.rs`) on every thread, then the self-proof (`seal.rs`, which submits `Io::Probe` on each ring) |
| `src/grant/` | capability grants. In every build, `mod.rs`: `check`, `Effect`, `is_refusal`. With `grants`, `chain.rs`: `Grant` and its builder, the chain of grants a task runs under, the checks the network, `giong::fs` and `Command` make, secrets and the journal of refusals (`unstable-grants`); `scope.rs`: `Grant::scope`; `text.rs`: rules as text, read and written; `net.rs`: hosts, ranges, and the special and private addresses; `paths.rs`: what a path of a rule may be. Without it, `without.rs`: the same names for giong and its companion crates, which do nothing |
| `src/companion.rs` | `giong::companion`, hidden: what the companion crates use of the grants, from `chain.rs` or `without.rs` |
| `src/observe.rs` | `Handle::pulse`, `snapshot`, profiles and `Source`s: what giong-mcp reads |
| `src/observe/requests.rs` | request tracing: `RequestTrace`, `wait`, `set_route`, `take_requests` |
| `src/observe/hang.rs` | `Builder::hang_guard`: the thread that reads each worker's pulse, the JSON line on stderr (`GIONG-E0027`), `Handle::hangs()` |
| `src/observe/waits.rs` | `Builder::wait_guard`: the list of queued `giong::sync` waits, the thread that reads it and finds why one does not end, the JSON line on stderr (`GIONG-E0029`), `Handle::stuck_waits()`; the tag of worker and task that `Mutex` keeps of its last owner |
| `src/observe/memory.rs` | `Builder::memory_limit`: the thread that reads the cgroup's working set and PSI pressure, the stages (`MemoryStage`), `Handle::memory()`; giong-http acts on the stages in `giong-http/src/memlimit.rs` |
| `src/observe/files.rs` | files read again and again (`/proc/self/stat`, cgroup limits), kept open for a process that `sandbox::seal` lets open none; the number of open descriptors |
| `tests/` | integration tests, one file per area; `tests/cancel.rs` for dropped operations |
