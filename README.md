<p align="center">
  <a href="https://giong.run"><picture>
    <source media="(prefers-reduced-motion: reduce)" srcset="https://raw.githubusercontent.com/giong-run/Giong/main/assets/readme-banner.webp">
    <img alt="giong, the Rust runtime built for the agent era" src="https://raw.githubusercontent.com/giong-run/Giong/main/assets/readme-banner-live.webp" width="100%">
  </picture></a>
</p>

<p align="center">
  <a href="https://github.com/giong-run/Giong/actions/workflows/main.yml"><img alt="CI" src="https://github.com/giong-run/Giong/actions/workflows/main.yml/badge.svg"></a>
  <a href="https://crates.io/crates/giong"><img alt="crates.io" src="https://img.shields.io/crates/v/giong?color=FF6A2B"></a>
  <a href="https://docs.rs/giong"><img alt="docs.rs" src="https://img.shields.io/docsrs/giong"></a>
  <img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue">
</p>

<p align="center">
  <a href="https://giong.run">Website</a> ·
  <a href="https://giong.run/docs/">Docs</a> ·
  <a href="https://giong.run/benchmarks/">Benchmarks</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="ROADMAP.md">Roadmap</a> ·
  <a href="https://x.com/giongrun">X</a>
</p>

giong is an async runtime for Rust services, with one thread per core (a worker) on io_uring, and
the crates a service needs on top of it: HTTP/1.1 to HTTP/3, TLS, gRPC, PostgreSQL, MySQL, Redis,
routing and JSON. There is no Tokio underneath.

It is built for a time when AI agents write much of the code. There is one strict way to do each
thing, every error says how to fix it, and an agent can ask a running service why it is slow.

It is named after Thánh Gióng, the child of Vietnamese legend who lay silent for three years and
then rose a giant: next to nothing while idle, every core the moment load arrives.

## Quick start

```sh
curl -fsSL https://giong.run/install.sh | sh   # Windows: irm https://giong.run/install.ps1 | iex
export PATH="$HOME/.giong/bin:$PATH"           # Linux and macOS; put it in your shell's profile too

giong new api                 # a JSON API on SQLite that passes its tests
cd api
giong dev --background        # serves on 127.0.0.1:8080, rebuilds on every save
giong check                   # the compiler, clippy and giong's own checks
giong test                    # the tests, on io_uring and on epoll
giong dev stop
```

It needs [Rust](https://rustup.rs) 1.89 or newer and nothing else: no database and no container to
start. `giong add redis` puts Redis into the project later, or PostgreSQL or MySQL into one without
a database. `giong image` builds a container image without Docker, and `--push` sends it to a
registry. Every other command is in [giong-cli](giong-cli/README.md).

Without the command, giong is a library like any other:

```sh
cargo add giong giong-web serde --features serde/derive,giong-web/serde
```

```rust,no_run
use giong::net::TcpListener;
use giong_web::middleware::{Logger, RequestId};
use giong_web::{json, Error, Req, Response, Router, Server, Sink};
use serde::Serialize;

#[derive(Serialize)]
struct User { id: u64, name: String }

async fn get_user(req: Req<()>) -> Result<Response, Error> {
    let id: u64 = req.param("id")?;                 // "abc" is a 400 that names `id`
    if id == 0 {
        return Err(Error::not_found("user_not_found", format!("no user {id}")));
    }
    json(200, &User { id, name: "Ada".into() })
}

fn main() -> std::io::Result<()> {
    giong::Builder::new()
        .shutdown_on_signals(true)                  // Ctrl-C and SIGTERM stop it gracefully
        .build()?
        .run(|_worker| async {                      // once on every core
            let app = Router::new()
                .get("/users/{id}", get_user)
                .layer(RequestId::new())
                .layer(Logger::new(Sink::Stdout))   // one JSON line per request
                .build(());
            let listener = TcpListener::bind("0.0.0.0:8080").expect("bind");
            Server::new().serve(listener, app).await;
        })
}
```

Next: [best practices](docs/BEST_PRACTICES.md) for the shape of a service, [coming from
Tokio](docs/guides/from-tokio.md), or a [whole service](examples/rest-api/README.md) with
PostgreSQL, a Redis cache and HTTPS.

## Why giong

**Errors say how to fix them.** Each has a stable code, the cause, the fix and [a page of its
own](docs/errors/README.md). This is `giong check` on a handler that blocks its worker:

```text
src/users.rs:145:5: warning GIONG-E5006: std::thread::sleep blocks the worker inside an async function
  every other task on this worker waits until it returns
  Fix: use giong's version (giong::fs, giong::net, giong::time::sleep), or run it with
  giong::spawn_blocking(|| ...).await; this check reads the source, so ignore it if this code
  never runs on a worker
```

**A build script cannot read your keys.** A build runs programs that strangers wrote: the build
script of every dependency, and every macro. On Linux 5.19 or newer, `giong` builds a new project in
[a sandbox](giong-cli/README.md#the-build-sandbox) where they have no network and see neither your
home directory nor your `.env`, and it names the crate that tries. A project you already have
switches it on with one line. It stops what happens at build time, not what the finished program does.

**The service answers questions.** [giong-mcp](giong-mcp/README.md) lets a coding agent look
inside a running service: which task blocks a worker and the line that spawned it, which tasks
leak, how full the pools are, where a slow route spends its time.

**One system call per turn.** Every read, write, accept and close on a socket that a turn of the
event loop produces enters the kernel in one `io_uring_enter`. That is about 0.05 system calls per request at
64 connections, where a server on epoll makes two.

**Idle costs next to nothing.** An HTTP/1.1 connection that has been idle for a second takes 190 bytes
of the process. In the same run Bun took 349, Node with Fastify 12,072 and Go 19,637.

**Cancelling loses nothing.** Drop an I/O future halfway and its buffer is kept until the kernel
lets go of it. A `timeout` around `recv` or `accept` loses no data and no connection.

**It stays on version 1.** A release adds and never changes what existing code means.
`cargo-semver-checks` guards the API on every change, and [STABILITY.md](docs/STABILITY.md) says
exactly what is promised.

How it works inside, and how the design compares with Monoio and Glommio, two other
thread-per-core runtimes on io_uring:
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Results at a glance

With 8 workers on bare metal, over a 25 Gbit/s network, the same small hand-written server answers
2.80M requests/s on giong, 2.74M on tuned Monoio, and 2.42M on raw Tokio, whose cores were not
full. giong-http, the full server, answers 2.55M.

Against the Tokio crate that each giong crate replaces, one core per side:

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/giong-run/Giong/main/assets/readme-results-dark.svg">
    <img alt="Bar chart of giong's crates against the Tokio crates they replace; the same numbers are in the table below" src="https://raw.githubusercontent.com/giong-run/Giong/main/assets/readme-results-light.svg" width="800">
  </picture>
</p>

<details>
<summary>The same numbers as a table, easier to read on a phone, with the script behind each</summary>

<!-- results: written by site/readme.py from site/content.py -->

| | giong | the other | |
|---|---|---|---|
| **Memory per idle HTTP/2 connection**, lower is better | 2.7 KiB (giong-http) | 23.8 KiB (axum) | **8.8×** less, [bench/h2.sh](bench/h2.sh) |
| **File reads**, 4 KiB reads/s, cached | 1.21M (giong::fs) | 158k (Tokio, spawn_blocking) | **7.7×**, [bench/fs.sh](bench/fs.sh) |
| **HTTP/2 over TLS**, requests/s, 27-byte answers, bare metal | 1.66M (giong-http) | 347k (axum) | **4.8×**, [bench/h2.sh](bench/h2.sh) |
| **PostgreSQL**, statements/s, one row by key | 390.6k (giong-postgres) | 125.1k (tokio-postgres, deadpool) | **3.1×**, [bench/postgres.sh](bench/postgres.sh) |
| **Uploads**, 900 KB bodies/s, read whole | 13.9k (giong-web) | 5.8k (axum) | **2.4×**, [raw results](bench/results/request-bodies/README.md) |
| **MySQL**, statements/s, one row by key | 185.8k (giong-mysql) | 117.0k (mysql_async) | **1.6×**, [bench/mysql.sh](bench/mysql.sh) |
| **gRPC**, 100-byte unary calls/s, tonic's client | 259.0k (giong-grpc) | 172.8k (tonic) | **1.5×**, [bench/grpc.sh](bench/grpc.sh) |
| **HTTPS**, requests/s, 27-byte answers, bare metal | 393.2k (giong-http + giong-tls) | 304.2k (axum + rustls) | **1.3×**, [bench/tls.sh](bench/tls.sh) |
| **HTTP/3**, requests/s, 27-byte answers, bare metal | 466.6k (giong-http) | 306.5k (h3 on quinn) | **1.5×**, [raw results](bench/results/quic/two-machines-2026-12/README.md) |
| **Routing and JSON**, requests/s | 152.5k (giong-web) | 118.3k (axum) | **1.3×**, [bench/web.sh](bench/web.sh) |
| **Redis**, GETs/s, at half the CPU per command | 640k (giong-redis) | 492k (redis-rs) | **1.3×**, [bench/redis.sh](bench/redis.sh) |

<!-- /results -->

</details>

In the HTTP/2 and HTTPS rows axum has a router and serialises with serde, and giong-http returns a
fixed string; the upload and routing rows compare like with like. On 8 KB answers HTTP/2 is 2.4
times axum and HTTP/3 1.3 times quinn. deadpool gives every statement a connection of its own;
giong-postgres sends the statements of 64 tasks over 3.

**Where giong loses:**

- Short requests that share two cores with long computations wait longer than on Tokio, which
  moves waiting work to another core: p99 2.37 ms against 1.29. giong-http does that only with
  `Server::rescue_after`, which costs throughput and is off by default.
- On one core Monoio is level over 64 connections and ahead over 16: giong serves 6 to 9% fewer
  1 KB answers, 9 to 10% fewer 1 KB uploads and up to 7% fewer 16 KB answers, depending on
  Monoio's io_uring settings ([all three measured](bench/results/monoio-rings/README.md)).
- One PostgreSQL connection shared by every task is 6% behind tokio-postgres, unless
  `Config::gather_answers` is on.
- An HTTP answer written by hand straight onto Tokio's sockets beats giong-http, 518k requests/s
  against 488k on one bare-metal core.
- Bodies sent in pieces over HTTP/1.1 are slower than with axum: on Linux
  [answers](bench/results/downloads/README.md) by 3 to 22% and
  [uploads](bench/results/request-bodies/README.md) by up to 17%. Over HTTP/1.1 giong-http's client
  gets answers of 900 KB 11% slower than reqwest.
- Bun holds an idle WebSocket in less memory (0.99 KB against 1.25) and broadcasts bursts about
  twice as fast.
- Quinn moves 4 to 7% more over QUIC where every tenth packet is lost, and 5% more on a clean path of
  20 ms. Without a delay giong-quic is ahead, 762k small requests/s against 699k on one bare-metal
  core and 19.1 Gbit/s in bulk against 14.5
  ([between two machines](bench/results/quic/two-machines-2026-12/README.md)).

Most of these runs are from November 2026, before 1.6, on a 4-vCPU cloud VM, or on an 8-core AMD
EPYC 4345P where a row says bare metal. They compare designs and are not a promise about the
newest release. Every table, with its method, machine and raw output:
[docs/BENCHMARKS.md](docs/BENCHMARKS.md).

## Choosing crates

Eighteen crates, released together under one version number:

| Crate | What it gives you | Instead of |
|---|---|---|
| [`giong`](docs/API.md) | The runtime: tasks, TCP, UDP, Unix sockets, files, timers, DNS, locks, channels, processes, signals | tokio |
| [`giong-web`](giong-web/README.md) | Router, middleware, JSON, forms, uploads, JWT, rate limits, metrics, traces | axum, tower-http |
| [`giong-http`](giong-http/README.md) | HTTP/1.1, HTTP/2 and HTTP/3, server and client, and WebSocket | hyper, reqwest, h3 |
| [`giong-tls`](giong-tls/README.md) | TLS 1.2 and 1.3, post-quantum by default, no OpenSSL | tokio-rustls |
| [`giong-grpc`](giong-grpc/README.md), [`giong-grpc-build`](giong-grpc-build/README.md) | gRPC servers and clients, generated without `protoc` | tonic |
| [`giong-proto`](giong-proto/README.md) | Protocol Buffers read in place, without copies | prost |
| [`giong-quic`](giong-quic/README.md) | QUIC on giong's UDP sockets | quinn |
| [`giong-postgres`](giong-postgres/README.md) | PostgreSQL client and pool | tokio-postgres, sqlx |
| [`giong-mysql`](giong-mysql/README.md) | MySQL and MariaDB client and pool | mysql_async, sqlx |
| [`giong-redis`](giong-redis/README.md) | Redis client and pool, Pub/Sub, Cluster, Sentinel | redis-rs, fred |
| [`giong-json`](giong-json/README.md) | Strict JSON with limits, with or without serde | serde_json |
| [`giong-flate`](giong-flate/README.md) | deflate, zlib and gzip | flate2 |
| [`giong-mcp`](giong-mcp/README.md) | A running service's workers, tasks and pools, for an AI agent | tokio-console |
| [`giong-mcp-server`](giong-mcp-server/README.md) | MCP servers of your own: a tool for an AI agent is an `async fn` | rmcp |
| [`giong-gateway`](giong-gateway/README.md) | One address in front of llama.cpp, Ollama, vLLM, OpenAI and Anthropic | LiteLLM |
| [`giong-compat`](giong-compat/README.md) | Tokio's I/O traits on giong's streams, for crates such as h2 | |
| [`giong-cli`](giong-cli/README.md) | The `giong` command: `new`, `dev`, `check`, `test`, `db`, `image` and the rest | |

HTTPS, certificates from Let's Encrypt, HTTP/3, the client and WebSocket in giong-http, JWT and
traces in giong-web, and Cluster and Sentinel in giong-redis are cargo features, off by default.

Crates that need no runtime, such as serde, work as they are. Crates that need the Tokio runtime,
such as sqlx and reqwest, do not run on giong. [Choose a crate for the
job](docs/guides/choosing-crates.md) covers every case, with what was measured.

## For coding agents

- `giong new` writes `AGENTS.md`, `CLAUDE.md`, Cursor rules, a skill and `.mcp.json`, and
  `giong ai init` adds them to a project you already have. Every command answers in JSON with
  `--json`. The whole loop: [build with a coding agent](docs/guides/coding-agents.md).
- [giong.run/llms.txt](https://giong.run/llms.txt) has the facts a model gets wrong. Every page of
  the documentation is also Markdown, and the [agent skill](https://giong.run/docs/agent-skill/) is
  one download.
- To let an agent look inside a service, start giong-mcp's server next to the runtime. A project from
  `giong new` already does; elsewhere, `cargo add giong-mcp` and keep the value it returns. It starts
  only when `GIONG_MCP` is set, listens on this machine only and changes nothing:

```rust,no_run
fn main() -> std::io::Result<()> {
    let rt = giong::Builder::new().shutdown_on_signals(true).build()?;
    let _mcp = giong_mcp::start_from_env(&rt.handle()); // keep it: dropping it stops the server
    rt.run(|_worker| async {
        // ... the service ...
        giong::shutdown_signal().await;
    })
}
```

```sh
export GIONG_MCP=127.0.0.1:7777 GIONG_MCP_TOKEN=$(openssl rand -hex 16)
cargo run --release
# in another terminal, with the same GIONG_MCP_TOKEN
claude mcp add --transport http giong http://127.0.0.1:7777/mcp \
    --header "Authorization: Bearer $GIONG_MCP_TOKEN"
```

## Platforms

| | Linux | macOS | Windows |
|---|---|---|---|
| Driver | io_uring on 6.0 or newer (6.1+ recommended); epoll elsewhere, tested down to 5.15 | kqueue | I/O completion ports |
| Tested on | six kernels from 5.15 to 6.18, x86-64 and arm64 | macOS 15 and 26, Apple Silicon | Windows Server 2022 and 2025 |
| Use it for | production | developing on a Mac | services that have to run there |

Every crate runs on all three. Linux is where giong is tuned and measured most. On an M4 Mac
small requests are level with Tokio or ahead with one worker and about 5% behind on raw TCP with four
on a full machine, and large answers streamed without TLS are 38 to 51% behind axum
([numbers](docs/BENCHMARKS.md#macos)); the first numbers for Windows come from shared virtual
machines ([numbers](docs/BENCHMARKS.md#windows)). Some features are Linux only
([the differences](docs/design/portability.md)).

**Docker** blocks io_uring with its default profile, so giong runs on epoll there by itself and
says so once on stderr. [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) shows how to allow io_uring in
Docker, Compose and Kubernetes, and covers CPU and memory limits and stopping cleanly.

**Rust 1.80** or newer for the crates. giong-quic and giong-http's `http3` need 1.85, the SQLite
project of `giong new` and giong-gateway's `jobs` 1.89, and the `allocator-api` feature 1.100.

## Is it ready?

The API has been frozen since 1.0, and [every change is tested](docs/TESTING.md) with more than
5,700 tests on both Linux drivers, macOS and Windows, with sanitizers, model checkers, proofs, more
than 80 fuzz targets and nightly soaks. It is also young: one service runs on it in production so
far, its author's, and nobody outside the project has audited it. [docs/LIMITS.md](docs/LIMITS.md)
lists what giong does not do. Measure your own workload before you switch.

## Documentation

| Page | What it is for |
|---|---|
| [Best practices](docs/BEST_PRACTICES.md) | The shape of a service, state, timeouts, databases, deployment, tests |
| [The API at a glance](docs/API.md) | The runtime's parts, area by area; the reference is on [docs.rs](https://docs.rs/giong) |
| [Guides](https://giong.run/docs/) | Databases, testing, shipping, local models, coming from Tokio |
| [Error codes](docs/errors/README.md) | Every `GIONG-E` code: what went wrong and how to fix it |
| [Deployment](docs/DEPLOYMENT.md) | Docker, Kubernetes, kernels, limits |
| [All documents](docs/README.md) | Architecture, testing, proofs, reviews and the rest |

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) explains how to build, test and make a first change, and
[AGENTS.md](AGENTS.md) is the same for coding agents. Report a vulnerability privately, as
[SECURITY.md](SECURITY.md) describes. Everyone is held to the [code of
conduct](CODE_OF_CONDUCT.md).

giong is designed and directed by [@thekivashyn](https://github.com/thekivashyn); AI coding agents
write most of its code ([how](docs/DEVELOPMENT.md)). With contributions from:

- [@alejandrodev-vn](https://github.com/alejandrodev-vn): found the file descriptors left
  open at runtime shutdown ([#4](https://github.com/giong-run/Giong/issues/4), fixed in 0.2.1).
- [@concacotdua](https://github.com/concacotdua): the `fast-gzip` feature of giong-web,
  31% less server CPU per gzipped response
  ([#429](https://github.com/giong-run/Giong/pull/429), shipped in 1.5.4),
  `Listener::set_auto_reconnect` of giong-postgres
  ([#1183](https://github.com/giong-run/Giong/pull/1183)), and `BodySender::send_shared` of
  giong-http, asked for in [#1181](https://github.com/giong-run/Giong/issues/1181) with an
  implementation of their own.

Every release thanks its contributors in [CHANGELOG.md](CHANGELOG.md).

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option. Unless you state otherwise, any
contribution you submit is licensed the same way, without additional terms.
