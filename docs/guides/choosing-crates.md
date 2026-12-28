# Choose a crate for the job

Which crate to use for each job a service has, what it replaces, and which crates from elsewhere run on giong. Unless a row says otherwise, the numbers compare one core with one core; the core primitives, the locks and `giong::ipc` ran on two. The method, the machines and the raw output are in [the benchmark tables](../BENCHMARKS.md).

## The order to try

1. **A giong crate.** Each one was written for giong: it reads into the worker's buffer pool, hands owned buffers to the kernel, and batches system calls (many requests per read and many answers per write on a connection, the statements of every task pipelined over a pool's few connections).
2. **A crate that needs no runtime.** serde, rustls, the combinators of `futures`, and anything else built only on `std::future` run on giong as they are.
3. **A Tokio-ecosystem crate that takes a stream from you**, over [`giong_compat::Compat`](../../giong-compat/README.md): h2, tokio-rustls, hyper's `conn` API, tokio-util's codecs. This is the bridge for a protocol giong has no crate for yet, not a second way to do what a giong crate does.
4. **A crate that needs the Tokio runtime** (reqwest, sqlx, tonic's `transport`, redis-rs, most cloud SDKs) does not run on giong's workers: it panics with "there is no reactor running", or never finishes. Use the giong crate for the job if there is one; otherwise run the crate on a Tokio runtime in a thread of its own and pass work to it over a channel.

To tell 3 and 4 apart: a crate of step 3 takes a stream you made (`S: AsyncRead + AsyncWrite`) and gives back a future or a connection object for your task to poll. A crate of step 4 opens its own sockets (`connect(url)`), sleeps or spawns: `cargo tree -e features -i tokio` shows it turning on Tokio's `net`, `time`, `rt` or `process` feature. Running it once settles it.

## HTTP, TLS and RPC

| You need | Use | Instead of | Measured against it |
|---|---|---|---|
| An HTTP/1.1 server | [`giong-http`](../../giong-http/README.md) | hyper, axum | 1.2 to 1.6 times axum on `/json` (1.2 where the load generator was the limit), 2.8 to 3.3 times on 8 KB answers in a VM and 2.3 times on bare metal (giong-http's handler writes their JSON by hand, axum's goes through serde); 1.8 times when both run the same handler, through giong-web ([throughput](../BENCHMARKS.md#throughput-at-50-connections)). Uploads of 200 KB to 5 MB that the handler reads whole, through giong-web too: 1.3 to 2.4 times axum without TLS. In pieces, uploads are level to 17% behind it ([uploads](../../bench/results/request-bodies/README.md)) and downloads 3 to 22% behind ([downloads](../../bench/results/downloads/README.md)) |
| An HTTP/2 server | `giong-http`, on by default | hyper, axum | 3.8 to 4.4 times axum on small answers, 2.5 to 3.0 times on 8.5 KiB ones (giong-http's JSON written by hand, as above), over TLS on bare metal 4.8 times on small answers (7.0 times with 100 streams on each connection) and 2.4 times on 8 KB ones ([giong-http](../../giong-http/README.md)) |
| HTTP/3 | `giong-http`, feature `http3` | h3 on quinn | On bare metal 1.3 times the requests on one worker and 1.7 times on four, against one quinn endpoint on a four-thread runtime (one endpoint per core was not measured); level on 8 KB answers with one worker |
| WebSocket | `giong-http`, feature `websocket` | tokio-tungstenite, fastwebsockets | 4.3 times fastwebsockets on pipelined echoes; behind it by 1.3 to 1.4 times with 100 busy connections and one message each in flight ([results](../../giong-http/README.md#performance)) |
| Routing, JSON, middleware | [`giong-web`](../../giong-web/README.md) | axum, tower-http | 1.3 times axum on `/json` and 1.8 times on 8 KB answers; with request ids, gzip and a timeout, 1.9 and 2.3 times ([routing](../BENCHMARKS.md#routing-json-and-middleware)) |
| An HTTP client | `giong-http`, feature `client` | reqwest, hyper's client | 1.6 to 1.8 times reqwest 0.12 over HTTP/1.1 with 64 connections each, 1.2 to 1.7 times with giong-http's default of 16; over HTTP/2 2.0 to 2.2 times on small answers, 1.2 to 1.3 times on 8.5 KiB ones. With bodies of 900 KB level over HTTP/2; over HTTP/1.1 11% behind on `GET`, and on `POST` level without TLS and 8% behind with it ([large bodies](../../bench/results/request-bodies/README.md#the-client)) |
| TLS | [`giong-tls`](../../giong-tls/README.md) | tokio-rustls | rustls' handshake with giong's own records and key exchange. With `giong-http` on bare metal: 1.3 times axum + rustls on `/json`, 2.0 times on 8 KB answers (JSON written by hand, as above), 1.18 times the new connections per second ([bare metal](../../bench/results/bare-metal-epyc-4345p/linux-7.0/1.5.x/README.md)). On a cloud VM the handshakes are level once axum is set to prefer AES-128-GCM, as giong does ([HTTPS](../BENCHMARKS.md#https)) |
| Certificates from Let's Encrypt | [`giong-http`](../../giong-http/README.md#certificates-that-renew-themselves), feature `acme` | certbot, rustls-acme | Got and renewed by the server itself, for HTTP/1.1 and HTTP/2; no wildcard names. Nothing to measure |
| gRPC | [`giong-grpc`](../../giong-grpc/README.md), with [`giong-grpc-build`](../../giong-grpc-build/README.md) | tonic, prost | 1.3 to 1.5 times tonic on 100-byte unary calls, 1.2 to 1.25 times on 10 kB ones, 3.8 to 4.0 times on server streams (tonic's sent through a channel, as is usual), half the memory per open stream; a one-thread client level to 14% ahead ([giong-grpc](../../giong-grpc/README.md#measured-against-tonic)) |
| Protocol Buffers | [`giong-proto`](../../giong-proto/README.md) | prost | 1.45 to 2.5 times prost 0.13 at decoding and reading real messages, 1.0 to 2.0 times at encoding, 3% slower on a 34-byte message of six numbers; no allocation per decode ([speed](../../giong-proto/README.md#speed)) |
| QUIC on its own | [`giong-quic`](../../giong-quic/README.md) | quinn | About level: 3.99 against 4.19 µs of CPU per request, the same bulk rate in a VM. On bare metal only a test server on giong's UDP sockets was measured, before giong-quic could send without a copy, and it was behind: 10.5 against 14.8 Gbit/s in bulk on one core, and 498k against 680k requests a second |
| An MCP server: tools, prompts and data for AI agents | [`giong-mcp-server`](../../giong-mcp-server/README.md) | rmcp | 6.1 times the calls a second of rmcp on 2 CPUs of a cloud VM, for a tool that only adds two numbers; the work of a real tool costs the same on both ([compared](../../giong-mcp-server/README.md#speed)) |
| An address in front of AI models | [`giong-gateway`](../../giong-gateway/README.md) | LiteLLM, Bifrost | 46,266 requests/s on one CPU in front of an engine that answers at once; Bifrost 2,969, LiteLLM 61 ([compared](../../giong-gateway/README.md#against-other-gateways)) |

## Data

| You need | Use | Instead of | Measured against it |
|---|---|---|---|
| PostgreSQL | [`giong-postgres`](../../giong-postgres/README.md) | tokio-postgres, sqlx | 3.1 times tokio-postgres + deadpool at its best on one row by key, 2.0 times on 100 rows. On one connection shared by every task 6% behind tokio-postgres; with `Config::gather_answers` 3.3 times ahead by key and 7% behind on 100 rows ([PostgreSQL](../BENCHMARKS.md#postgresql)) |
| MySQL, MariaDB | [`giong-mysql`](../../giong-mysql/README.md) | sqlx, mysql_async | 1.6 times mysql_async, the faster of the two, at its best on one row by key and 1.8 times on 100 rows; 4.0 and 2.8 times SQLx ([MySQL](../BENCHMARKS.md#mysql)) |
| Redis | [`giong-redis`](../../giong-redis/README.md) | redis-rs, fred | 1.1 to 1.8 times redis-rs on small commands at 42% to 55% of its CPU per command, 1.25 to 2.5 times on 8 KiB values at 44% to 76% ([Redis](../BENCHMARKS.md#redis)) |
| Redis Cluster, Sentinel | `giong-redis`, features `cluster` and `sentinel` | redis-rs's cluster, fred | Not measured against them; after a failover a pool is on the new primary under a millisecond after the sentinels name it |
| JSON | [`giong-json`](../../giong-json/README.md), or serde_json, which runs as it is | serde_json | Against serde_json with `preserve_order` and `float_roundtrip` (with its default features only three small giong-web bodies were measured, 1.35 to 1.73 times as fast: [results](../../bench/results/web-json/README.md)): parses into a value 1.5 to 2.1 times as fast, in a quarter to half of the memory, and writes one 1.4 to 1.5 times as fast (1.65 on floats, which giong-json keeps as text); reads and writes structs level to 1.65 times as fast ([speed](../../giong-json/README.md#speed-and-memory)) |
| gzip, zlib, deflate | [`giong-flate`](../../giong-flate/README.md) | flate2, miniz_oxide | Decompresses twice as fast as miniz_oxide (909 against 454 MB/s) and compresses 1.1 to 2.7 times as fast; libdeflate, in C, is still ahead of it ([speed](../../giong-flate/README.md#measured-against-miniz_oxide)) |
| Files | `giong::fs` | `tokio::fs` | With all data in the page cache: 7.7 to 9.6 times Tokio on reads at an offset, where Tokio is at its best with `spawn_blocking`, and 15 to 16 times `tokio::fs::File`; 3.4 to 4.4 times on whole small files; a blocking `std` read of a small file beats every async one. Reads from the disk were not measured ([file I/O](../BENCHMARKS.md#file-io)) |
| Messages between processes on one host (Linux) | `giong::ipc` | `tokio::net::UnixStream` | Shared memory: 6.4 times giong's own `UnixStream` on round trips with spinning workers and 7.8 times without, 1.4 times on streams of small messages at about 0.7 times the CPU; not measured against Tokio ([results](../../bench/results/ipc-giong/README.md)) |

## Inside a service

| You need | Use | Instead of | Measured against it |
|---|---|---|---|
| Tasks, timers, channels, locks | `giong::spawn`, `giong::time`, `giong::sync` | `tokio::spawn`, `tokio::time`, `tokio::sync` | 1.3 to 3.8 times Tokio; locks, semaphores and notifications 1.2 to 2.5 times within a worker and 0.95 to 0.96 times across threads ([locks](../BENCHMARKS.md#locks-semaphores-and-notifications)). Ahead of Monoio and Glommio on spawning, oneshots and chains of tasks. Monoio passes values within one thread faster than `mpsc`, though not than `sync::local` (feature `unstable-local-sync`), and Glommio bounces a value between two tasks faster ([core primitives](../BENCHMARKS.md#core-primitives)) |
| Name lookups | `giong::net::lookup_host`, `net::Resolver` | `tokio::net::lookup_host`, hickory-resolver | `localhost` from giong's cache of `/etc/hosts` in 157 ns, against 31.7 µs for Tokio, which calls `getaddrinfo` on another thread each time ([core primitives](../BENCHMARKS.md#core-primitives)); DNS over the network not measured |
| File uploads (`multipart/form-data`) | giong-web's `Req::multipart` | multer | 2.36 times multer on a 100 MiB upload, parsing only ([results](../../bench/results/web-multipart/README.md)) |
| JSON Web Tokens | `giong-web`, feature `jwt` | jsonwebtoken | 1.4 to 1.7 times jsonwebtoken (aws-lc-rs) with HMAC; where the signature is checked, 1.24 to 1.35 times with `ES384` and up to 17% slower with Ed25519, P-256 and RSA ([results](../../bench/results/web-jwt/README.md)). With these four a token that it remembers having let in skips that check and takes 1.1 to 1.6 µs instead of 27 to 184 ([results](../../bench/results/web-jwt-remembered/README.md)) |
| Metrics for Prometheus | `giong::metrics`, giong-web's `middleware::Metrics` | prometheus, metrics-exporter-prometheus | Not measured against them; the middleware adds about 430 instructions to a request |
| Rate limits | giong-web's `middleware::RateLimit` | tower_governor | Not measured against it; 1,319 instructions and one allocation per counted request |
| Traces to an OpenTelemetry collector | `giong-web`, feature `otlp` | opentelemetry-otlp, tracing-opentelemetry | Not measured against them; 10,946 instructions per unsampled request and 15,514 per sampled one, against 9,822 with a middleware that does nothing |
| To see inside a running service | [`giong-mcp`](../../giong-mcp/README.md) | tokio-console | An MCP server for a coding agent; costs about 9 instructions per poll of a task |

## What `Compat` costs

A Tokio crate run on giong through `Compat` keeps its own way of reading, writing and pipelining, and pays for a copy where the two kinds of buffers meet. Measured on one TCP stream with no protocol on top ([the details](../../giong-compat/README.md#what-it-costs)):

- **Sending**: large writes go straight from the caller's memory to the socket, from 9% above to 6% below Tokio's CPU per byte.
- **Receiving**: 14% more CPU per byte than Tokio through `AsyncBufRead` and 19% more with `read`, most of it in giong's own receive.
- **Small requests and replies**: up to 5% more CPU than giong's own `recv`, and level with Tokio.

No protocol crate over `Compat` has been measured against the giong crate for the same protocol. The reason to prefer the giong crate is its design, and the gaps in the tables above.
