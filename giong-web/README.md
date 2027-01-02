# giong-web

Routing, middleware and JSON for HTTP services on the [giong](../README.md) runtime, on top of [`giong-http`](../giong-http/README.md). A handler is a plain `async fn`; every error, yours or the framework's, is answered as a problem+json body with a stable code (the three answers `giong-http` gives before a request reaches the app are the [exception](#errors)). No macros, no Tokio.

```toml
[dependencies]
giong = "1.6.46"
giong-web = { version = "1.6.46", features = ["serde"] }
serde = { version = "1", features = ["derive"] }
```

```rust,no_run
use std::time::Duration;
use giong::net::TcpListener;
use giong_web::middleware::{Compression, Logger, RequestId, Timeout};
use giong_web::{json, Error, Req, Response, Router, Server, Sink};
use serde::{Deserialize, Serialize};

struct State {
    greeting: &'static str,
}

#[derive(Deserialize)]
struct NewUser {
    name: String,
}

#[derive(Serialize)]
struct User {
    id: u64,
    name: String,
}

async fn hello(req: Req<State>) -> Result<Response, Error> {
    let name: String = req.param("name")?;
    Ok(Response::text(format!("{}, {name}!", req.state().greeting)))
}

async fn get_user(req: Req<State>) -> Result<Response, Error> {
    let id: u64 = req.param("id")?; // "abc" is a 400 that names `id`
    if id == 0 {
        return Err(Error::not_found("user_not_found", format!("no user {id}")));
    }
    json(200, &User { id, name: "Ada".into() })
}

async fn create_user(req: Req<State>) -> Result<Response, Error> {
    let new: NewUser = req.json()?; // 415, 400 or 422 with what is wrong
    json(201, &User { id: 1, name: new.name })
}

fn main() -> std::io::Result<()> {
    giong::Builder::new()
        .shutdown_on_signals(true)
        .shutdown_grace(Duration::from_secs(10))
        .build()?
        .run(|_worker| async {
            // Every worker builds its own app: nothing is locked, nothing needs `Send`.
            let app = Router::new()
                .get("/hello/{name}", hello)
                .get("/users/{id}", get_user)
                .post("/users", create_user)
                .layer(RequestId::new())
                .layer(Logger::new(Sink::Stdout))
                .layer(Compression::new())
                .layer(Timeout::new(Duration::from_secs(10)))
                .build(State { greeting: "Hello" });
            let listener = TcpListener::bind("0.0.0.0:8080").expect("bind");
            Server::new().serve(listener, app).await;
        })
}
```

## What it does

- **One way to write a handler.** `async fn(Req<S>) -> Result<Response, Error>`, where `S` is the state given to `build`. `?` works on any error type: what the client should know is an `Error` with a status, a code and a detail; anything else becomes a `500` whose cause goes to the log and never to the client.
- **A panic fails one request, not the connection.** A handler or middleware that panics is answered with a `500` (`GIONG-E1210`) whose logged cause is the panic's message, with the request id and the log line of any other error; the connection, and over HTTP/2 every other request on it, carries on. (With `panic = "abort"` the process still stops.)
- **Typed parameters.** `req.param::<u64>("id")?` and `req.query_param::<u32>("page")?` parse into any `FromStr` type. A value that does not parse is a `400` naming the parameter, the value and the type expected. With `serde`, `req.query::<T>()` reads the whole query string into a struct, `req.json::<T>()` a JSON body and `req.form::<T>()` an HTML form; their string fields are `String`, or `Cow<'a, str>` with `#[serde(borrow)]`, never `&str`, which cannot hold an escaped value (giong-web answers that `500` with a cause that says so, rather than blame the client). Both query APIs follow one strict rule: a key that is read appears once, and the whole query string is valid percent-encoding, or the answer is a `400`.
- **Routing that answers what it can for you.** Patterns with parameters (`/users/{id}`) and a catch-all (`/files/{*path}`). A literal segment wins over a parameter and a parameter over a catch-all, with backtracking, so `/users/me` and `/users/{id}` live side by side. `HEAD` is answered by the `GET` route, `OPTIONS` and `405` with `Allow` for every path, and a `404` for `/users/` asks "did you mean /users?" when that route exists.
- **Errors that explain themselves.** Every error answer is an [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) problem+json body with a code an agent or a client can match on, and the request id when there is one. The codes giong-web uses itself (`GIONG-E1201` to `GIONG-E1218`) each have a page with the cause and the fix in [docs/errors](../docs/errors/README.md).
- **Mistakes in the program fail at startup, not on the first request.** Two routes that would answer the same requests, a pattern that is not valid, or middleware settings that cannot work (any origin with credentials) panic with a code and the line that added them.
- **Middleware is one `async fn`.** They run in the order added, and those of a nested router only for its routes and the `404`, `405` and preflight answers under its prefix. Included: request ids, JSON-line logs, request metrics for Prometheus, CORS, rate limits, gzip and timeouts, and with the `tracing` feature a `tracing` span per request.
- **Bodies of any size.** The routes of a router with `stream_bodies(max)` read their request body as it arrives; any handler can write its response body as it is produced. See "Streaming".
- **Tested without a socket.** `App::handle(request)` answers a `Request` built with `Request::from_bytes`, so routes and middleware are tested with plain unit tests.
- **Per-worker and lock-free.** The app, its state and its middleware live on one worker. A worker that compresses a large body yields to the others' requests every 64 KiB.

## Routing

```rust
use std::path::PathBuf;
use std::time::Duration;
use giong_web::middleware::Timeout;
use giong_web::{App, Error, Req, Response, Router};

struct State {
    root: PathBuf,
}

fn app(state: State) -> App<State> {
    let members = Router::new()
        .get("/", list_members)          // GET /teams/{team}
        .get("/members/{id}", member)    // GET /teams/{team}/members/{id}
        .layer(Timeout::new(Duration::from_secs(2))); // these routes, and the 404s under /teams/{team}
    Router::new()
        .get("/files/{*path}", file)     // path = "a/b c.txt" for /files/a/b%20c.txt
        .nest("/teams/{team}", members)
        .build(state)
}

async fn list_members(req: Req<State>) -> Result<Response, Error> {
    let team: String = req.param("team")?;
    Ok(Response::text(format!("the members of {team}")))
}

async fn member(req: Req<State>) -> Result<Response, Error> {
    let (team, id): (String, u64) = (req.param("team")?, req.param("id")?);
    Ok(Response::text(format!("member {id} of {team}")))
}

async fn file(req: Req<State>) -> Result<Response, Error> {
    // Never `..`, `.`, NUL or absolute, so it stays under the root.
    let path: String = req.param("path")?;
    let full = req.state().root.join(&path);
    let bytes = giong::fs::read(&full).await?;
    Ok(Response::new(200).body(bytes))
}
```

- A path parameter is one segment, percent-decoded; the catch-all takes the rest of the path, at least one character. A pattern has at most 16 parameters.
- `req.param` refuses (`400`, `GIONG-E1205`) a value that could leave a directory once decoded: a `.` or `..` segment (`/files/../x`, `%2E%2E`, `..%2F`), a NUL (`%00`), a `/` (`%2F`) in a one-segment parameter, or a catch-all value starting with `/`. A route that wants such values reads `req.param_raw(name)`, the value as sent, and checks it itself.
- **Which route answers.** At each segment a literal beats a parameter and a parameter beats a catch-all. Among the paths that match, the most specific one *with a route for the request's method* answers: with `GET /users/me` and `DELETE /users/{id}`, `DELETE /users/me` goes to `/users/{id}` with `id = "me"`. (Routers such as axum's pick the path first and answer `405`.) So `Allow`, in a `405` and in the automatic answer to `OPTIONS`, lists every method that would route to the URL, from every path that matches. To keep a literal path to its own methods, give it routes for the others.
- Middleware layered on a nested router run for its routes, and for what giong-web answers by itself for its paths: the automatic `OPTIONS` (CORS preflights included, through the middleware of the route the preflight asks about) and the `405` for a path of one of its routes, and the `404` for a path under its prefix. So `Cors` can be layered on the router nested at `/api`.
- `/users` and `/users/` are different paths. giong-web does not redirect from one to the other; its `404` names the one that exists.
- `req.route()` gives the pattern that matched (`/teams/{team}/members/{id}`), for logs and metrics.
- `Router::route(method, pattern, handler)` takes any method; `get`, `post`, `put`, `patch` and `delete` are shortcuts.
- There is no `merge`. To keep the routes under one prefix in several routers (public ones and ones behind a key, say), `nest` each of them at the same prefix: `.nest("/api", public).nest("/api", private)`. Each keeps its own middleware; a `404` under the prefix goes through the first one's.

## Errors

```json
{"status":400,"code":"GIONG-E1205","title":"Bad Request","detail":"path parameter `id`: cannot read \"abc\" (invalid digit found in string); expected an unsigned integer","request_id":"3f9a0c1e7d2b4a59000200000000002a"}
```

| Status | Code | When |
|---|---|---|
| 404 | `GIONG-E1203` | no route for the path |
| 405 | `GIONG-E1204` | the path has routes, not for this method; `Allow` lists them |
| 400 | `GIONG-E1205` | a path or query parameter that does not parse |
| 500 | `GIONG-E1206` | the handler asked for a parameter its route does not have (a bug: the cause names the route) |
| 400, 422 | `GIONG-E1207` | a JSON body that is not JSON, or a form that is not valid percent-encoding (`400`); one that does not fit the type (`422`) |
| 415 | `GIONG-E1208` | a body that should be JSON or a form and has another `Content-Type` |
| 503 | `GIONG-E1209` | `Timeout` ran out |
| 500 | `GIONG-E1210` | the handler failed, or a handler or middleware panicked; the cause is logged, never sent |
| 503 | `GIONG-E1211` | a database or service the handler needs cannot be reached (giong's connect, timeout and pool errors); `Retry-After: 1`. A statement the database cancelled at its own statement timeout (`GIONG-E3004`) is not among them: it is a `500` |
| 403 | `GIONG-E1212` | a CORS preflight that `Cors` refused, saying which of origin, method or header |
| 429 | `GIONG-E1216` | `RateLimit`: the client is over its limit; `Retry-After` says when to come back |

Your own errors take your own codes: `Error::not_found("user_not_found", "no user 42")`, `Error::conflict(..)`, `Error::new(429, "rate_limited", ..).with_header("Retry-After", "30")`. `Error::new` and `with_header` panic on a status outside `400..=599` and on a header value with a control character, which suits literals; a status or a value that comes from elsewhere goes through `Error::from_status` (anything else becomes `502`, the status given logged) and `try_with_header` (`Err` gives the error back without the header). `Error::of(&response)` reads the error back from a response, for middleware and tests. Every error response has `Cache-Control: no-store`.

**Not problem+json: what `giong-http` refuses before the app sees the request.** A body larger than the server's `max_body_size` (`413`; 1 MiB unless changed, so a large JSON `POST` is enough), a head larger than its limit (`431`) and a request that is not valid HTTP (`400`) are answered by the server below giong-web: the status with an empty body, no code, no `X-Request-Id`, and no line from `Logger` or `Trace`, since no middleware runs. A client should read a `4xx` without a body as one of these three. The same goes for a request refused because the worker already holds as many request bytes as the server's `max_buffered_request_bytes` allows: `503` with `Retry-After: 1` and a plain-text body that starts with `GIONG-E1120` (over HTTP/2 the stream is refused with `REFUSED_STREAM` instead); retry it. On a route with `stream_bodies`, a body announced as longer than the route's limit is refused before the handler runs, the same bare way; one that grows past the limit while the handler reads it is a problem+json `413` (`GIONG-E1111`).

`?` finds a giong code anywhere down the error's `source()` chain, so a pool timeout wrapped in your own error type is still a `503`. It reads the code from the type of giong's errors and from the start of the companion crates' messages, never from the text of an `io::Error`.

## Middleware

```rust
use giong_web::{Error, Middleware, Next, Req, Response};

struct RequireAuth;
struct UserId(u64);

impl<S: 'static> Middleware<S> for RequireAuth {
    async fn call(&self, mut req: Req<S>, next: Next<'_, S>) -> Result<Response, Error> {
        match req.header_str("authorization") {
            Some(token) if token.starts_with("Bearer ") => {
                req.set_extension(UserId(42)); // the handler reads req.extension::<UserId>()
                Ok(next.run(req).await)
            }
            _ => Err(Error::unauthorized("no_token", "send a bearer token")
                .with_header("WWW-Authenticate", "Bearer")),
        }
    }
}
```

`next.run(req)` returns the `Response`, with an error from further in already turned into its problem+json answer, so a middleware sees and can change every response. The first layer added is the outermost, the reverse of axum's `Router::layer` (where the last one added is): code ported from axum lists its layers the other way round. Add them in this order, outermost first:

| Middleware | What it does | Defaults |
|---|---|---|
| `RequestId::new()` | gives every request an id (`req.request_id()`) and sends it back in `X-Request-Id` | ids made here; an incoming one is used only with `.trust_incoming(true)` |
| `Logger::new(Sink::Stdout)` | one JSON line per request: time, method, path, route, status, duration, bytes, request id, peer, worker, and for errors the code, detail and cause | query strings left out (`.include_query(true)`); written by a background thread, never on the worker |
| `Cors::new()` | answers preflights and adds `Access-Control-Allow-*` for the origins named; on the outermost router or a nested one, before any credentials check (preflights carry none) | no origin allowed until named with `.allow_origin(..)`; methods `GET`, `HEAD`, `POST`; no extra headers |
| `RateLimit::per_ip(name, n, per)` | answers `429` (`GIONG-E1216`, `Retry-After`) to a client past `n` requests per `per`, and tells every client what it has left in the IETF draft's `RateLimit` field; `per_key(.., \|req\| ..)` counts by an API key or user instead of the address | bursts of `n` (`.burst(..)`); one table per name for the whole process, shared by every worker; at most 100,000 keys (`.max_keys(..)`), past which new keys pass uncounted rather than lock anyone out (`GIONG-E1218` on stderr); behind a proxy, count by the header it sets |
| `Compression::new()` | gzip for clients that accept it | level 1, bodies from 1 KiB to 16 MiB; text, JSON, JavaScript, XML (SVG too) and WebAssembly |
| `Timeout::new(d)` | answers `503` (`GIONG-E1209`) when the handler takes longer than `d` | not for routes that stream their request body |
| `Record::new(Sink::Stdout)` | for development: one `exchange` JSON line per answered request with both sides, headers and bodies (up to 64 KiB each, `.max_body(n)`), so that `giong record` can turn real requests into tests | secret headers (`Authorization`, `Cookie`, `Set-Cookie`, `X-Api-Key`, and any named like a secret, such as `X-Session-Token`) and query parameters, form fields (urlencoded and multipart) and JSON keys named like secrets (`password`, `token`, `api_key`, `card`, ...) written as `[redacted]`, more with `.redact_header(..)` and `.redact_field(..)`, fewer with `.keep_field(..)`; add it only when you want recordings, such as when `GIONG_RECORD` is set; in a release build only with the `dev` feature (otherwise `Record::new` panics with `GIONG-E1213`) |
| `Metrics::new(&registry)` | times every request into `http_server_request_duration_seconds` of a `giong::metrics::Registry`, by method, route pattern and status (OpenTelemetry's stable HTTP server metric); serve it with `.get("/metrics", metrics::route(&registry))`, OpenMetrics or the older Prometheus text as the scraper asks | OpenTelemetry's buckets, 5 ms to 10 s (`.buckets(..)`); about 430 instructions per request |
| `Otlp::from_env()` or `Otlp::new(endpoint, service)` (feature `otlp`) | one OpenTelemetry span per request, sent to a collector as OTLP over HTTP (protobuf); W3C `traceparent` and `tracestate` read and continued, `req.trace()` for the ids (see [below](#traces-to-opentelemetry)) | every request recorded; `.sample_ratio(r)` keeps a share of new traces and follows the caller's choice; spans sent every 5 s or 512 at a time, never waited for |
| `Trace::new()` (feature `tracing`) | runs each request in a `tracing` span with OpenTelemetry's field names (`http.request.method`, `url.path`, `http.route`, `http.response.status_code`, `client.address`) plus `request_id` and `worker`, ended by one event; a `5xx` at `ERROR` with its code and cause | instead of `Logger`, or beside it |

`Compression` compresses with giong-flate, Gióng's own deflate in Rust. At
level 1, on bodies of 1.4 to 16 KiB, it takes 12% to 60% less time per body than
miniz_oxide, which it replaced, with output of the same size or smaller (4 bytes
larger in one of ten cases)
([bench/results/web-fast-gzip/giong-flate](../bench/results/web-fast-gzip/giong-flate/README.md)).

With the `fast-gzip` feature, `Compression` gzips bodies of up to 16 KiB at
level 1 (the default) with libdeflate, a C library, in one call. That takes
9% to 53% less time per body than giong-flate, and on repetitive HTML the
output is 14% to 36% smaller (same measurement). Measured as a whole service
against miniz_oxide, before giong-flate replaced it, it was 31% less CPU per
request and 46% more requests per second on one worker (43.5% on four) for an
8 KiB JSON response, with the same answers
([bench/results/web-fast-gzip](../bench/results/web-fast-gzip/README.md)).
Larger bodies and other levels keep giong-flate, which yields between 64 KiB
chunks. The feature needs a C compiler to build, and each worker
keeps one libdeflate compressor and a 16 KiB output buffer.

A log line:

```json
{"ts":"2026-11-13T09:21:04.118302Z","level":"info","event":"request","method":"GET","path":"/users/42","route":"/users/{id}","status":200,"duration_us":84,"bytes":51,"request_id":"3f9a0c1e7d2b4a59000200000000002a","peer":"10.0.0.7:51122","worker":2}
```

A request dropped before its response is ready (the client reset its HTTP/2 stream, or a `Timeout` layered outside the logger gave up) gets a line too, at the drop, with `"event":"request cancelled"`, `"status":null` and the time until then; `Trace` ends its span with a `request cancelled` event.

The log thread batches lines every 10 ms. When it falls behind by more than 1 MiB per worker, lines are dropped and counted in a `log_dropped` line, instead of the workers waiting or memory growing. Once written, a worker's buffer shrinks back to 64 KiB, and a thread's buffer goes when the thread ends. While the process can start no thread (a container at its PID limit), the worker writes each line itself, and then does wait for whoever reads the log; the log thread starts with the first line that can start it. A path or query string longer than 4 KiB is cut, ending `...(+N bytes)`. `giong_web::flush_logs()` waits for what is queued (up to 2 s); dropping an `App` calls it.

## Traces to OpenTelemetry

With the `otlp` feature, `middleware::Otlp` makes one span per request and
sends it to an OpenTelemetry collector (or Jaeger, Tempo, Honeycomb and
others that take OTLP) over HTTP with protobuf, through giong-http's own
client. It reads the standard `OTEL_*` variables:

```rust,ignore
use giong_web::middleware::Otlp;

// OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4318 OTEL_SERVICE_NAME=users
let mut router = Router::new().get("/users/{id}", user);
if let Some(otlp) = Otlp::from_env() {
    router = router.layer(otlp);
}

async fn user(req: Req) -> Result<Response, Error> {
    let trace = req.trace().expect("Otlp runs first");
    // Pass the context on, so the next service's span joins this trace.
    let upstream = client.get("http://orders/list")
        .header("traceparent", trace.traceparent());
    // ...
}
```

The span is named `"GET /users/{id}"` and carries OpenTelemetry's HTTP
attributes (method, route, path without the query, status, protocol
version, client address). A `5xx` marks it as an error with the giong code,
such as `GIONG-E1210`, as `error.type`; a request dropped before its answer
gets `error.type` `cancelled`. A request with a valid `traceparent` becomes
the caller's child; one without starts a new trace.

`Otlp::from_env()` reads `OTEL_EXPORTER_OTLP_(TRACES_)ENDPOINT`, `_HEADERS`
and `_TIMEOUT`, `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`,
`OTEL_TRACES_SAMPLER` and `_ARG`, and the batch settings
`OTEL_BSP_SCHEDULE_DELAY`, `OTEL_BSP_MAX_QUEUE_SIZE` and
`OTEL_BSP_MAX_EXPORT_BATCH_SIZE`. It returns `None` when no endpoint is set,
with `OTEL_SDK_DISABLED=true`, and for the gRPC protocol, which giong-web
does not speak; a variable it cannot use is logged once with `GIONG-E1221`.

Spans are encoded when the request ends and queued on its worker; one task
per worker sends them. A request never waits for the collector: past 2,048
queued spans on a worker, new ones are dropped, and a batch the collector
refuses or cannot take is dropped, not retried, with `GIONG-E1219` on
standard error at most once a minute. `.metrics(&registry)` counts what was
sent, dropped and failed in a `giong::metrics::Registry`.

Cost, from the `bench/instr` web case (instructions per request on
io_uring, the collector unreachable so each batch of 512 fails to connect):
a no-op middleware 9,822 and 3 allocations; `Otlp` with the request not
sampled 10,946 and 5 (the trace context still made for `req.trace()`);
sampled 15,514 and 6.1.

## Streaming

```rust
use giong_web::{Body, Error, Req, Response, Router};

async fn upload(req: Req) -> Result<Response, Error> {
    // Checked by `param`: no `..` or `.` segment, no NUL, not absolute.
    let name: String = req.param("path")?;
    let body = req.body_stream().expect("a streaming route");
    let mut total = 0;
    while let Some(piece) = body.chunk().await? {
        total += piece.len(); // write it under the uploads directory, hash it, ...
    }
    Ok(Response::text(format!("{name}: {total} bytes")))
}

async fn events(_req: Req) -> Result<Response, Error> {
    let (tx, body) = Body::channel();
    drop(giong::spawn(async move {
        for n in 0.. {
            if tx.send(format!("data: {n}\n\n")).await.is_err() {
                break; // the client went away
            }
            giong::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }));
    Ok(Response::new(200).header("Content-Type", "text/event-stream").body(body))
}

let uploads = Router::new().put("/files/{*path}", upload).stream_bodies(10 << 30);
let app = Router::new().get("/events", events).nest("/api", uploads).build(());
```

- `stream_bodies(max)` applies to every route of its router, wherever the router is nested. Other routes still get their body in full, within the server's `max_body_size`.
- Nothing of the body is read until the handler asks, so a handler can refuse an upload (no credentials, no space) before the client sends it. One piece is in flight at a time: a slow handler slows the client down instead of filling memory.
- `?` on a body error answers `413` (`GIONG-E1111`, past `max`) or `400` (`GIONG-E1112` cut short, `GIONG-E1113` malformed). A body announced past `max` gets `413` before the handler runs. `req.json()` on a streaming route is a `500` whose logged cause says to read the stream.
- `Timeout` does not limit a streaming route, whose handler runs while the body arrives; each piece still has the server's `request_timeout`. Work done once the body is in (a database call, an upstream request) needs its own limit: wrap it in `giong::time::timeout` (the `Timeout` docs show how). `Compression` leaves streamed responses alone, and `Logger` writes `"bytes":null` for them.
- A streamed response goes out chunked, each piece as soon as it is sent. `send` fails once the client has gone (noticed at the next write), so the producer stops.

## Forms and uploads

`req.form::<T>()` (feature `serde`) reads what an HTML `<form method="post">` sends (`application/x-www-form-urlencoded`) into a struct:

```rust
use std::time::Duration;
use giong_web::{Error, Req, Response, SetCookie};

#[derive(serde::Deserialize)]
struct Login {
    user: String,
    password: String,
    #[serde(default)]
    remember: bool, // a checkbox: `on` when checked, absent when not
}

async fn login(req: Req) -> Result<Response, Error> {
    let form: Login = req.form()?;
    let session = open_session(&form.user, &form.password)
        .ok_or_else(|| Error::unauthorized("bad_login", "unknown user or wrong password"))?;
    let mut cookie = SetCookie::new("session", session);
    if form.remember {
        cookie = cookie.max_age(Duration::from_secs(30 * 24 * 3600));
    }
    Ok(Response::redirect(303, "/").cookie(cookie))
}
# fn open_session(_: &str, _: &str) -> Option<String> { None }
```

A form of another type is `415` (`GIONG-E1208`), one with broken percent-encoding `400` and one that does not fit the type `422` (both `GIONG-E1207`), each naming the field. As in a query string, a field that is read appears once; for fields that may repeat (checkboxes that share a name), read the form as `Vec<(String, String)>`.

`req.multipart()` reads a `multipart/form-data` body one part at a time, and each part's data as it arrives. On a route of a router with `stream_bodies(max)`, the upload comes off the connection as the handler reads it; elsewhere, from the body already received (within the server's `max_body_size`).

```rust,no_run
use giong_web::{Error, Req, Response};

async fn upload(req: Req) -> Result<Response, Error> {
    let mut form = req.multipart()?;
    let mut bytes = 0;
    while let Some(mut field) = form.next_field().await? {
        if field.file_name().is_some() {
            while let Some(chunk) = field.chunk().await? {
                bytes += chunk.len(); // write it to storage
            }
        } else {
            let _value = field.text().await?;
        }
    }
    Ok(Response::text(format!("{bytes} bytes")))
}
```

`field.file_name()` is only the last component of what the client sent (after its last `/` or `\`; empty for `.` and `..`). Limits (`MultipartLimits`, through `req.multipart_with(..)`): 1,000 parts, 1 MiB for a field that is not a file, 8 KiB of header fields per part, files bounded by the route's limit. A malformed form is answered `400` with `GIONG-E1214`, one past a limit `413` with `GIONG-E1215`, one that is not a form `415` with `GIONG-E1208`. A part left unread is skipped by the next `next_field()`.

## Files

```rust,no_run
use giong_web::files::Dir;
use giong_web::Router;

let site = Dir::new("dist").fallback("index.html").route();
let app = Router::new()
    // Their names have a hash of their content in them.
    .get("/assets/{*path}", Dir::new("dist/assets").cache_control("public, max-age=31536000, immutable").route())
    // A single-page application: every other page address gets index.html.
    .get("/", site.clone())
    .get("/{*path}", site)
    .build(());
```

`Dir` serves a directory: `ETag` and `Last-Modified` with `304`, `If-Match` and `If-Unmodified-Since` with `412`, `Range` with `206` and `416` and `If-Range`, so that downloads go on where they broke off and videos can be sought in, and `Content-Type` by extension with `nosniff`. Unless `cache_control` says otherwise, a browser keeps its copy and asks each time whether it still holds. Files go from the page cache to the socket; under the `Compression` middleware, text of up to 1 MiB is read and compressed for each request that accepts gzip. Several ranges in one request get the whole file, and `file.js.gz` beside `file.js` is not looked for.

Nothing outside the directory is sent: `..`, absolute paths and symbolic links are refused by `giong::fs::Root` during the open. Names that start with a `.` (`.env`, `.git`) are a `404`, except `/.well-known`, and a directory without an `index.html` is not listed.

A handler that decides who gets a file answers with `dir.send(&req, path).await`, for a path from the request, or `files::send(&req, path).await`, for one the program chose; add headers such as `Content-Disposition` to what they return.

## Redirects and cookies

`Response::redirect(303, "/orders/7")` answers a form so that reloading the page does not send it again; `302` and `307` redirect for now, `301` and `308` for good. What no URL can hold is percent-encoded, so a location from the request cannot start a header of its own. It can still name another site: take a `?next=` only when it starts with one `/`.

`req.cookie("session")` reads a cookie. `Response::cookie(SetCookie::new("session", id))` sets one, and unless told otherwise it is `HttpOnly`, `Secure`, `SameSite=Lax`, for the whole site and gone when the browser closes; `SetCookie::removal("session")` takes it away. A value a cookie cannot hold is an error (`SetCookie::try_new`, `GIONG-E1119`), and a combination browsers would drop without a word (`SameSite=None` without `Secure`, a `__Host-` name with a `Domain`) panics where it is sent. Cookies are neither signed nor encrypted: put a random session id in one, not data.

## Logins with JSON Web Tokens

With the `jwt` feature, `middleware::Jwt` checks the bearer token of every request to the routes it is layered on, and the handler reads the token's claims with `req.claims::<T>()` and `req.subject()`:

```rust,ignore
use giong_web::jwt::JwtKeys;
use giong_web::middleware::Jwt;
use giong_web::{Error, Req, Response, Router};

#[derive(serde::Deserialize)]
struct Claims {
    sub: String,
    scope: String,
}

async fn orders(req: Req) -> Result<Response, Error> {
    let claims: Claims = req.claims()?;
    Ok(Response::text(format!("orders of {} ({})", claims.sub, claims.scope)))
}

let keys = JwtKeys::new().jwks(&jwks_json)?; // the issuer's JWK Set, or .rsa_pem(..), .ec_pem(..), .ed25519_pem(..), .hmac(..)
let api = Router::new()
    .get("/orders", orders)
    .layer(Jwt::new(keys).issuer("https://auth.example.com/").audience("orders-api"));
```

The key decides the algorithm, never the token: `EdDSA`, `ES256`, `ES384`, `RS256`/`384`/`512`, `PS256`/`384`/`512` and `HS256`/`384`/`512` are checked with ring (`ES384` with giong-tls's own P-384: on x86-64 with BMI2 and ADX, a token is checked 1.24 to 1.35 times as fast as by jsonwebtoken on aws-lc-rs), each only with a key made for it, so `alg: none` and HMAC signed with a public key are refused. A token must be at most 8 KiB, carry an `exp` that has not passed, and match the issuer and audience set; `nbf` and `iat` are checked when present, with 60 s of leeway (`.leeway(..)`). A missing or bad token is answered `401` with `GIONG-E1217`, the check that failed in the detail and `WWW-Authenticate: Bearer`. `.optional()` lets requests without a token through, for routes that serve everyone. A token let in once is remembered on that worker, as a keyed hash, so its next requests skip the signature check (27 to 184 µs, depending on the algorithm) and no other: a request then costs 1.1 to 1.6 µs of verification ([results](../bench/results/web-jwt-remembered/README.md)). HMAC tokens are not remembered. Keys that cannot be used (RSA under 2,048 bits, a curve not supported, a private key given as the public one) are refused when added, with `GIONG-E1220`. Fetching a JWK Set from the issuer's URL and refreshing it is not built in yet: fetch it with giong-http's client at startup.

## Testing

```rust
use giong_web::{Error, Req, Request, Response, Router};

async fn get_user(req: Req<()>) -> Result<Response, Error> {
    let id: u64 = req.param("id")?;
    Ok(Response::text(format!("user {id}")))
}

let app = Router::new().get("/users/{id}", get_user).build(());
let req = Request::from_bytes(b"GET /users/abc HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
let resp = giong::block_on(app.handle(req));
assert_eq!(resp.status(), 400);
assert_eq!(giong_web::Error::of(&resp).unwrap().code(), "GIONG-E1205");
```

## Route list

`app.routes()` lists what a built app serves, in the order the routes were added: method, full pattern (with the prefixes it was nested under), parameter names, whether the last one is a catch-all, the body limit of a streaming route, how many middleware run around it and the line that added it. `.to_json()` gives the same as one JSON object, for tools. `RouteList::live()` returns the lists of every app alive on the current worker, which is how giong-mcp's `routes` tool (feature `web`) and the `giong` CLI list a running service's routes without the service handing them over.

```rust
use giong_web::{Error, Req, Response, Router};

async fn user(_req: Req) -> Result<Response, Error> {
    Ok(Response::text("ok"))
}

let app = Router::new().get("/users/{id}", user).build(());
let route = app.routes().iter().next().unwrap();
assert_eq!((route.method(), route.pattern()), ("GET", "/users/{id}"));
assert!(app.routes().to_json().starts_with(r#"{"routes":[{"method":"GET""#));
```

The list is made once, when the router is built; nothing runs while requests are served.

## Performance

Measured with `bench/web.sh` (giong 0.4.0, 13 November 2026): the same handlers on giong-web and on axum 0.8.9 (Tokio 1.54, hyper 1.12), both with serde_json 1.0 (giong-web has used giong-json since; these numbers were not measured again), each server on one core and `wrk` on another of a 4-vCPU virtual machine (Xeon 2.1 GHz, Linux 6.18), 50 connections. `/json` serializes a one-field struct, `/users` a list of 100 users (8 KB), `/users/{id}` reads a path parameter, `/compute?n=25` a typed query and then computes a Fibonacci number. The middleware rows add request ids, gzip at level 1 from 1 KiB and a 10 s timeout: giong-web's own, and tower-http 0.6.11's for axum; `wrk` asks for gzip. Requests per second, median of 5 interleaved rounds of 5 s, with the range; p99 is the median of the rounds' p99s.

| | `/json` | p99 | `/users` | p99 | `/users/{id}` | `/compute` | Pipelined `/json` |
|---|---|---|---|---|---|---|---|
| **giong-web** | **152.5k** (147–187k) | **0.93 ms** | **28.0k** (25–31k) | **3.9 ms** | **140.5k** (124–162k) | 3.7k | **804k** |
| axum | 118.3k (111–141k) | 1.26 ms | 15.2k (14–16k) | 5.3 ms | 107.1k (74–124k) | 3.9k | 18k (see below) |
| giong-http, a bare handler | 160.4k (159–168k) | 0.81 ms | 48.3k (43–51k) | 2.6 ms | | 3.5k | 1.16M |

With middleware:

| | `/json` | p99 | `/users`, gzip | p99 |
|---|---|---|---|---|
| **giong-web** | **126.2k** (124–133k) | **1.04 ms** | **12.0k** (11.2–12.2k) | **7.9 ms** |
| axum + tower-http | 65.8k (59–75k) | 1.91 ms | 5.2k (4.6–5.9k) | 13.6 ms |

- **1.3 times axum on small JSON answers, 1.8 times on the list of users, 1.9 to 2.3 times with middleware.** The routes, the parameters and serde cost giong-web about 5% against giong-http's bare handler on `/json`. giong-http's `/users` is faster because it writes its JSON by hand, without serde or the 200 small strings the handler builds; giong-web and axum run the same handler.
- **`/compute` is the handler's time,** the same for both within noise (giong-web's range 3.66–4.01k, axum's 3.58–4.07k). Its p99 is higher on giong-web (22.9 against 18.5 ms), as it is on giong-http (24.2 ms). Our guess, not measured: a worker runs every ready request before it reads its sockets again, so when each costs 250 µs of CPU, some wait for a whole batch.
- **Pipelined requests** (16 per write): axum's 18k does not show its speed. `axum::serve` leaves Nagle's algorithm on, and 800 requests in flight at 18k a second is 44 ms a batch, the length of a delayed ACK. With `TCP_NODELAY` set on its connections axum answers 133.8k, in a run where giong-http's bare handler answers 1.80M ([2026-12-25](../bench/results/pipelined-nodelay/summary.txt)). giong-http reads a pipeline and answers it as a batch.
- Resident memory after the run: 6.6 MB for giong-web, 5.2 MB for axum.

HTTPS and a database behind the handlers are measured with the [example REST API](../examples/rest-api/README.md#performance). Not measured yet: several cores, and middleware one at a time. Results are in `bench/results/web/`.

## Features

| Feature | Adds |
|---|---|
| `serde` | `req.json::<T>()`, `req.query::<T>()`, `req.form::<T>()` and `json(status, &value)`, through serde and giong-json (strict: a repeated key, nesting past 128 or a float too large is refused) |
| `tls` | `Server::serve_tls`, through giong-http: HTTP/2 or HTTP/1.1, as ALPN picks |
| `websocket` | `giong_web::websocket`, giong-http's WebSocket: a route answers with `websocket::upgrade(req.http(), &config, \|ws\| ...)` (see [its section](../giong-http/README.md#websocket)) |
| `tracing` | `middleware::Trace`, through `tracing` 0.1 |
| `jwt` | `middleware::Jwt`, `giong_web::jwt::JwtKeys`, `req.claims::<T>()` and `req.subject()`: bearer tokens checked with ring and giong-tls's own P-384 (implies `serde`) |
| `otlp` | `middleware::Otlp` and `giong_web::otlp::TraceContext`: OpenTelemetry traces over OTLP/HTTP, through giong-http's client and giong-proto |

Apps are served over HTTP/2 as well as HTTP/1.1, with nothing to change: giong-http turns each HTTP/2 stream into the request a handler already knows (see [its HTTP/2 section](../giong-http/README.md#http2)). Over TLS, ALPN picks the protocol; without TLS, a client that knows the server speaks HTTP/2 (prior knowledge) gets it on the same port.

## Not there yet

Sessions and signed cookies, compressions other than gzip, and static files compressed in advance. The crate has had no independent security audit.

## Tests

`cargo test -p giong-web --all-features`: 10 tests of `Jwt` (tokens signed with all 13 algorithm names pass, keys in PEM, PKCS #1 and a JWK Set; refused: no token, `alg: none`, HMAC with an RSA public key, a token claiming another key's algorithm, expired, not yet valid, issued in the future, another issuer or audience, `crit`, an unknown `kid`, encrypted and malformed tokens, one changed byte, claims that do not fit, a token seen before on routes with another audience or once its key is gone; keys too weak or of the wrong kind; optional logins), 4 tests of `RateLimit` (the `429`, `Retry-After` and both `RateLimit` fields, one count per IPv4 address and per IPv6 /64, keys from a header, requests without a key left alone, two routers and two workers sharing one table) and 4 tests of `Req::multipart` (fields and files from a body received whole, unread parts skipped, every refusal with its status and code, a 5 MB upload on a streaming route past the server's 4 KiB limit) and 36 tests without a socket, most through `App::handle`: text beating parameters beating catch-alls, `HEAD`, `404` with its hint, `405` and `OPTIONS` with `Allow` (the union of every route that matches the path), parameters that do not parse and a parameter the route lacks, `..`, `.`, NUL and `%2F` refused in parameters, query strings, errors from `?`, state and nested routers, the order middleware run in and which routes they see, the router's own `404`, `405` and `OPTIONS` answers passing through a nested router's middleware, a middleware answering by itself and passing values to the handler, closures, the startup panics for bad and duplicate routes; a panicking handler or middleware answered `500` and logged once; request ids (made, trusted only when asked, sent back), log lines and their fields, long paths cut in them, a line for a request dropped before its response, timeouts, CORS preflights allowed and refused and simple requests, on the outermost router and a nested one, every middleware setting that cannot work, gzip and when not to use it, `HEAD` with the headers of `GET`; JSON bodies in and out, `415`, `400` and `422`, escaped strings and the `500` for a `&str` field that cannot borrow, typed queries, a repeated key and a bad escape refused by both query APIs. 4 tests over real TCP with giong-http's client, over HTTP/1.1 and HTTP/2: gzip on the wire for `GET` and `HEAD`, CORS, `405`, 50 requests on one kept-alive connection; a panic that leaves the connection, and the other HTTP/2 streams, alone. 5 tests of streamed bodies over real TCP: uploads past the server's body limit on a streaming route, `413` with its code for one past the route's limit, a slow upload that the timeout leaves alone, `req.json()` on a streaming route, a streamed response that passes through every middleware untouched. 8 tests of the route list: order, nested prefixes and parameters, catch-alls, streaming limits and middleware counts, the JSON form, the apps alive on a thread (another thread's and dropped ones left out, 10,000 built and dropped apps not kept) and on each worker of a runtime. 14 tests of `Record`: both sides with every secret header redacted, secrets in queries, form bodies and JSON bodies (request and response) redacted, also in bodies that are not UTF-8, binary bodies in base64 that decode back, every byte value and non-UTF-8 header values still giving valid JSON, bodies cut at `max_body` and its limit, custom redaction, `404`s and panics recorded without the panic's message, streamed responses and request bodies marked (over real TCP, the handler still reading the body), no line for a request a timeout further out cancelled; 2 more in a release build without `dev`, where `Record::new` refuses with its code. 3 tests of `Trace` with a recording subscriber: the span's fields, the code and cause of errors, and the event for a request dropped before its response. 111 unit tests, among them 30,000 random route sets matched against a slow reference matcher (which works out `Allow` its own way), the rate limiter against a reference model over 60,000 random request times, strict base64url, JWT claims checks and 3,000 random and altered tokens, the table of tokens let in (what it holds, its bound, that it changes no answer), the rate limiter's full table dropping empty buckets then failing open, 4,000 random requests through every middleware with the checks below, bodies around the 64 KiB compression slice, giong codes found down an error's `source()` chain, a cause said once when an error already shows its source, and the log writer giving back memory and the slot of a thread that ended. 21 documentation examples.

Fuzz targets in `fuzz/` (`cargo +nightly fuzz run request`, or `routes`, `gzip`, `multipart`, `jwt`); `jwt` reads its input as a token, then signs a token carrying it, with a shared secret and with a public key, and checks that the token passes, that the same token changed at one byte does not, and that the table of tokens let in changes no answer (2.5 million inputs clean when it was added); `multipart` reads its input as a form whole and in pieces of sizes the input picks and checks that both reads give the same parts or the same kind of error (1.9 million inputs clean when it was added). Of the others: `routes` checks that the route table finds the route a slow reference finds, with the same parameters, or the same `404`, `405` or `OPTIONS` answer; `request` sends any bytes as a request to an app with every middleware and checks that the answer is well formed: a valid status and headers, a problem+json body with a code for every error, gzip only when asked and decoding to what the handler wrote, one log line that is JSON and agrees with the response, and the request id sent back. 5.4 million inputs ran without a failure when the crate was added; CI fuzzes both every night. `trace_context` (feature `otlp`) reads any bytes as a `traceparent`, a `tracestate` and a span's strings, and checks that the trace context follows a valid caller exactly and starts a new trace otherwise, and that the span's protobuf decodes to what went in at the length worked out beforehand: 6.2 million inputs clean when it was added. With the `otlp` feature, 2 tests over real TCP send spans to a collector written in the test and decode them, check context, parents, sampling, a `503`'s `error.type` and the counts, and that a collector that is down costs requests nothing.
