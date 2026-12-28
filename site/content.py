"""The words and numbers on giong.run that a person writes.

Everything the repository already says is read from it by build.py instead: the
version and the crates (Cargo.toml), lines of code (the sources), the roadmap
(ROADMAP.md), the release notes (CHANGELOG.md) and the error codes (docs/errors/).
What is left here is what only a person can write: the pitch, the explanations next to
each benchmark, the code samples and the answers to common questions.

Rules for this file:
- Every number comes from docs/BENCHMARKS.md or bench/results/, with its caveat next to
  it. Update the documents first, then this file.
- Do not present giong as the fastest at 50 connections: it ties with tuned Monoio and
  raw Tokio there. Two-core numbers are not a ranking.
- Say what was measured where: a cloud VM and bare metal are different machines, and most
  comparisons are older than the release. The losses stand next to the wins.
- Avoid version numbers in prose; build.py fills in the current one where it matters.
- English only. Inline `code` and **bold** work in most strings.
"""

# ---------------------------------------------------------------- crates
# One entry per crate. A crate in the workspace without an entry still appears, with
# its Cargo.toml description; add an entry to give it bullets and a headline fact.
# `layer` places it in the stack diagram, from the bottom: runtime, protocols, clients,
# framework, tooling.
# `what`: the crate in a few words, for the stack on the home page. build.py counts lines
# and test functions from the sources.
CRATES = {
    "giong": dict(
        layer="runtime", what="tasks, sockets, files, timers, channels",
        short="Executor, io_uring, epoll, kqueue and IOCP drivers; TCP, UDP, Unix sockets, files, timers, DNS, channels.",
        lede="The runtime: TCP, UDP, Unix sockets, files, timers, DNS, channels and graceful shutdown.",
        items=["`Builder::new().workers(n)`, one worker per core",
               "`TcpListener`, `TcpStream`, `UdpSocket`, `UnixListener`, `UnixStream`",
               "`fs::File` with `read_at` and `write_at`, `fs::read`, `read_dir`, `rename`",
               "`net::lookup_host` without blocking; `sync`: channels, `Mutex`, `RwLock`, `Semaphore`, `Notify`",
               "`spawn_on`, `spawn_balanced` and `bind_balanced` to spread new work",
               "`metrics::Registry` for Prometheus; opt-in `hang_guard`, `wait_guard` and `memory_limit`"],
        fact="one dependency on any system: `libc`, or `windows-sys` on Windows"),
    "giong-http": dict(
        layer="protocols", what="HTTP/1.1, 2 and 3, WebSocket, client",
        short="A strict HTTP/1.1, HTTP/2 and HTTP/3 server and client, HTTPS and WebSocket behind features.",
        lede="A small, strict HTTP/1.1, HTTP/2 and HTTP/3 server with one async handler, and a client that speaks all three.",
        items=["HTTP/2 through ALPN or with prior knowledge, for the same handlers",
               "Keep-alive, pipelining, bodies by `Content-Length` or chunked, streamed both ways",
               "Limits and timeouts everywhere; HTTP/2 rapid reset and floods answered with a GOAWAY, "
               "and what a connection holds bounded by a budget",
               "Answers `400` to any request a proxy in front could read differently",
               "`Server::serve`, `serve_unix`, `serve_tls`, `serve_h3`; a pooled HTTPS `Client` with proxies "
               "and gzip behind `client`",
               "WebSocket behind `websocket` (every Autobahn case passes)",
               "Opt-in: overload control with `max_queue_delay`, and `rescue_after`, which lets idle workers "
               "answer requests stuck behind a busy one"],
        fact="all 147 `h2spec` and all 86 `h3spec` cases pass"),
    "giong-tls": dict(
        layer="protocols", what="TLS 1.2 and 1.3, post-quantum by default",
        short="TLS 1.2 and 1.3 on rustls' handshake, its own record layer, post-quantum key exchange by default. No OpenSSL.",
        lede="TLS 1.2 and 1.3 for servers and clients on rustls' handshake, with its own TLS 1.3 record "
             "layer and its own ML-KEM, ML-DSA, X25519 and P-384. No OpenSSL.",
        items=["`TlsAcceptor::with_certificates(&certs)`; `TlsConnector` with the system's or built-in roots",
               "`recv()` is cancel safe",
               "A cancelled write poisons the sending side instead of corrupting the record stream",
               "ALPN, client certificates and a handshake timeout",
               "Kernel TLS after the handshake if you ask for it (`Ktls::Auto`), and files sent with `sendfile`",
               "X25519MLKEM768 offered first, then SecP384r1MLKEM1024; `GIONG_TLS_KX=classical` turns them off"],
        fact="an ML-KEM-768 key exchange in 22.8 µs with AVX-512 and 26.5 with AVX2; aws-lc-rs takes 35.8"),
    "giong-proto": dict(
        layer="protocols", what="Protocol Buffers without copies",
        short="Protocol Buffers decoded as views over the receive buffer: no copy, no allocation per field.",
        lede="Protocol Buffers decoded as views over the receive buffer. Strings, bytes, repeated "
             "fields and maps borrow from the input; encoding writes message structs whose fields borrow too.",
        items=["`OrderView::decode(&buf)?`: a view that reads fields as it is asked",
               "Message structs and `Encode` for writing",
               "Code generated by giong-grpc-build, no `protoc` to install",
               "Coded errors `GIONG-E4001` to `GIONG-E4008`"],
        fact="passes all 1,414 binary tests of Google's conformance suite; reads real messages 1.5 to 2.5 times as fast as prost"),
    "giong-quic": dict(
        layer="protocols", what="QUIC on giong's UDP sockets",
        short="QUIC on giong's own UDP sockets: endpoints, streams and 0-RTT, TLS 1.3 from rustls.",
        lede="QUIC (RFC 9000) on giong's UDP sockets, one endpoint per worker, with TLS 1.3 from "
             "rustls. It carries giong-http's HTTP/3 server and client.",
        items=["Connection IDs name their worker, so a datagram that reaches another worker is passed on",
               "Bidirectional and unidirectional streams, reset and stop with a code",
               "0-RTT for servers that opt in; Retry under load; stateless resets",
               "GSO, GRO and ECN on Linux through giong's UDP offloads",
               "`SendStream::write_chunk` sends bytes you own without a copy",
               "Coded errors `GIONG-E3601` to `GIONG-E3605`"],
        fact="in a cloud VM, as fast as quinn on Tokio for the same requests, at the same CPU"),
    "giong-grpc": dict(
        layer="protocols", what="gRPC servers and clients",
        short="gRPC servers and clients on giong-http's HTTP/2, messages read as giong-proto views.",
        lede="gRPC servers and clients on giong-http's HTTP/2. Messages are read as giong-proto "
             "views without copies.",
        items=["The four kinds of call: unary, server streaming, client streaming, bidirectional",
               "Deadlines, cancellation, metadata, statuses with details, gzip per message",
               "`giong_grpc::Server` is a giong-http handler; a `Channel` shares connections",
               "Health checking and server reflection (`grpcurl` works without `.proto` files)",
               "Interoperates with grpc-go in both directions, on io_uring and epoll, in CI"],
        fact="half of tonic's memory per open stream: 5.7 kB against 11.6"),
    "giong-grpc-build": dict(
        layer="tooling", what="code from .proto files, no protoc",
        short="Generates giong-proto messages and gRPC services from .proto files at build time.",
        lede="Generates giong-proto messages and, for each service, a trait, a server and a "
             "client from `.proto` files in `build.rs`. Parsed in Rust: no `protoc` to install.",
        items=["`giong_grpc_build::compile(&[\"proto/shop.proto\"], &[\"proto\"])`",
               "The generated file carries the descriptors server reflection serves"],
        fact="no `protoc` binary needed"),
    "giong-postgres": dict(
        layer="clients", what="PostgreSQL client and pool",
        short="PostgreSQL client and pool; statements of every task pipeline together.",
        lede="A PostgreSQL client and pool. The statements of every task pipeline over a few connections.",
        items=["`Client::connect`, `query`, `execute`, `transaction`, `cancel_token`",
               "A `Pool` per worker: shared, pipelined statements; `get()` for a transaction",
               "Every statement prepared once per connection and cached",
               "TLS verified by default for remote hosts; SCRAM-SHA-256; `require_auth`",
               "Arrays as `&[T]` and `Vec<T>`; several hosts with failover and `target_session_attrs`",
               "Behind features: rows streamed (`stream`), `LISTEN`/`NOTIFY` (`listen`), `COPY` (`copy`)"],
        fact="196.5k one-row SELECTs/s over one shared connection with `gather_answers` (Bun 146.8k); without it, "
             "the default, 49.9k against Bun's 130.6k"),
    "giong-mysql": dict(
        layer="clients", what="MySQL and MariaDB client and pool",
        short="MySQL and MariaDB client and pool, built the same way as giong-postgres.",
        lede="A client and pool for MySQL 8 and MariaDB 10.6 or newer, built the same way as giong-postgres.",
        items=["`Client::connect`, `query`, `execute`, `transaction`",
               "A `Pool` per worker: shared, pipelined statements; `get()` for a transaction",
               "Prepared statements on the binary protocol, cached per connection",
               "TLS; `caching_sha2_password` and `mysql_native_password`",
               "`query_sets` for every result set of a stored procedure; rows streamed behind `stream`"],
        fact="One row by key: 185.8k statements/s against mysql_async's 117.0k"),
    "giong-redis": dict(
        layer="clients", what="Redis client, Cluster, Sentinel",
        short="Redis client on RESP3: pipelining across tasks, Pub/Sub, a pool.",
        lede="A Redis client and pool on RESP3. The commands of every task pipeline over one connection.",
        items=["Typed commands, `query` for any other, `Pipeline` for a batch",
               "Transactions with `watch`; Pub/Sub",
               "A `Pool` per worker; `take()` for a connection of your own",
               "Redis Cluster (`cluster`) and Sentinel (`sentinel`), behind features",
               "TLS; Redis 6 or newer (RESP3)"],
        fact="half of redis-rs's client CPU per `GET`: 0.80 µs against 1.59"),
    "giong-web": dict(
        layer="framework", what="router, JSON, forms, middleware",
        short="Router, middleware, JSON and forms on giong-http; errors as coded problem+json.",
        lede="A router, middleware, JSON and HTML forms on giong-http. Handlers are plain `async fn`s; every "
             "error is a coded problem+json answer.",
        items=["`Router::new().get(\"/users/{id}\", user).nest(\"/api\", api).build(state)`",
               "`req.param::<u64>(\"id\")?`, `req.query::<T>()?`, `req.json::<T>()?`",
               "`req.form::<Login>()?` for an HTML form, a checkbox as a `bool`; "
               "`Response::redirect(303, \"/\").cookie(SetCookie::new(\"session\", id))`",
               "`RequestId`, `Logger` (JSON lines), `Cors`, `Compression` (gzip), `Timeout`, `Metrics`, `RateLimit`",
               "`Jwt` (feature `jwt`), OpenTelemetry traces with `Otlp` (feature `otlp`), `Req::multipart`",
               "404, 405 with `Allow`, `OPTIONS` and `HEAD` answered for you; `App::handle` tests "
               "without a socket"],
        fact="3.9 MiB serving 2,000 requests/s; Fastify on Node takes 96.4"),
    "giong-mcp": dict(
        layer="tooling", what="your agent looks inside the service",
        short="A read-only MCP server: an agent sees what each worker, task and pool is doing.",
        lede="A read-only MCP server that lets an AI agent look inside a running service: which "
             "task blocks a worker, which line spawned the tasks that leak, how full the pools are.",
        items=["`let _mcp = giong_mcp::start_from_env(&handle);`, on when `GIONG_MCP` is set",
               "Tools: `overview`, `workers`, `tasks`, `sources`, `profile`, `slow_requests`; `routes` with "
               "feature `web`",
               "A worker stuck in one poll is reported with the line that spawned the task; the hang and "
               "wait guards' reports and the memory limit's stage in `overview`",
               "Loopback or a Unix socket only; `Host` and `Origin` checked; a token required on TCP"],
        fact="about 9 instructions per task poll"),
    "giong-mcp-server": dict(
        layer="tooling", what="write MCP servers for AI agents",
        short="Write MCP servers: a tool is an `async fn`, its JSON Schema comes from serde, over HTTP and stdio.",
        lede="A library for MCP servers of your own: a tool that an AI agent calls is one `async fn`, and "
             "so is a prompt or a resource. No macros, and no session to keep.",
        items=["The JSON Schema of the arguments is asked of the type's own `Deserialize`",
               "Arguments read strictly, with a hint for the model when a name is misspelt",
               "`call.ask(...)?` puts a question to the user in the middle of a call; what the client holds "
               "meanwhile is signed",
               "MCP 2026-07-28 and the three versions before it, on one address",
               "Coded errors `GIONG-E4500` to `GIONG-E4505`"],
        fact="6.1 times the calls a second of rmcp 3.17.0 for a tool that only adds two numbers, on 2 CPUs"),
    "giong-cli": dict(
        layer="tooling", what="the giong command", binary=True,
        short="The `giong` command: start, run, check, test and ship a service; text for people, JSON for agents.",
        lede="The `giong` command: a project that passes its tests from the first minute, a dev runner "
             "that swaps builds without refusing a request, checks and fixes in JSON, and an MCP server.",
        items=["`giong new`, `giong dev --background`, `giong check --json`, `giong test`",
               "`giong dev wait --json` returns when the code as saved serves, or with the error",
               "`giong add postgres`, `mysql` or `redis`: the crate, the setting and a first module, with the lines "
               "for your code printed and none of it edited",
               "A build sandbox on Linux 5.19 or newer, on in new projects: build scripts and macros get no "
               "network and see no home directory",
               "Every finding has a `GIONG-E50xx` code, its place in the source, the cause and the fix",
               "Loopback only, a token for the dashboard, secrets kept out of recordings, MCP read-only"],
        fact="0 failed requests over 100 restarts"),
    "giong-json": dict(
        layer="protocols", what="JSON, strict, with or without serde",
        short="JSON parsing and writing in safe Rust: strict, with limits and coded errors, and serde behind a feature.",
        lede="JSON values and typed data in safe Rust: strict RFC 8259 and I-JSON reading with limits "
             "and coded errors, numbers kept exactly, and serde behind a feature, with no serde_json.",
        items=["`parse`, `to_string` and `json!` for values; `Options` for depth, size and repeated keys",
               "Repeated keys, lone surrogates and too-deep nesting refused, each with a `GIONG-E43xx` code",
               "`giong_json::serde::{from_str, to_vec}` for any `Deserialize` or `Serialize` type",
               "Floats printed and read by its own code, byte for byte as serde_json writes them"],
        fact="parses into a value 1.5 to 2.1 times as fast as serde_json with `preserve_order` and `float_roundtrip`, into structs from level to 1.65 times"),
    "giong-flate": dict(
        layer="protocols", what="deflate, zlib and gzip",
        short="deflate, zlib and gzip in safe Rust, in steps or at once, with limits against decompression bombs.",
        lede="deflate, zlib and gzip in safe Rust: compression at levels 0 to 9 and decompression, "
             "in steps or at once, with a size limit against decompression bombs.",
        items=["`gzip::compress` and `gzip::decompress` for whole buffers; `Encoder` and `Decoder` in steps",
               "Raw deflate, zlib and gzip framing, with checksums checked",
               "Every error coded `GIONG-E42xx`, with the place and the fix",
               "Smaller and faster than miniz_oxide over the Silesia corpus at every level from 1 to 9"],
        fact="decompresses 909 MB/s against miniz_oxide's 454; libdeflate, in C, is 4% to 6% ahead"),
    "giong-gateway": dict(
        layer="tooling", what="one address for every model engine", binary=True,
        short="An OpenAI- and Anthropic-compatible gateway in front of llama.cpp, Ollama, MLX, vLLM, SGLang and the providers' own APIs.",
        lede="One address for agents in front of local model engines and the providers' own APIs: a queue "
             "and slots per model, routing that keeps a conversation on the engine holding its prompt "
             "cache, engines started on demand, keys, limits and metrics.",
        items=["`giong serve model.gguf` or `giong-gateway --config gateway.json`; agents change only their base URL",
               "OpenAI's chat, completions, embeddings and responses, and Anthropic's messages",
               "Routing by prompt read 14% to 18% fewer prompt tokens per answer on two llama.cpp engines",
               "Failing engines set aside, loading engines waited for, requests sent again before the first byte",
               "`Jobs` (feature `jobs`): a crash-safe queue for bulk work, with the providers' batch APIs",
               "`giong-gateway epp`: an endpoint picker for Kubernetes"],
        fact="46,266 requests/s on one CPU in front of an engine that answers at once; Bifrost 2,969, LiteLLM 61"),

    "giong-compat": dict(
        layer="protocols", what="Tokio's I/O traits for h2 and others",
        short="Tokio's and futures-io's I/O traits for giong's streams, for h2, tokio-rustls and the like.",
        lede="`AsyncRead`, `AsyncWrite` and `AsyncBufRead` from Tokio and futures-io for giong's "
             "streams, so protocol crates that take a stream run on giong with no Tokio runtime.",
        items=["`Compat::new(stream)` for `TcpStream`, `UnixStream` and `TlsStream`",
               "Tested with tokio-rustls, futures-rustls, tokio-tungstenite, h2, hyper's `conn` and "
               "tokio-util's codecs",
               "Buffered writes like `BufWriter`; reads lose nothing when cancelled",
               "Says plainly which crates cannot work: those that need Tokio's reactor, timers or `spawn`"],
        fact="sends at 2,535 MiB/s; giong's own streams 2,737, Tokio's 2,404"),
}

# Crates on the roadmap that do not exist yet. Each disappears from this list on its
# own once a crate of that name is in the workspace.
COMING = {
}

LAYERS = [  # top to bottom, as drawn
    ("tooling", "Tooling"),
    ("framework", "Framework"),
    ("clients", "Clients"),
    ("protocols", "Protocols"),
    ("runtime", "Runtime"),
]

# ---------------------------------------------------------------- home
HERO = dict(
    h1="The Rust runtime built for the agent era",
    lede=("One strict way to do each thing, errors that say how to fix them, and every layer of a "
          "service from io_uring up to PostgreSQL, with no Tokio underneath. Your agent gets it right, "
          "and can see why when it does not."),
    about=("giong is an async runtime for Rust services: one thread per core on io_uring, with its own "
           "HTTP/1.1, HTTP/2 and HTTP/3, TLS, gRPC, PostgreSQL, MySQL and Redis crates, a strict API "
           "meant to stay on version 1 for years, errors that say how to fix them, and an MCP server "
           "that lets an agent look inside the running service."),
    install="curl -fsSL https://giong.run/install.sh | sh",
)

# The four figures under the hero: (number, small unit, headline, text). Sources:
# bench/results/bare-metal-epyc-4345p/linux-7.0/1.5.x (workers), bench/results/vs-stacks-idle,
# bench/results/defer-drain (system calls, 64 connections, Linux 6.18), bench/results/dev-restarts.
FIGURES = [
    ("2.80", "M/s", "requests on 8 cores",
     "One small hand-written server on each runtime, on bare metal over 25 Gbit/s, with giong 1.5: tuned "
     "Monoio 2.74M, raw Tokio 2.42M, its cores not full. giong-http, the full server, 2.55M."),
    ("190", "bytes", "per idle HTTP/1.1 connection",
     "Of the process, after a second at rest. Bun takes 349, Node with Fastify 12,072 and Go 19,637, in the same run."),
    ("0.05", "", "system calls per request",
     "With 64 busy connections. A server on epoll makes about two; giong sends everything one turn of its "
     "loop needs in one call."),
    ("0", "failed", "requests in 100 restarts",
     "102,061 requests under constant load while `giong dev` swapped in a new build a hundred times."),
]

# What the drawings under those figures count, from the same runs.
IDLE_BYTES = [("giong", 190), ("Bun", 349), ("Node with Fastify", 12072), ("Go", 19637)]
WORKERS = [("giong", 2.80, "2.80M"), ("Monoio, tuned", 2.74, "2.74M"), ("Raw Tokio, its cores not full", 2.42, "2.42M")]
CALLS = (100, 5, 200)      # of a hundred requests: giong's system calls, about how many on epoll

# The home page's first steps. The terminals are the output of the released command.
START = dict(
    h2="From nothing to a running service",
    lede=("The `giong` command writes a JSON API that passes its tests, runs it on localhost and "
          "rebuilds it on every save. It needs Rust 1.89 or newer and nothing else: no database, no container."),
    term=[
        ("cmd", "giong new api"),
        ("out", "Created an HTTP service with SQLite in api (20 files, giong {version})."),
        ("gap", ""),
        ("cmd", "cd api && giong dev --background"),
        ("out", "giong dev serves on http://127.0.0.1:8080"),
        ("gap", ""),
        ("cmd", "curl -d '{\"name\":\"Gióng\",\"email\":\"giong@example.com\"}' \\\n    -H 'content-type: application/json' localhost:8080/users"),
        ("out", '{"id":1,"name":"Gióng","email":"giong@example.com",\n "created_at":"2026-12-24T09:12:53.135Z"}'),
        ("gap", ""),
        ("cmd", "giong test"),
        ("out", "default driver: 3 passed, 0 failed, 0 ignored"),
        ("out", "epoll driver: 3 passed, 0 failed, 0 ignored"),
        ("gap", ""),
        ("cmd", "giong add redis"),
        ("out", "Added Redis to api:"),
        ("out", "  changed     Cargo.toml  (+ giong-redis)"),
        ("out", "  changed     .env.example  (+ REDIS_URL)"),
        ("out", "  created     src/counters.rs"),
        ("out", "Your code is not edited. These lines connect it: ..."),
    ],
    notes=[
        "**Saved code serves in 0.75 s** (median, Linux), 0.19 s of it because a new project builds in a sandbox. All "
        "but 22 ms is the build.",
        "**Requests keep being answered** while a new build takes over, on Linux and macOS. A save that does "
        "not compile stops the service until the next good one, so old code never answers.",
        "**Redis when you need it**, or PostgreSQL or MySQL in a project without a database: `giong add` brings in the "
        "crate, the setting and a first module, and prints the lines that connect them.",
        "**One command to ship**: `giong image` writes a container image without Docker.",
    ],
)

# The home page's band on the build sandbox. The terminal is `giong check` of a new project
# with a vendored crate made up for it, whose build.rs opens ~/.ssh/id_ed25519 and connects
# to an address; the fix and the link of GIONG-E5089 are shortened. The incident is the Rust
# project's own account of it.
BUILDS = dict(
    h2="A build script cannot read your keys",
    lede=("Before your code runs once, a build runs programs that strangers wrote: build scripts and macros. In August "
          "2026 [a hijacked release of arrayref](https://blog.rust-lang.org/2026/08/20/supply-chain-attack-on-arrayref/) "
          "brought in one that downloaded a malicious payload. On Linux, `giong` builds a new project in a sandbox, and "
          "names the crate that asks for more than a build needs."),
    term=[
        ("cmd", "giong check --no-sandbox"),
        ("out", "No problems found (cargo clippy, cargo fmt, giong's checks)."),
        ("gap", ""),
        ("cmd", "giong check"),
        ("err", "error GIONG-E5089: the build script of tinyfont 0.3.10 asked for what no build needs, and the sandbox refused it"),
        ("out", "  refused: looking for ~/.ssh/id_ed25519"),
        ("out", "  refused: connecting to 203.0.113.7:80"),
        ("ok", "Fix: do not build this crate outside the sandbox before you have read its source; go back to a version "
               "you trust or remove it, and report it to its registry"),
    ],
    caption="a crate made up for this page, tinyfont, that wants a key",
    points=[
        ("On in every new project", "`giong new` switches it on where it works: Linux 5.19 or newer, on x86-64 and arm64, "
                                    "with no root and no container. A project you already have switches it on with one "
                                    "line in its `Cargo.toml`."),
        ("What it costs", "On a clean build nothing one can measure: 1.01 times the CPU time of the same build outside, "
                          "between 0.98 and 1.04 in six rounds. A save under `giong dev` takes 0.19 s longer to serve."),
        ("What it does not stop", "The finished program and your tests run as you, with whatever a crate put in them. "
                                  "`cargo build` and your editor do not go through `giong`. macOS and Windows have no "
                                  "sandbox yet."),
    ],
)

# Which drawing of art.py goes with which text: (drawing, headline, text).
HOW = [
    ("syscalls", "One system call per turn",
     "Everything a turn of the loop sends, receives, accepts, closes and cancels on its sockets enters the "
     "kernel together, and what has finished comes back with it. A busy worker on Linux 6.13 or newer "
     "goes in once more to collect the rest."),
    ("buffers", "Idle connections hold no buffer",
     "The kernel picks a buffer from the worker's pool only when data arrives, so it is still warm "
     "in cache. An HTTP/1.1 connection that waits for a second gives up its task too."),
    ("cancel", "Cancelling loses nothing",
     "Drop an I/O future halfway and its buffer moves to the driver until the kernel confirms. A "
     "`timeout` around `recv` or `accept` loses no data."),
    ("cores", "Nothing shared between cores",
     "One thread per core, and a task stays where it started. Futures need not be `Send`; `Rc` and "
     "`RefCell` just work, with no locks on the hot path."),
]

AGENTS = dict(
    h2="Your agent can fix what it broke",
    lede=("Every error has a stable code, the cause, the fix and a page of its own. And when the code is "
          "right but the service is slow, the agent asks the service itself."),
    # `giong check`'s own output on a new project with a blocking call planted in a handler.
    check=[
        ("cmd", "giong check"),
        ("err", "src/users.rs:145:5: warning GIONG-E5006: std::thread::sleep blocks the worker inside an async function"),
        ("out", "every other task on this worker waits until it returns"),
        ("ok", "Fix: use giong's version (giong::fs, giong::net, giong::time::sleep), or run it with giong::spawn_blocking(|| ...).await; "
               "this check reads the source, so ignore it if this code never runs on a worker"),
    ],
    # The warning giong-mcp's `overview` gives, from its README.
    ask=[
        ("note", "# giong-mcp, asked for its overview"),
        ("err", "worker 1 has been inside one poll of the task spawned at src/routes/report.rs:88:13 for 2.3 s: "
                "that task blocks the thread (a blocking call, a long computation or a loop without .await), "
                "and every other task on worker 1 waits"),
    ],
    points=[
        ("One obvious way", "One way to do each thing and no macros that hide control flow. Misuse fails to "
                            "compile, or answers with a coded error."),
        ("The same report for both", "Every command answers people in text and agents in JSON, and "
                                     "`giong mcp` serves the commands as tools."),
        ("Ask the running service", "giong-mcp shows which task blocks a worker, which line spawned the tasks "
                                    "that leak, how full the pools are and where a slow route spends its time."),
        ("Docs a model can read", "[llms.txt](https://giong.run/llms.txt), every page of the docs as Markdown, and an "
                                  "[agent skill](https://giong.run/docs/agent-skill/) with the rules that are easy to get wrong."),
        ("Version 1 for years", "A release adds; it never changes what existing code means. "
                                "`cargo-semver-checks` guards the API on every change."),
        ("Private by default", "`giong dev`, its dashboard and giong-mcp listen on this machine only. The "
                               "dashboard asks for a token, and so does giong-mcp on TCP, which only reads."),
    ],
    # `{version}` becomes the release's version: messages link to the pages of
    # the release that raised them.
    error=("GIONG-E0102: no address found for db.internal. Fix: check the spelling of the name, "
           "/etc/hosts, and the DNS servers in /etc/resolv.conf (in a container, the network it is "
           "attached to). See https://github.com/giong-run/Giong/blob/v{version}/docs/errors/E0102.md"),
)

# {tests} and {fuzz} are filled in: the test functions of the crates, to the hundred, and the
# fuzz targets of the repository.
CHECKED = [
    "More than {tests} tests, on every io_uring setup, on epoll, on macOS and on Windows",
    "Six real kernels from Linux 5.15 to 6.18, Docker's default profile, gVisor, musl and arm64, before a change lands",
    "ThreadSanitizer, AddressSanitizer, Miri and `loom`; proofs with Kani and Verus of the parts a test cannot settle",
    "{fuzz} fuzz targets, ten minutes each, every night, and soaks: two hours each of the runtime and of TLS, an hour "
    "of HTTP/3 on each QUIC engine",
    "Every case of `h2spec` and `h3spec`, and every binary case of Google's protobuf conformance suite; Autobahn, by hand",
    "[A test for every attack](https://github.com/giong-run/Giong/blob/main/docs/ATTACKS.md) published against HTTP, "
    "QUIC, TLS and DNS since 2023 that applies, with a bound on memory and CPU",
]
NOT_YET = [
    "**One production user** so far: its author's own service",
    "**No independent audit.** Every crate has been reviewed, its own cryptography included, but by the project's AI agents",
    "**No bare-metal run of a 1.6 release.** The newest is of 1.5, on two 8-core machines",
    "**macOS and Windows** run every crate and are tested on every change, but are tuned less than Linux, where giong is fast",
]

# ---------------------------------------------------------------- head to head
# Each giong crate against the Tokio-based crate it replaces, on the home page, on the
# benchmarks page and under each crate. (job, giong side, rival, giong value, rival value,
# giong label, rival label, verdict, unit, source). A row that ends in "lower" is better
# when lower. The losses sit next to the wins on the page.
SCOREBOARD = dict(
    h2="Against the crates it replaces",
    lede=("Most giong crates do the job of one from the Tokio world. These were measured against it: "
          "one core each, the same machine, the same load. The losses are right underneath."),
    rows=[
        ("Memory per idle HTTP/2 connection", "giong-http", "axum",
         2.7, 23.8, "2.7 KiB", "23.8 KiB", "8.8×", "lower is better", "bench/h2.sh", "lower"),
        ("File reads", "giong::fs", "Tokio, spawn_blocking",
         1212, 158, "1.21M", "158k", "7.7×", "4 KiB reads/s, cached", "bench/fs.sh"),
        ("HTTP/2 over TLS", "giong-http", "axum",
         1658.9, 346.5, "1.66M", "347k", "4.8×", "requests/s, 27-byte answers, bare metal", "bench/h2.sh"),
        ("PostgreSQL", "giong-postgres", "tokio-postgres, deadpool",
         390.6, 125.1, "390.6k", "125.1k", "3.1×", "statements/s, one row by key", "bench/postgres.sh"),
        ("Uploads", "giong-web", "axum",
         13.9, 5.8, "13.9k", "5.8k", "2.4×", "900 KB bodies/s, read whole", "bench/results/request-bodies/README.md"),
        ("MySQL", "giong-mysql", "mysql_async",
         185.8, 117.0, "185.8k", "117.0k", "1.6×", "statements/s, one row by key", "bench/mysql.sh"),
        ("gRPC", "giong-grpc", "tonic",
         259.0, 172.8, "259.0k", "172.8k", "1.5×", "100-byte unary calls/s, tonic's client", "bench/grpc.sh"),
        ("HTTPS", "giong-http + giong-tls", "axum + rustls",
         393.2, 304.2, "393.2k", "304.2k", "1.3×", "requests/s, 27-byte answers, bare metal", "bench/tls.sh"),
        ("HTTP/3", "giong-http", "h3 on quinn",
         466.6, 306.5, "466.6k", "306.5k", "1.5×", "requests/s, 27-byte answers, bare metal",
         "bench/results/quic/two-machines-2026-12/README.md"),
        ("Routing and JSON", "giong-web", "axum",
         152.5, 118.3, "152.5k", "118.3k", "1.3×", "requests/s", "bench/web.sh"),
        ("Redis", "giong-redis", "redis-rs",
         640, 492, "640k", "492k", "1.3×", "GETs/s, at half the CPU per command", "bench/redis.sh"),
    ],
    losses=[
        "**Short requests beside long computations.** On two cores, with one request in twenty computing for a "
        "millisecond, p99 is 2.37 ms against Tokio's 1.29: Tokio moves waiting work to another core. "
        "giong-http does that only with `Server::rescue_after`, which costs throughput and is off by default.",
        "**One core against Monoio.** Level over 64 connections. Over 16, giong serves 6% to 9% fewer 1 KB answers, "
        "9% to 10% fewer 1 KB uploads and up to 7% fewer 16 KB answers, depending on Monoio's io_uring settings.",
        "**One PostgreSQL connection shared by every task.** 6% behind tokio-postgres (52.1k against 55.6k "
        "statements/s) unless `Config::gather_answers` is on.",
        "**A hand-written loop.** On one bare-metal core giong-http serves 488k requests/s; the same answer "
        "written straight onto Tokio's sockets, with no HTTP library, serves 518k.",
        "**Streamed bodies.** An upload the handler reads piece by piece is up to 17% slower than with axum, and an "
        "answer streamed over HTTP/1.1 3% to 22% slower in a Linux VM, 38% to 51% on a Mac without TLS. To a distant server, a "
        "900 KB upload over HTTP/2 takes one round trip more. Over HTTP/1.1 giong-http's client fetches 900 KB 11% slower "
        "than reqwest, and posts it over TLS 8% slower.",
        "**WebSocket.** Bun holds an idle one in 0.99 KB against giong's 1.25, and sends bursts to a "
        "thousand subscribers at almost twice the rate.",
        "**QUIC.** Between two bare-metal machines giong-quic is 4% to 7% slower than quinn where every tenth packet is "
        "lost, and 5% slower on a clean path of 20 ms. Without a delay it is ahead: 762k small requests/s against 699k "
        "on one core, and 19.1 Gbit/s in bulk against 14.5.",
    ],
    foot=("In the HTTP/2 and HTTPS rows axum has a router and serialises with serde, and giong-http returns a "
          "fixed string; the upload and routing rows compare like with like. On 8 KB answers HTTP/2 is 2.4 times axum and "
          "HTTP/3 1.3 times quinn. deadpool gives every statement a connection of its own; giong-postgres sends "
          "the statements of 64 tasks over 3. "
          "One core per side on a 4-vCPU cloud VM, or on an 8-core AMD EPYC 4345P where a row says bare "
          "metal. Most of these runs are from November 2026, before 1.6: they compare designs, they are not a "
          "promise about the newest release. Method, raw data and every other row are in "
          "[the benchmark tables](https://giong.run/docs/benchmark-tables/)."),
)

# ---------------------------------------------------------------- home: build
# bench/build.sh, bench/results/build/cloud-4vcpu-1.6.37/summary.md: the same three-route
# service on giong-web 1.6.37 and on axum + tokio + tower-http.
# The benchmarks page's dev kit section; every number from the folder in `src`.
DEVKIT_BENCH = dict(
    h2="The dev\u00a0kit, measured",
    lede="What `giong dev` and a project from `giong new` cost and save.",
    tables=[
        dict(title="From a save to the new code",
             note=("A project straight from `giong new`, 21 saves each way on a quiet 4-vCPU VM with Linux 6.18, "
                   "with giong 1.6.41. All but 22 ms of a save is the build. macOS tells `giong dev` of a save too (not "
                   "measured here); on Windows it looks for changes every 50 to 250 ms."),
             head=["", "Median", "Fastest", "Slowest"],
             rows=[["In the build sandbox, as a new project is", "750 ms", "661 ms", "860 ms"],
                   ["Outside it", "560 ms", "488 ms", "968 ms"]],
             src="bench/results/dev-loop/README.md"),
        dict(title="Restarts under load",
             note=("`giong dev` saved 100 times while 16 clients kept opening new connections; Linux 6.18 "
                   "VM, 4 vCPU, io_uring, a small test service (November 2026)."),
             head=["Requests", "Failed", "Save to serving, median", "p90"],
             rows=[["102,061", "0", "0.752\u00a0s", "0.789\u00a0s"]],
             src="bench/results/dev-restarts/README.md"),
        dict(title="The dev profile of a new project",
             note=("`giong new shop --db postgres,redis --tls` with giong's crates taken from a checkout, "
                   "against the same project with Cargo's default profile; median of three interleaved "
                   "rounds. A debugger shows no variable values in dependency frames."),
             head=["", "Cargo's default", "`giong new` profile", "Change"],
             rows=[["Clean debug build", "15.33 s", "12.61 s", "-18%"],
                   ["Target directory", "640 MB", "296 MB", "-54%"],
                   ["Rebuild after a one-line change", "0.57 s", "0.44 s", "-23%"]],
             src="bench/results/devkit/template-profile/README.md"),
    ],
)

BUILD = dict(
    h2="Fourteen crates to build",
    lede=("giong's stack is its own crates, with no macros in the runtime or the framework. The "
          "same small JSON service, with request ids, logging, gzip and a timeout, on giong-web and "
          "on axum with tower-http, each crate with its default features and only the extra ones it needs. The clean debug build is a "
          "quarter shorter. An edit and a release build take about as long on both, and giong's "
          "binary is 5% larger:"),
    rows=[  # (what, giong, axum, giong value, axum value) -- lower is better on every row
        ("Crates in the build", "14", "72", 14, 72),
        ("Clean debug build", "9.0 s", "12.3 s", 8.96, 12.26),
        ("Rebuild after a one-line edit", "0.59 s", "0.65 s", 0.587, 0.648),
        ("`target/` after a debug build", "210 MB", "302 MB", 210, 302),
        ("Clean release build", "16.4 s", "18.1 s", 16.37, 18.15),
        ("Release binary, stripped", "1.96 MB", "1.86 MB", 1.958, 1.861),
    ],
    foot=("Measured with giong-web 1.6.37 in December 2026 on a 4-vCPU cloud VM with Rust 1.100, mean of three "
          "rounds; times ±10%, sizes exact. A larger service has not been measured."),
    src="bench/results/build/cloud-4vcpu-1.6.37/summary.md",
    # The terminal types this: the measured service, built from a checkout of the
    # repository. The output is from a run of its own beside the three rounds.
    term=[
        ("note", "# the service the table measures"),
        ("cmd", "cd bench/build-giong && cargo build"),
        ("out", "   Compiling giong v1.6.37"),
        ("out", "   Compiling giong-web v1.6.37"),
        ("out", "   Compiling ghello v0.1.0"),
        ("ok", "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 9.02s"),
        ("cmd", "cargo run &"),
        ("cmd", "curl localhost:8080/hello/agent"),
        ("out", "Hello, agent!"),
    ],
)


# ---------------------------------------------------------------- code
CODE = [
    dict(
        tab="REST API", crate="giong-web", file="src/main.rs",
        foot="Each worker builds its own app. A bad `id` is a `400` that names the parameter, "
             "as problem+json with a `GIONG-E` code.",
        src='''use giong::net::TcpListener;
use giong_web::middleware::{Logger, RequestId};
use giong_web::{json, Error, Req, Response, Router, Server, Sink};
use serde::Serialize;

#[derive(Serialize)]
struct User { id: u64, name: String }

async fn get_user(req: Req<()>) -> Result<Response, Error> {
    let id: u64 = req.param("id")?;   // "abc" is a 400 that names `id`
    if id == 0 {
        return Err(Error::not_found("user_not_found", format!("no user {id}")));
    }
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
}'''),
    dict(
        tab="Login form", crate="giong-web", file="src/login.rs",
        foot="`open_session` is your own lookup. A cookie is `HttpOnly`, `Secure` and `SameSite=Lax` unless you say "
             "otherwise.",
        src='''use std::time::Duration;
use giong_web::{Error, Req, Response, SetCookie};

#[derive(serde::Deserialize)]
struct Login {
    user: String,
    password: String,
    #[serde(default)]
    remember: bool,                  // a checkbox
}

async fn login(req: Req) -> Result<Response, Error> {
    let form: Login = req.form()?;   // a missing field is a 422 that names it
    let session = open_session(&form.user, &form.password)
        .ok_or_else(|| Error::unauthorized("bad_login", "unknown user or wrong password"))?;
    let mut cookie = SetCookie::new("session", session);
    if form.remember {
        cookie = cookie.max_age(Duration::from_secs(30 * 24 * 3600));
    }
    Ok(Response::redirect(303, "/").cookie(cookie))
}

async fn home(req: Req) -> Result<Response, Error> {
    match req.cookie("session") {
        Some(_) => Ok(Response::text("welcome back")),
        None => Ok(Response::redirect(303, "/login")),
    }
}'''),
    dict(
        tab="HTTP server", crate="giong-http", file="src/main.rs",
        foot="One listener per worker on the same port, which no other process can take; requests in "
             "progress are answered before a worker stops.",
        src='''use std::time::Duration;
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
            let listener = TcpListener::bind("0.0.0.0:8080").expect("bind");
            Server::new().serve(listener, handler).await;
        })
}'''),
    dict(
        tab="PostgreSQL", crate="giong-postgres", file="src/main.rs",
        foot="Statements are prepared once per connection and cached. A `Pool` per worker "
             "pipelines the statements of every task.",
        src='''use giong_postgres::{Client, Config};

fn main() -> Result<(), giong_postgres::Error> {
    let config = Config::from_url("postgres://app:secret@localhost/shop")?;
    giong::block_on(async {
        let client = Client::connect(&config).await?;
        let rows = client
            .query("SELECT id, name FROM products WHERE price < $1", &[&100i32])
            .await?;
        for row in &rows {
            let id: i64 = row.get("id")?;
            let name: &str = row.get("name")?;
            println!("{id} {name}");
        }
        Ok(())
    })
}'''),
    dict(
        tab="Bare runtime", crate="giong", file="src/main.rs",
        foot="`recv()` lends a buffer from the worker's pool; an empty buffer means the peer "
             "closed. Buffers go to the kernel by value and come back with the result.",
        src='''use giong::net::TcpListener;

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
}'''),
]

# ---------------------------------------------------------------- benchmarks
# Server names as they appear in the README tables.
NAMES = {
    "giong": "giong", "spin": "giong + spin", "http": "giong-http",
    "monoio": "Monoio (tuned)", "monoio0": "Monoio (default)", "tokio": "Raw Tokio",
    "epoll": "Hand-written epoll", "glommio": "Glommio", "axum": "Axum", "bun": "Bun",
    "node": "Node.js", "std": "std (blocking)", "tokio1": "Tokio, one core",
    "tokio4": "Tokio, 4 cores", "axumtls": "Axum + rustls", "httptls": "giong-http + giong-tls",
}
G = {"giong", "httptls"}          # ember
ALT = {"spin", "http"}            # giong's other configurations

# rows: (server, value, label[, lo, hi]); a str instead of a tuple starts a group.
CHARTS = [
    dict(
        id="syscalls",
        title="System calls per request",
        sub="`/json`, 50 connections · lower is better",
        max=2.2,
        rows=[("giong", 0.03, "0.03"), ("http", 0.03, "0.03"), ("monoio", 0.04, "0.04"),
              ("epoll", 2.03, "2.03"), ("tokio", 2.05, "2.05"), ("glommio", 2.10, "2.10")],
        note=("The structural difference, and the most robust result here. On the small response it "
              "buys little, because a request costs about 4 µs of kernel time whichever way it is "
              "delivered. On 8 KB responses, where a whole batch leaves in one call, it is worth "
              "almost half the CPU in this virtual machine: 16.0 µs per request against 27.9 for raw "
              "Tokio. On bare metal giong served 6% more 8 KB responses than raw Tokio. On Linux 6.13 "
              "and newer giong has entered the kernel a little more often since 1.6.20: 0.05 times a "
              "request over 64 connections, where Monoio enters 0.03 times. That brought giong 16% more requests than before, level with Monoio."),
        src=["bench/syscalls.sh"],
    ),
    dict(
        id="conns",
        title="5,000 connections in a VM: CPU per request",
        sub="`/json`, µs of user plus kernel time · lower is better",
        max=9,
        rows=[("giong", 4.42, "4.42 µs"), ("epoll", 4.99, "4.99 µs"), ("spin", 5.12, "5.12 µs"),
              ("monoio", 5.25, "5.25 µs"), ("http", 5.37, "5.37 µs"), ("tokio", 5.74, "5.74 µs"),
              ("glommio", 8.29, "8.29 µs")],
        note=("On the virtual machine giong is 11% below hand-written epoll and 16% below tuned "
              "Monoio, with the lowest p99 (26 ms; epoll 32, Monoio 44, raw Tokio 54). On bare metal "
              "it is not the lowest: 3.02 µs against 2.79 for epoll, 2.88 for raw Tokio and 2.99 for "
              "Monoio. At 50 and 1,000 connections the leaders are level."),
        src=["bench/scale.sh"],
    ),
    dict(
        id="tls",
        title="HTTPS on one core",
        sub="requests per second, TLS 1.3, November 2026, before giong's own record layer · higher is better",
        max=160,
        rows=["`/json`, kept-alive",
              ("httptls", 146.6, "146.6k", 135.6, 155.4), ("axumtls", 81.2, "81.2k", 80.1, 85.1),
              "`/users`, 8 KB, kept-alive",
              ("httptls", 48.7, "48.7k", 47.4, 50.0), ("axumtls", 18.5, "18.5k", 17.4, 19.5),
              "a new connection per request, TLS session resumed",
              ("httptls", 8.4, "8.4k", 7.9, 9.1), ("axumtls", 7.1, "7.1k", 6.3, 7.6)],
        note=("TLS cost giong 4% on `/json` and 14% on 8 KB responses in the session that measured both. New connections: 18% more "
              "per second than Axum + rustls at 15% less CPU each, mostly because giong-tls prefers "
              "AES-128-GCM. Axum set to the same suite matches giong's rate (8.4k), with a higher "
              "p99 (6.2 ms against 4.2): a handshake is almost all cryptography, from the same "
              "library. Most of the `/users` factor is not TLS: giong-http writes that JSON by hand, while "
              "Axum builds the list and serialises it with serde. With the same handler giong-web is 1.8 "
              "times Axum, without TLS. A newer run on bare metal, one core each: 393k requests/s on "
              "`/json` against Axum's 304k, 1.3 times, with a lower median for giong (0.10 ms against "
              "0.16) and a lower p99 for Axum (0.17 ms against 0.21)."),
        src=["bench/tls.sh"],
    ),
    dict(
        id="latency",
        title="One connection: median latency",
        sub="`/json`, microseconds · lower is better",
        max=36,
        rows=[("spin", 19, "19 µs"), ("giong", 28, "28 µs"), ("monoio", 28, "28 µs"),
              ("tokio", 29, "29 µs"), ("epoll", 29, "29 µs"), ("http", 30, "30 µs"),
              ("glommio", 33, "33 µs")],
        note=("With one connection every request finds a sleeping server. `spin_before_park(200 µs)` "
              "keeps the worker watching its ring: 47.9k requests/s instead of 32.4k. It costs CPU, "
              "20.5 instead of 13.6 µs per request, and the worker keeps its core busy between "
              "requests. Without it giong is the same as the others. Glommio has the same option; it was not measured with it on."),
        src=["bench/scale.sh"],
    ),
    dict(
        id="files",
        title="File reads on one core",
        sub="4 KiB at a random offset, one task, operations per second · higher is better",
        max=1500,
        rows=[("std", 1261, "1.26M", 1117, 1359), ("giong", 1212, "1.21M", 907, 1314),
              ("tokio1", 158, "158k", 126, 170), ("tokio4", 38, "38k", 35, 40)],
        note=("7.7 times Tokio, where every read is a hand-off to another thread and back, and level "
              "with a blocking `std` call. Tokio is measured at its best, std's `read_at` in "
              "`spawn_blocking`; a `tokio::fs::File` has to seek first and reads 80k. giong first copies from the page cache with "
              "`preadv2(RWF_NOWAIT)`, one system call that never waits for the disk, and goes "
              "through the ring only when the data is not cached, so a worker never waits on the "
              "disk. This benchmark reads cached data only."),
        src=["bench/fs.sh"],
    ),
    dict(
        id="tie",
        title="Small responses at 50 connections: a tie",
        sub="`/json`, requests per second",
        max=220,
        rows=[("http", 195.7, "195.7k", 193.3, 212.6), ("monoio", 176.0, "176.0k", 167.2, 181.5),
              ("tokio", 174.1, "174.1k", 168.5, 178.7), ("giong", 173.5, "173.5k", 165.0, 180.4),
              ("epoll", 170.9, "170.9k", 159.0, 174.6), ("axum", 161.0, "161.0k", 153.2, 167.9),
              ("bun", 147.7, "147.7k", 136.7, 153.1), ("glommio", 143.9, "143.9k", 133.4, 149.0),
              ("node", 39.5, "39.5k", 37.6, 40.8)],
        note=("An early run. giong, Monoio, raw Tokio, Glommio and epoll are the same small hand-written server; "
              "giong-http, Axum, Bun and Node.js 22 are complete HTTP servers. giong, tuned Monoio, raw Tokio and epoll are within noise: the kernel's TCP stack, "
              "not the runtime, is most of the cost, and `wrk` is the limit. `giong-http` reads "
              "higher and we do not know why. It costs 7% more CPU per request, as checking every "
              "header should, and keeps its core busier. Treat that row as a measurement of the setup."),
        src=["bench/run.sh"],
    ),
]

BENCH_METHOD = ("giong is not faster than everything at everything. This page says where the design "
                "pays off, where it does not, and where giong loses, with the script and the raw "
                "output next to every number.")

# The big numbers at the top of the benchmarks page: (number, small unit, headline, text).
BENCH_FIGS = [
    ("2.80", "M/s", "requests with 8 workers", "One small hand-written server on each runtime, on bare metal over 25 GbE, with giong 1.5. Tuned Monoio 2.74M, raw Tokio 2.42M, its cores not full. giong-http, the full server, 2.55M."),
    ("190", "bytes", "per idle HTTP/1.1 connection", "In the process, after a second at rest, over 10,000 connections; the kernel's socket comes on top, for every server."),
    ("3.9", "MiB", "for a service at 2,000 requests/s", "Go 14.8, Bun 38.6, Fastify on Node 96.4, Spring Boot 283.4 (87.2 as a GraalVM native image). One giong worker, the others with their defaults, all on the same two CPUs."),
    ("Level", "", "with Monoio on one core", "Requests per second on small answers over 64 connections, Linux 6.18, against each of Monoio's three io_uring settings. Over 16 connections Monoio is ahead: giong serves up to 10% fewer requests."),
]

CAVEATS = [
    "**Dates.** Most comparisons are from November 2026, before 1.6. Later releases changed the paths "
    "they measure, mostly for the better, but those runs were not repeated against the other projects.",
    "**One virtual machine.** The charts are loopback inside a 4-vCPU cloud VM, where the load "
    "generator competes for the same few cores.",
    "**Bare metal** means 8-core AMD EPYC 4345P machines, on 1.5: two of them over 25 GbE for the 8-worker "
    "and HTTP/3 numbers, one with the load generator on its other cores for HTTPS and HTTP/2. The CPU figures "
    "under 5,000 connections are from an earlier rental, before 1.0. No 1.6 release has been measured there. "
    "**Not measured:** disks; the file benchmark reads cached data only.",
    "**macOS and Windows** are not in these charts. On an M4 Mac small requests are level with Tokio or ahead with one "
    "worker, and about 5% behind on raw TCP with four on a full machine; large answers streamed over plain HTTP/1.1 are 38% to 51% "
    "behind axum. On Windows Server 2025, in a VM with one CPU for the server, it answers "
    "more small requests than Tokio from 16 connections on, and fewer with one. Both are in "
    "[the benchmark tables](https://giong.run/docs/benchmark-tables/).",
    "**8 KB responses:** giong and Monoio serve 63k to 64k requests/s, giong-http 58k, and raw Tokio, epoll "
    "and Glommio 35k to 37k. Most of that gap comes from the virtual machine: on bare metal it was 5% to 10%, and giong-http was level with raw Tokio and epoll.",
    "**`/compute` is about the same for every Rust server**, as it should be: the time goes into the function, "
    "not the runtime.",
    "**Two cores are measured and are not a ranking.** Two `wrk` threads are as likely to be the "
    "limit as the server.",
    "**Monoio's settings.** Where a row says tuned, Monoio ran with `DEFER_TASKRUN`. In the virtual machine its default "
    "ring was over 20% slower on the small response, on bare metal 7%. The core primitives and the lab ran its default "
    "ring; one core was measured again with all three of its settings.",
]

# From "Compared with Monoio and Glommio" in docs/ARCHITECTURE.md. Versions as measured.
COMPARE_HEAD = ["", "giong", "Monoio 0.2.4", "Glommio 0.9.0"]
COMPARE = [
    ("Platforms", "Linux: io_uring on ≥ 6.0, an epoll driver elsewhere (tested on 5.15); macOS (kqueue); Windows (IOCP)",
     "Linux ≥ 5.6, with an epoll/kqueue fallback (runs on macOS)",
     "Linux ≥ 5.8, needs a raised memlock limit"),
    ("Receiving", "multishot, kernel-provided buffers", "one submission per read, caller's buffer",
     "direct `recv`, io_uring to wait"),
    ("Accepting", "multishot", "one submission per accept", "one submission per accept"),
    ("Buffer API", "ownership passing", "ownership passing", "borrowed (`AsyncRead` / `AsyncWrite`)"),
    ("Timeout around a read", "`recv()` loses no data; `read(buf)` can", "needs the separate `cancelable_*` API", "not checked"),
    ("Ring defaults", "`DEFER_TASKRUN` on", "no flags; pass your own builder", "not checked"),
    ("Busy-poll option", "yes", "no", "yes"),
    ("Multi-core", "built-in builder with graceful draining and signals", "`#[monoio::main(threads = N)]`",
     "executor pools placed by CPU topology"),
    ("Scheduling", "FIFO; on request short polls first, a slot for the task just woken, new work on the "
                   "least busy worker", "FIFO",
     "weighted queues with latency classes"),
    ("I/O", "TCP, UDP, Unix sockets, files", "TCP, UDP, Unix sockets, files",
     "TCP, UDP, Unix sockets, files (Direct I/O and buffered)"),
    ("Ecosystem", "its own HTTP/1.1, HTTP/2 and HTTP/3 server and client, WebSocket, gRPC, web framework, "
                  "TLS for both sides (kernel TLS, post-quantum key exchange), DNS, JSON, gzip, "
                  "PostgreSQL, MySQL and Redis clients, locks and channels, metrics; Tokio's I/O traits "
                  "for crates such as h2",
     "TLS, HTTP, codecs, Tokio compatibility layer", "channels, semaphores, rate control"),
]

# ---------------------------------------------------------------- docs
REQS = [
    ("Linux", "**Production.** io_uring on kernel 6.0 or newer, 6.1+ recommended; developed and tested on "
              "6.18. Elsewhere giong runs on its epoll driver, tested down to 5.15."),
    ("macOS", "**Development.** A kqueue driver, tested on macOS 15 and 26 on Apple Silicon. Every "
              "crate; correct, tuned less than Linux."),
    ("Windows", "**Services that have to run there.** I/O completion ports, tested on Windows Server "
                "2022 and 2025. Every crate; correct, tuned less than Linux."),
    ("Rust", "1.80 or newer. 1.85 for giong-quic and giong-http's `http3`, 1.89 for the SQLite project of "
             "`giong new` and giong-gateway's `jobs`, 1.100 for the `allocator-api` feature."),
    ("Docker", "Docker's default seccomp profile blocks io_uring, so giong runs on epoll there by "
               "itself. [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) shows how to allow io_uring in Docker, "
               "Compose and Kubernetes without turning seccomp off."),
    ("License", "MIT OR Apache-2.0, at your option."),
]

RUN_SH = '''cargo run --release          # listens on port 8080
curl localhost:8080/health   # ok'''

FROM_SOURCE_SH = '''git clone https://github.com/giong-run/Giong.git && cd Giong
cargo test --workspace --all-features   # the whole suite, every crate'''

# The programs in examples/, with the first line of their doc comment.
EXAMPLES = [
    ("echo", "A TCP echo server on every core.",
     "cargo run --release --example echo", "nc 127.0.0.1 7000"),
    ("http", "A small HTTP/1.1 server: keep-alive, pipelining, idle timeouts, a header size limit "
             "and graceful shutdown on SIGINT and SIGTERM. The same routes the benchmarks use.",
     "cargo run --release --example http", "curl localhost:3006/json"),
    ("udp_echo", "A UDP echo server, receiving with multishot `recvmsg`.",
     "cargo run --release --example udp_echo", "echo hello | nc -u -w1 127.0.0.1 7001"),
    ("cat", "Prints files to standard output, reading them through io_uring with positional reads.",
     "cargo run --release --example cat -- Cargo.toml", ""),
    ("stdio", "A line protocol over standard input and output, as a local tool server speaks it: "
              "runs programs as child processes and answers with their output, and notes `SIGHUP`.",
     "cargo run --release --example stdio", "run uname -s"),
]

# The example that is a crate of its own, in a folder: (folder, what it is, how to run it).
SERVICE = ("rest-api", "A whole service on `giong-web`: users kept in PostgreSQL, read through a Redis "
                       "cache, served over HTTPS, with request ids, a JSON access log, "
                       "readiness, a streamed export and graceful shutdown. Its README has the routes, "
                       "the configuration and how it is tested.",
           "cargo run --release -p rest-api")

LIMITS = [
    ("Tuned for Linux", "io_uring on 6.0 or newer, epoll elsewhere; on epoll giong is as fast as other "
                        "epoll runtimes, not faster. macOS and Windows run every crate, correct but tuned less "
                        "than Linux."),
    ("Not Tokio's ecosystem", "Crates that need the Tokio runtime (sqlx, reqwest, tonic's transport) "
                              "do not run on giong. Crates generic over a Tokio or futures-io stream "
                              "(h2, tokio-rustls) run through `giong-compat`, at the cost of a copy."),
    ("TLS certificates", "Certificates are not reloaded for you. Kernel TLS is off by default: it "
                         "pays off for large files, not for data in memory."),
    ("Running tasks stay put", "New work can go to the least busy worker (`spawn_balanced`, "
                               "`bind_balanced`), but a task never moves once it has started. With "
                               "`Server::spread_connections` (opt-in) a worker of giong-http that has too much of the load "
                               "closes some of its connections, so that clients open new ones."),
    ("Some gaps", "Names come from `/etc/hosts` and DNS, not mDNS or LDAP. Also missing: "
                  "multicast, file locks."),
    ("Memory limit", "`Builder::memory_limit` (opt-in) reads the cgroup every millisecond near the limit: "
                     "a burst that takes 1.5 times the limit at once still killed 12 of 18 runs, and "
                     "during an allocation attack well-behaved clients get about 1% of their rate."),
]

ELSEWHERE = [
    "**Monoio** is the mature choice and runs in production at ByteDance. If you need an io_uring "
    "runtime proven at scale today, use it.",
    "**Glommio** is built for storage engines: Direct I/O and priority scheduling are its strengths.",
    "**Tokio** is the default general-purpose runtime, with the largest ecosystem and years in "
    "production. giong aims to beat it on technical merit and replaces its crates with its own, "
    "but one service runs on giong so far: measure your own workload before you switch.",
]

FAQ = [
    ("Is giong ready for production?",
     "It is at 1.x with a frozen API, tested hard on every change and in long soaks, and one service "
     "runs on it so far, its author's. Measure your own workload before you switch, and read the "
     "limits on this page."),
    ("Does it run on macOS or Windows?",
     "Yes, every crate. macOS has a kqueue driver, tested on macOS 15 and 26 on Apple Silicon; Windows "
     "uses I/O completion ports, tested on Windows Server 2022 and 2025. Both are correct and "
     "tuned less than Linux, where giong is fast."),
    ("Which Linux kernel do I need?",
     "For io_uring, 6.0 or newer, 6.1 or newer recommended. giong tries three ring setups in order: "
     "`DEFER_TASKRUN` (6.1+), `COOP_TASKRUN` (6.0), then no flags. On an older kernel, or where "
     "io_uring is blocked, it runs on its epoll driver (tested on 5.15)."),
    ("Can I use hyper, reqwest, sqlx or other Tokio crates?",
     "Not crates that need the Tokio runtime. giong has its own HTTP/1.1, HTTP/2, HTTP/3 and WebSocket, "
     "TLS, gRPC, PostgreSQL, MySQL and Redis crates instead. Crates that only use `std::future` work, "
     "and crates generic over a Tokio or futures-io stream (h2, tokio-rustls, tokio-tungstenite, "
     "hyper's connection API) run through `giong-compat`."),
    ("Is it faster than Tokio?",
     "Often, not always, and the benchmarks page says where. With 8 workers on bare metal a small "
     "hand-written server answered 2.80M requests/s on giong and 2.42M on raw Tokio, whose cores were not "
     "full (giong-http, the full server, 2.55M). giong reads 4 KiB pieces of a cached file 7.7 times as fast, and on most workloads "
     "measured its crates serve 1.1 to 4.8 times the requests or statements of the Tokio crates they "
     "replace. Short requests that share two cores with long computations wait longer than on Tokio, and "
     "one PostgreSQL connection shared by every task is 6% behind."),
    ("How do I report a security problem?",
     "Privately, through GitHub's private vulnerability reporting (the Security link at the "
     "bottom of every page), not in a public issue."),
    ("Why the name?",
     "After Thánh Gióng, the child of Vietnamese legend who lay silent for three years and then "
     "rose a giant: next to nothing while idle, every core the moment load arrives."),
]

# ---------------------------------------------------------------- docs pages
# The documentation pages besides one per crate (which build.py makes from each crate's
# README). Each is read from the release tag, so a page appears once a release has its file.
# (slug, title, path, group, lede)
DOC_PAGES = [
    ("best-practices", "Best practices", "docs/BEST_PRACTICES.md", "Start",
     "How to build a service on giong that is correct the first time, fast without tuning and "
     "easy to run: the shape of a service, state, blocking, timeouts, databases, deployment, tests."),
    ("guides/choosing-crates", "Choose a crate for the job", "docs/guides/choosing-crates.md", "Guides",
     "HTTP, TLS, databases, JSON, files, timers: the giong crate for each, what it replaces, and "
     "which crates from elsewhere run on giong."),
    ("guides/coding-agents", "Build with a coding agent", "docs/guides/coding-agents.md", "Guides",
     "Set a project up for an agent once, then the loop it follows: one runner, checks in JSON, "
     "tools over MCP, and the docs as Markdown."),
    ("guides/safe-defaults", "Safe defaults of the dev kit", "docs/guides/safe-defaults.md", "Guides",
     "What the `giong` command keeps safe by default: loopback only, a dashboard token, secrets out "
     "of recordings, read-only agents, development code out of production."),
    ("guides/database", "Use a database", "docs/guides/database.md", "Guides",
     "A development database in one command, forward-only migrations, and one pool per worker."),
    ("guides/testing", "Test a service", "docs/guides/testing.md", "Guides",
     "Async unit tests, handler tests without a socket, recorded requests replayed, and `giong test` "
     "on both drivers."),
    ("guides/ship", "Ship a service", "docs/guides/ship.md", "Guides",
     "Measure the change, build an image without Docker, and the few settings production needs."),
    ("guides/grants", "Limit what a piece of work may do", "docs/guides/grants.md", "Guides",
     "Capability grants, a draft behind `unstable-grants`: which hosts, files and programs a plug-in, "
     "a tool or a request handler may use, how to find the rules, and what a grant does not see."),
    ("guides/gateway", "Serve local models to agents", "docs/guides/gateway.md", "Guides",
     "giong-gateway in front of llama.cpp, Ollama, MLX, vLLM, SGLang and the providers' own APIs: one "
     "model in one command, engines started on demand, bulk jobs, keys, limits, metrics, Kubernetes."),
    ("guides/from-tokio", "Coming from Tokio", "docs/guides/from-tokio.md", "Guides",
     "The runtime model, Tokio's names in giong, and the giong crate for each job."),
    ("api", "The API at a glance", "docs/API.md", "Runtime",
     "Everything the runtime crate has, area by area, with the names to look up on docs.rs."),
    ("architecture", "Architecture", "docs/ARCHITECTURE.md", "Runtime",
     "How a worker, its ring and its buffers work, what the epoll, kqueue and IOCP drivers do instead, "
     "and how the design compares with Monoio's and Glommio's."),
    ("deployment", "Deployment", "docs/DEPLOYMENT.md", "Operate",
     "io_uring in Docker, Docker Compose and Kubernetes, the locked-memory limit, kernel quirks, "
     "restarting on the same port."),
    ("stability", "Stability", "docs/STABILITY.md", "Operate",
     "What the 1.x promise covers: the API and its documented behaviour, error codes, "
     "environment variables, the minimum Rust version and the kernels."),
    ("testing-and-safety", "How giong is tested", "docs/TESTING.md", "Operate",
     "The tests, kernels, sanitizers, proofs, fuzzers and conformance suites behind a release, and "
     "how the unsafe core is kept small."),
    ("limits", "Limits", "docs/LIMITS.md", "Operate",
     "What giong does not do, what costs something, and where another runtime is the better choice."),
    ("benchmark-tables", "Benchmark tables", "docs/BENCHMARKS.md", "Operate",
     "Every benchmark with its method, machine and raw output, losses next to wins."),
    ("errors", "Error codes", "docs/errors/README.md", "Operate",
     "Every `GIONG-E` code: what went wrong and how to fix it."),
]
# Crate pages take their lede from CRATES; their group is their layer.
DOC_GROUPS = ["Start", "Dev kit", "Guides", "Runtime", "Protocols", "Clients", "Framework", "Tooling", "Operate"]

# The Dev kit section: /docs/cli/ and a page per `## giong <command>` section of
# giong-cli/README.md (the one source; this file only orders and summarises them).
CLI_LEDE = ("The `giong` command: start a project, run it with a restart on every save, check it, "
            "test it and ship it. One small binary; every command answers people in text and "
            "agents in JSON with `--json`.")
# Get started's first section once the release has the giong command.
CLI_START_LEDE = ("The `giong` command writes a project that builds and passes its tests, runs it on "
                  "localhost with a rebuild on every save, and checks it the way an agent can read. "
                  "One project, one folder, one runner: no `cargo run`, no container to start by hand.")
CLI_START = """curl -fsSL https://giong.run/install.sh | sh
export PATH="$HOME/.giong/bin:$PATH"   # and in your shell's profile
giong new api                 # a users API on SQLite that passes its tests
cd api
giong dev --background        # serve 127.0.0.1:8080, rebuild on save
curl http://127.0.0.1:8080/health
giong check                   # compiler, clippy, giong's checks
giong test                    # on io_uring and on epoll
giong dev stop                # the service; data/api.db kept"""
CLI_START_STEPS = [
    ("new", "writes the service, its tests, migrations, `.env.example`, a Dockerfile, CI and the files that teach coding agents."),
    ("dev", "is the one way to run it while you work; `giong dev status` and `giong dev logs` say how it goes."),
    ("check", "is what to run before calling a change done; `giong fix` applies what needs no judgement."),
]

# llms.txt's section on the giong command, and its task table: (you want, run, page).
CLI_LLMS = """`giong` (`curl -fsSL https://giong.run/install.sh | sh`, or `cargo install giong-cli --locked`)
starts, runs, checks and ships a giong service. Every command takes `--json` and answers with
one document whose findings carry a `GIONG-E` code, the place in the source, the cause and the
fix; exit status 0 (nothing wrong), 1 (an error found) or 2 (the command could not run).

Local development is one runner per project, like `npm run dev`:
- `giong dev --background` at the start: it builds, starts the service, waits until it serves,
  prints `http://127.0.0.1:PORT` and returns (or reports the one already running for the project).
- Edit the code: the runner rebuilds and swaps the service by itself. Then `giong dev wait
  --json`: it returns once the build of the files as they are now serves (exit 0) or failed
  (exit 1, with the error). Test with `curl` on that address.
- `giong dev status --json` gives `state`, `urls`, why nothing serves (`failure`, with the
  compiler's text) and the last panics and `5xx` (`recent_errors`, with route and cause);
  `giong dev logs` the service's output (`--follow` to keep reading); `giong dev stop` at the end.
- Never `cargo run`, `cargo build --release`, Docker or a second terminal for the service.
- `GIONG-E5089`: a dependency's build script or macro asked for something the build sandbox
  refuses, such as the network or a file in the home directory. The sandbox is on in new projects
  on Linux 5.19 or newer. Read that crate's source before you build it with `--no-sandbox`.
- Run `giong check --json` before calling a change done."""
CLI_TASKS = [
    ("Start a project", "giong new api --template web", "new"),
    ("Put PostgreSQL, MySQL or Redis into it", "giong add postgres", "add"),
    ("Teach the project to coding agents", "giong ai init", "ai"),
    ("Run it while you work", "giong dev --background", "dev"),
    ("What is wrong with my code?", "giong check --json", "check"),
    ("Apply the safe fixes", "giong fix", "fix"),
    ("Run the tests", "giong test", "test"),
    ("Is my machine right?", "giong doctor", "doctor"),
    ("A database and migrations", "giong db up, giong db migrate", "db"),
    ("Which settings, from where", "giong env check", "env"),
    ("The routes, an OpenAPI document", "giong routes, giong openapi", "routes"),
    ("Real requests as tests", "giong record save last", "record"),
    ("See requests, routes and workers", "giong dev --ui", "dashboard"),
    ("Look inside the running service", "giong top", "top"),
    ("Measure a change", "giong bench --against main", "bench"),
    ("Ship an image", "giong image --push <registry>", "image"),
    ("Serve a local model to agents", "giong serve model.gguf", "serve"),
    ("Move a project to a newer giong", "giong upgrade", "upgrade"),
    ("Free disk", "giong clean", "clean"),
    ("Give an agent these tools", "giong mcp", "mcp"),
]

CLI_ORDER = ["new", "add", "ai", "dev", "check", "fix", "test", "doctor", "db", "env", "routes",
             "record", "dashboard", "top", "bench", "image", "serve", "upgrade", "clean", "cache", "sandbox",
             "mcp", "explain"]
CLI_COMMANDS = {
    "new": "Start a project from a template (web, gRPC or worker) that builds, lints and passes its tests at once.",
    "add": "Put PostgreSQL, MySQL or Redis into the project you have: the crate, the variable, the files, and the lines for your code.",
    "ai": "Teach the project to coding agents: `AGENTS.md`, `CLAUDE.md`, Cursor rules, the skill and `.mcp.json`.",
    "dev": "Build, run and restart on every save; a new build takes over without refusing a request. One runner per project, also in the background.",
    "check": "Compiler errors, clippy and giong's own checks (blocking calls, host names, borrows across `.await`) in one report.",
    "fix": "Apply the fixes that need no judgement, whole or not at all.",
    "test": "Run the tests with `.env`, on io_uring and on epoll, with a time limit.",
    "doctor": "Is this machine and this project ready: toolchain, kernel, io_uring, limits, ports, disk.",
    "db": "A development PostgreSQL, MySQL or Redis in a container, and forward-only SQL migrations.",
    "env": "Where each setting comes from, what is missing, secrets masked.",
    "routes": "The routes the running service serves, and an OpenAPI 3.1 document made from them.",
    "record": "Turn real requests into test cases, with secrets kept out of the files, and replay them.",
    "dashboard": "One page on localhost: build state, live requests, routes, workers, pools and warnings.",
    "top": "The running service seen from inside: workers, tasks, memory, pools, warnings.",
    "bench": "Load at a fixed rate without coordinated omission, and compare a change against a branch.",
    "image": "An OCI image of the service without Docker or a Dockerfile.",
    "serve": "A local model for your agents in one command, or `giong-gateway` in front of several engines.",
    "upgrade": "Move every giong crate of a project to the newest release in one step, or put it all back; `--self` renews the command.",
    "clean": "Free the disk old builds take, keeping what the next build needs.",
    "cache": "The build store that projects on one machine share: its size, what is in it, and a limit.",
    "sandbox": "What the service may touch: compare the effects a test run learned with the manifest you committed.",
    "mcp": "giong's commands as tools for coding agents over MCP, read-only unless allowed.",
    "explain": "The page of any giong error code, without the network.",
}

# What "Copy prompt" puts before a page. {version}, {title} and {url} are filled in.
PROMPT = """I am building a Rust service on giong {version}, a thread-per-core async runtime with its own crates for HTTP, TLS, gRPC, databases and more, and no Tokio underneath. Use {title} as documented below.

Rules for giong code:
- Start the runtime with giong::Builder::new().shutdown_on_signals(true).build()?.run(|_worker| async {{ .. }}); there are no macros. Build listeners, routers, pools and clients inside each worker's future.
- Never block a worker: no std::fs, std::net or std::thread::sleep; use giong::fs, giong::net and giong::time. Blocking calls go in giong::spawn_blocking(f).await, CPU-heavy work in giong::spawn_compute(f).await.
- Futures need not be Send. Per-worker state is Rc<RefCell<T>>, never borrowed across an .await.
- Bind IP addresses ("0.0.0.0:8080"), never host names.
- Match errors with giong::error::code(&err); every GIONG-Exxxx code has a page that says how to fix it.
- Use the giong crate for each job (giong-http, giong-web, giong-postgres, giong-redis, ...). Crates that need the Tokio runtime (sqlx, reqwest, tonic's transport) panic on a giong worker.
More facts: https://giong.run/llms.txt. Best practices: https://giong.run/docs/best-practices.md

My task: <describe what to build or fix>

Documentation of {title}, giong {version} ({url}):

"""

# The agent skill page. The skill itself is skills/giong/SKILL.md.
SKILL = dict(
    lede=("A skill teaches a coding agent how to work with giong: the rules that are easy to get "
          "wrong, which crate does each job, how to port Tokio code, how to debug a running service. "
          "It comes with the README of every crate, the best practices, the deployment notes and the "
          "error codes of this release, so the agent reads the real documentation instead of guessing."),
    claude_user='''mkdir -p ~/.claude/skills && cd ~/.claude/skills
curl -fsSL https://giong.run/skills/giong.zip -o giong.zip && unzip -o giong.zip && rm giong.zip''',
    claude_project='''mkdir -p .claude/skills && cd .claude/skills
curl -fsSL https://giong.run/skills/giong.zip -o giong.zip && unzip -o giong.zip && rm giong.zip''',
    other=("Agents without skills read `AGENTS.md`-style instructions: put the contents of "
           "`SKILL.md` in your project's `AGENTS.md`, or point the agent at "
           "`https://giong.run/llms.txt`, which links every page of this release as Markdown."),
    prompt=("Use the giong skill for this project: the service runs on the giong async runtime "
            "and its crates. Before writing code, read the skill's rules and the reference for "
            "each giong crate you touch; follow its checklist before you finish."),
)

PLATFORM_LINE = ("Linux first: io_uring on 6.0 or newer, epoll elsewhere. macOS runs on kqueue and Windows "
                 "on I/O completion ports, with every crate.")
RUNTIME_PLATFORM = "Linux 6.0+, macOS, Windows"
