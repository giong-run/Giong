# giong-http

A small, strict HTTP/1.1 and HTTP/2 server, and an HTTP/1.1 and HTTP/2 client, with WebSocket for both, for the [giong](../README.md) runtime.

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
        .shutdown_on_signals(true)
        .shutdown_grace(Duration::from_secs(10))
        .build()?
        .run(|_worker| async {
            // One listener per worker; the kernel spreads connections over the cores.
            let listener = TcpListener::bind("0.0.0.0:8080").expect("bind");
            Server::new().serve(listener, handler).await;
        })
}
```

## What it does

- HTTP/2, over TLS (chosen through ALPN, as browsers do) and over plain TCP with prior knowledge, for the same handlers. See "HTTP/2" below.
- HTTP/1.1 and HTTP/1.0, keep-alive, pipelining. Responses to pipelined requests leave in a single write; if a handler has to wait, the responses before it are sent first.
- A body of 32 KiB or more is not copied: it leaves from where it is, right after its head, in one vectored write over TCP and Unix sockets. Over TLS it is not copied after its head either: rustls takes the head and then the body, and with kernel TLS both go to the kernel in one vectored write.
- Bodies by `Content-Length` or chunked, received in full before the handler is called. `Expect: 100-continue` is supported.
- Or sent from a file: `Body::file(file)` and `Body::file_range(file, offset, len)` send an open `giong::fs::File` with `sendfile`, straight from the page cache, over TCP and over HTTPS with kernel TLS; over HTTPS in the process the file is read and encrypted in 256 KiB pieces, over Unix sockets read and written, and over HTTP/2 read in 64 KiB pieces into DATA frames. One open file (an `Rc<File>`) can serve any number of responses at once.
- Or streamed, both ways. A handler whose `Handler::stream_body` returns a limit is called as soon as the head is in and reads the body piece by piece with `Request::body_stream`; nothing is read until it asks, so it can refuse an upload before the client sends it. `Body::channel()` gives a response body that is written as it is produced (chunked), for downloads, exports and server-sent events. One piece is in flight at a time in each direction, so a slow peer slows the other side down instead of filling memory. See "Streaming" below.
- A `Request` shares the connection's receive buffer instead of copying it, so building a request allocates nothing. A handler may keep the request for as long as it likes.
- Limits on the size of the head (64 KiB) and the body (1 MiB); timeouts for idle connections (60 s), slow requests (30 s, against slowloris) and clients that stop reading (30 s). All of them can be changed on `Server`.
- A cap on open connections, 10,000 per `serve` call (so per worker) unless `Server::max_connections` says otherwise: at the cap the server stops accepting, and new clients wait in the kernel's listen queue until a connection closes.
- Off by default, for a server that faces clients directly: `Server::max_connections_per_ip` caps the connections one client (an IPv4 address, an IPv6 /64) may hold per worker, refusing the rest with `429` (`GIONG-E1124`) without TLS and before the handshake with it, so one client cannot take every place; `Server::first_request_timeout` closes a new connection that has not sent its first request's head within that time, so connections that send nothing hold their places for seconds instead of the 60 s idle timeout. Behind a load balancer every connection comes from the balancer, so leave the per-address cap to it.
- A floor under free memory: while less than `Server::min_free_memory` is left to the process (by default a tenth of its cgroup's memory limit, or of the machine's memory, between 16 and 256 MiB), new connections are refused, with `503` and `Retry-After: 1` (`GIONG-E1121`) without TLS and closed before the handshake with it, and the connections the server holds keep being served. Without it, enough idle connections get the process killed by the kernel's out-of-memory killer, connections and all (0.8.0 was killed at 7,900 idle HTTPS connections in a 96 MiB container, under the default connection cap).
- A cap on the bytes of requests a worker holds while receiving them, shared by all its connections, HTTP/1.1 and HTTP/2: `Server::max_buffered_request_bytes`, by default 64 MiB per worker or, in a container, a quarter of its memory limit divided among the workers if that is less. Without it, a few hundred clients sending large bodies slowly could exhaust a small container's memory (measured with one worker: 130 such clients got a 128 MiB container OOM-killed; with the cap, 450 of them over HTTP/1.1 and HTTP/2 leave it at a 35 MiB peak). Past the cap a request gets `503` with `Retry-After: 1` (`GIONG-E1120`) over HTTP/1.1, `REFUSED_STREAM` over HTTP/2, without its handler being called; the first 4 KiB of each HTTP/1.1 request do not count, so ordinary requests keep being served. Bodies read as a stream do not count. How to size a container: [docs/DEPLOYMENT.md](../docs/DEPLOYMENT.md#sizing-memory).
- Off by default, overload control: `Server::max_queue_delay(d)` makes each worker measure how long work waits for it (how late a short timer runs, or how long it has gone without running out of work, which also covers requests the kernel still holds). When that wait stays above `d` for 100 ms, the worker admits only part of the new requests until it keeps up again (CoDel's target and interval, Breakwater's additive increase and multiplicative decrease). The rest get `503` with `Retry-After: 1` over HTTP/1.1, `REFUSED_STREAM` over HTTP/2 and `H3_REQUEST_REJECTED` over HTTP/3, all safe to retry (`GIONG-E1135`); new connections are refused in the same share, TLS ones before their handshake. Open loop at 150% and 200% of one worker's capacity, `max_queue_delay(20 ms)` answered 79% and 84% of that capacity within 100 ms on io_uring (p99 28 ms), where without it, and axum with tower's `ConcurrencyLimit` and `LoadShed`, answered none in time (the handler computes without awaiting, so a concurrency limit never sees more than one request and refuses nothing). At 80% load on a cloud VM that stalls now and then it refused 2.9% of requests on io_uring and 7.7% on epoll, for a p99 of 17 ms instead of 38 ([results](../bench/results/overload/README.md)). giong-mcp's `sources` shows each worker's wait, the share it admits and its refusals.
- Under the runtime's memory limit (`giong::Builder::memory_limit`, off by default), servers refuse new connections and requests as memory runs out (`503` with `Retry-After: 1`, `REFUSED_STREAM`, `H3_REQUEST_REJECTED`; `GIONG-E0082`), pause HTTP/1.1 connections that hold part of a request, and close the paused connection holding the most, at most every 100 ms in the process (`GIONG-E0083`). Measured in 64 to 256 MiB containers: [bench/results/memory-limit](../bench/results/memory-limit/README.md).
- Handlers that keep a worker busy (heavy computation, long responses) leave the kernel's even spread of connections uneven. Bind each worker's listener with `giong::net::TcpListener::bind_balanced` instead of `bind` and a busy worker hands new connections to a quieter one; `Server::serve` takes either.
- Off by default, for clients that keep their connections: with `Server::spread_connections(true)` a worker that has more to do than the others closes some of its connections after an answer (`Connection: close`, a `GOAWAY` over HTTP/2), so that their clients open new ones, which other workers may accept. Most clients reuse the connection they used last, and after a slow spell of a database that can leave most of the load on one worker for as long as they keep them ([results](../bench/results/spread/README.md)).
- A handler is an `async fn(Request) -> Response`, a closure that returns a future (write its argument's type: `|req: Request| async move { .. }`), or a type of your own that implements `Handler` and borrows from itself while it answers. [`giong-web`](../giong-web/README.md) builds routing, middleware and JSON on it.
- `Server::serve` takes its handler by value. To serve one handler on two listeners (plain HTTP and HTTPS, a public port and an internal one), put it in an `Rc` and give each `serve` a clone: `Handler` is implemented for `Rc<H>`, and streaming routes keep streaming. Do not wrap it in a closure instead: a closure never streams, so every route that reads its body as it arrives would get it whole, or a `413`.
- **When a handler is dropped.** A handler's future can be dropped at any `.await`, so work that must finish once started (a charge, then its record) belongs in a task of its own (`giong::spawn`), not after an `.await` in the handler. It is dropped when the client resets its HTTP/2 stream (`RST_STREAM`, which giong-http's own client sends when its timeout runs out), when a timeout around it runs out (giong-web's `Timeout`), and at the end of the grace period of a shutdown. It is *not* dropped when the client closes the connection, over HTTP/1.1 or HTTP/2: the handler runs to its end and the answer is thrown away, so a slow query for a client that has gone still runs. A body from `Body::channel()` learns that the client has gone at its next `send`.
- `Request::from_bytes` makes a request from its bytes and `Response::headers`, `get_header` and `body_bytes` read an answer back, so handlers are tested without a socket.
- `Request::peer_addr` gives the client's address (`None` over a Unix socket).
- Graceful shutdown: a request in progress is answered with `Connection: close`, an idle connection is closed at once.
- HTTPS through the `tls` feature (see below).
- Serving over a Unix socket with `Server::serve_unix`, the usual setup behind a reverse proxy on the same machine.
- Redirects and cookies: `Response::redirect(303, "/orders/7")` percent-encodes what no URL can hold; `Response::cookie(SetCookie::new(name, value))` sets a cookie that is `HttpOnly`, `Secure` and `SameSite=Lax` unless told otherwise, and `Request::cookie(name)` reads one.
- `Date` and `Content-Length` are added for you. A header value with control characters is refused (against response splitting): `Response::header` panics, and `Response::try_header` (with `Response::try_new` for the status) returns an error instead, for values that come from the request.

## Streaming

```rust
use giong_http::{Body, Handler, Request, Response};

struct Files;

impl Handler for Files {
    // Uploads to /upload are read as they arrive, up to 10 GiB.
    fn stream_body(&self, req: &Request) -> Option<u64> {
        (req.path() == "/upload").then_some(10 << 30)
    }

    async fn call(&self, req: Request) -> Response {
        if let Some(body) = req.body_stream() {
            let mut total = 0;
            loop {
                match body.chunk().await {
                    Ok(Some(piece)) => total += piece.len(), // write it somewhere
                    Ok(None) => return Response::text(format!("{total} bytes")),
                    Err(e) => return Response::new(400).body(e.to_string()),
                }
            }
        }
        // Anything else: a body sent as it is produced.
        let (tx, body) = Body::channel();
        drop(giong::spawn(async move {
            for n in 0..1000 {
                if tx.send(format!("line {n}\n")).await.is_err() {
                    return; // the client went away
                }
            }
        }));
        Response::new(200).header("Content-Type", "text/plain").body(body)
    }
}
```

- A streamed request body has the limit `stream_body` returns instead of `max_body_size`. Announced longer: `413` before the handler runs. Chunked and growing past it: `GIONG-E1111` from `chunk`. Cut short, a piece slower than `request_timeout` (the whole body has no deadline), or, with `Server::min_body_rate` on, a body slower on average than that rate once its grace period is over (the slow-POST form of slowloris; off by default): `GIONG-E1112`. Broken chunked framing: `GIONG-E1113`.
- A handler that returns before the end of the body has its response sent, then the connection closes (whatever the client still sends is read and dropped for a moment, so it gets the response instead of a reset).
- A streamed response goes out with `Transfer-Encoding: chunked`; an HTTP/1.0 client gets it without a length and the connection closes after it. The head is sent when the handler returns, each piece as soon as it is sent, and pieces of 32 KiB or more are written without a copy.
- One event for many clients: render it once into an `Arc<[u8]>` and give each stream a clone with `BodySender::send_shared`. The bytes stay in that one allocation until each connection writes them, so an event that waits for thousands of subscribers is in memory once. Over plain HTTP/1.1 a piece of 4 KiB or more is written from there without a copy; HTTP/2, HTTP/3 and TLS copy or encrypt what they are sending at the moment.
- The server waits for the producer without a time limit (an event stream can be quiet for long); each write has `write_timeout`. `send` fails with `GIONG-E1114` once the client is gone, which is noticed at the next write, or when the response has no body (`HEAD`, 204, 304). `BodySender::abort` ends the body without its last chunk, so the client can tell it is incomplete.

## Strict parsing

Any request that a proxy in front could read differently is answered with `400`, because that difference is exactly how request smuggling works:

- two different `Content-Length` headers, or `Content-Length` together with `Transfer-Encoding`
- whitespace before the colon, folded header lines, line endings that are a bare LF
- control characters in a header name or value, a missing or repeated `Host` in HTTP/1.1
- a trailer line after a chunked body that would not pass as a header line
- a target that is a whole URL (`GET http://host/path`, which servers must accept) unless it is `http` or `https`, has no user name or password, and names the host the `Host` header names (compared without regard to case, ports included): a handler reads `Host`, and a proxy that routes on the URL must not see another host. So `Host` names the host of every request, as `:authority` does over HTTP/2. `*` is accepted only with `OPTIONS`, and `host:port` only with `CONNECT`.

Other status codes: `408` the request was too slow, `413` the body is too large, `417` an unknown `Expect`, `431` the head is too large, `501` a transfer-encoding other than chunked, `505` not HTTP/1.x.

## HTTPS

Turn on the `tls` feature to get `Server::serve_tls`, which uses the [`giong-tls`](../giong-tls/README.md) crate (rustls, TLS 1.2 and 1.3):

```toml
giong-http = { version = "1.6.46", features = ["tls"] }
giong-tls = "1.6.46"
```

```rust,no_run
use giong::net::TcpListener;
use giong_http::{Request, Response, Server};

async fn handler(_req: Request) -> Response {
    Response::text("hello over TLS")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let acceptor = giong_tls::TlsAcceptor::with_certificates(&giong_tls::Certificates::from_pem(
        &std::fs::read("cert.pem")?,
        &std::fs::read("key.pem")?,
    )?)?;
    giong::Builder::new().build()?.run(move |_worker| {
        let acceptor = acceptor.clone();
        async move {
            let listener = TcpListener::bind("0.0.0.0:8443").expect("bind");
            Server::new().serve_tls(listener, acceptor, handler).await;
        }
    })?;
    Ok(())
}
```

Handlers, limits, timeouts and graceful shutdown are the same as for plain HTTP. Each handshake runs in its connection's own task, so a slow client does not hold up accepting new connections; a client that does not speak TLS (a port scan, plain HTTP sent to the wrong port) is closed when the handshake timeout expires. When it closes a connection the server sends `close_notify`, so the client can tell a complete response from a connection that was cut.

### Certificates that renew themselves

With the `acme` feature (off by default) the server gets its certificates from Let's Encrypt, or any authority that speaks ACME (RFC 8555), and renews them without a restart. There is no certbot, no cron job and no port 80.

```toml
giong-http = { version = "1.6.46", features = ["acme"] }
giong-tls = "1.6.46"
```

```rust,no_run
use giong::net::TcpListener;
use giong_http::acme::{Acme, LETS_ENCRYPT};
use giong_http::{Request, Response, Server};

fn main() -> std::io::Result<()> {
    let runtime = giong::Builder::new().shutdown_on_signals(true).build()?;
    let renewer = Acme::new(LETS_ENCRYPT, "/var/lib/my-service/acme")
        .certificate(&["example.com", "www.example.com"])
        .agree_to_terms()
        .start(&runtime.handle())?;
    let acceptor = giong_tls::TlsAcceptor::with_certificates(renewer.certificates())?;
    runtime.run(move |_worker| {
        let acceptor = acceptor.clone();
        async move {
            let listener = TcpListener::bind("0.0.0.0:443").expect("bind");
            let hello = |_: Request| async { Response::text("hello") };
            Server::new().serve_tls(listener, acceptor, hello).await;
        }
    })
}
```

- **Checks**: the authority connects to each name on port 443 (TLS-ALPN-01, RFC 8737), and the acceptor answers beside ordinary clients. So port 443 must reach the server as raw TCP: a CDN or load balancer that ends TLS in front of it answers in its place, and the check fails.
- **When it renews**: when the authority says, through ACME Renewal Information (RFC 9773), asked at least twice a day. An authority that has to revoke a certificate can have it replaced early this way. Without advice, with a third of the life left. No setting changes as certificates get shorter.
- **When it fails**: the certificate in use stays in use, and the next attempt comes after 1, 10 and 100 minutes, then daily, or when the authority says. Each failure is one line on stderr with a [code](../docs/errors/README.md) (`GIONG-E2040` to `E2046`), and `Renewer::status` has it with the expiry date and the time of the next attempt.
- **State directory**: the account's key and the certificates with their private keys, in files only their owner can read. Keep it on storage that outlives a container: Let's Encrypt issues five certificates for the same names in a week. Processes that share it order once, and each can answer the check for the others.
- **Before the first certificate** TLS clients are refused (`GIONG-E2044`). `Renewer::ready` waits for it.
- **Keys**: a new ECDSA P-384 key for each certificate, which is what Let's Encrypt asks clients to use.

Try a new configuration with `LETS_ENCRYPT_STAGING` first: its limits are far higher, and no client trusts its certificates. Not supported: wildcard names (they need changes to DNS records), and HTTP/3, whose server takes its certificate once.

`tests/acme.rs` runs it against an authority made for the tests: renewal while clients connect, two processes with one directory, a process killed at each of the first 16 requests of an order (the next start finishes it, and no certificate is issued twice), and an authority that is down, refuses, or answers nonsense. `scripts/acme-pebble.sh` runs it against [Pebble](https://github.com/letsencrypt/pebble), Let's Encrypt's test authority.

### Kernel TLS and other transports

To have the kernel encrypt and decrypt the records once rustls has done the handshake (kernel TLS, Linux with the `tls` module), build the acceptor with `.ktls(giong_tls::Ktls::Auto)?`; nothing else changes. When it pays off and when it does not is in [giong-tls's README](../giong-tls/README.md#kernel-tls).

To serve over another kind of connection (a different TLS layer, a fake connection in a test), implement the `Transport` trait and call `Server::serve_connection`.

## HTTP/2

The server speaks HTTP/2 ([RFC 9113](https://www.rfc-editor.org/rfc/rfc9113)) with the handlers it already has. Over TLS, `serve_tls` offers `h2` and `http/1.1` through ALPN and each client picks: browsers, curl and gRPC clients pick `h2`. Without TLS, a connection that opens with the HTTP/2 preface is served over HTTP/2 ("prior knowledge", the way gRPC clients and proxies such as Envoy talk to backends), and any other over HTTP/1.1, so one port serves both. `Server::http2(false)` turns HTTP/2 off; `Server::http2_prior_knowledge(false)` keeps it to TLS connections that choose it, so that a plain port behind an HTTP/1.1 proxy speaks only HTTP/1.1.

```sh
cargo run --release -p giong-http --features tls --example h2
curl -k --http2 https://localhost:8443/
curl --http2-prior-knowledge http://localhost:8080/bytes?n=100000 -o /dev/null
```

What a handler sees:

- Each stream is a `Request` like any other, and `Request::version()` is `Version::Http2`. `:authority` becomes the `Host` header (a `Host` that differs from it is refused), and the `cookie` fields a client sends apart are joined into one. A [`giong-web`](../giong-web/README.md) app serves HTTP/2 without a change.
- Streams are served at once and answered as their handlers finish; a slow handler holds up no other stream. Each handler runs in its connection's task, like an HTTP/1.1 one, on the same core. A handler that panics has its stream answered with `500`; the other streams and the connection go on (over HTTP/1.1, the `500` is followed by the end of the connection).
- The response is written as HEADERS and DATA frames. Its headers are sent in lowercase, without those HTTP/2 forbids (`Connection`, `Keep-Alive`, `Transfer-Encoding`, `Upgrade`); a streamed body (`Body::channel`) goes out as DATA frames instead of chunks.
- A stream the client resets (`RST_STREAM`) drops its handler at once, as a dropped future: whatever it was waiting on is cancelled. A handler that answers before the request body has all arrived has its response sent, then the rest of the body is refused with `RST_STREAM(NO_ERROR)`; the connection stays open.
- Streamed request bodies (`Handler::stream_body`), `Expect: 100-continue` and trailers (`BodyStream::trailers`, `BodySender::send_trailers`) work as over HTTP/1.1, and a handler can read the request body while it writes the response's (full duplex). Graceful shutdown sends a GOAWAY, and the streams in progress finish within the grace period.
- Not done: server push, and priorities (the server says so with `SETTINGS_NO_RFC7540_PRIORITIES` and serves streams in turn). Extended CONNECT (WebSocket over HTTP/2, RFC 8441) is not supported yet; WebSocket runs over HTTP/1.1 (see [WebSocket](#websocket)).

### Limits

Every resource a client can make the server hold is bounded. A client that goes past a limit loses its stream or its connection; a connection ends with a GOAWAY whose debug data starts with a `GIONG-E` code, which has a page in [docs/errors](../docs/errors/README.md).

| Attack | What the server does | Code |
|---|---|---|
| Many streams at once | Beyond `max_concurrent_streams` (default 100), new streams are refused with `REFUSED_STREAM`. | |
| Rapid reset ([CVE-2023-44487](https://nvd.nist.gov/vuln/detail/CVE-2023-44487)): open streams and reset them at once | Streams reset by the client or refused draw on a budget that refills over time (`max_stream_resets` a second and twice that at once; by default `max_concurrent_streams` a second, at least 50). Overdrawn: GOAWAY `ENHANCE_YOUR_CALM`. A listener only your own proxies reach, which end streams by cancelling them (Envoy does to an external processor), sets `max_stream_resets` above their request rate. A handler stops at its stream's reset, so the work a reset leaves behind is nothing. | `GIONG-E1116` |
| Floods of frames that do no work (CVE-2019-9512, 9515, 9518): PING, SETTINGS, PRIORITY, empty DATA or CONTINUATION, WINDOW_UPDATE with nothing to send (beyond ten for each DATA frame sent, which pay for those of a client that reads its answers), frames for closed streams | A budget of 1,000 such frames, refilled at 500 a second. Overdrawn: GOAWAY `ENHANCE_YOUR_CALM`. | `GIONG-E1117` |
| CONTINUATION flood ([VU#421644](https://kb.cert.org/vuls/id/421644)): a header block that never ends | A header block may not be larger than `max_head_size` (at least 16 KiB), and no other frame may come between its pieces. | `GIONG-E1118` |
| HPACK bomb: a small block that decodes into a huge header list | The decoded list counts against `max_head_size`; past it, that stream is answered with `431`. The dynamic table is the 4 KiB the protocol starts with. | |
| Large bodies on many streams | The bodies one connection holds share a budget: the larger of `max_body_size` and 1 MiB. Each stream starts with a window of 256 KiB, so that an ordinary body arrives without a round trip for more, and the connection's window of 1 MiB bounds them all: it comes back only while the bodies held stay within the budget. If bodies side by side use it up and none of them ends, new settings take the first windows back (`SETTINGS_INITIAL_WINDOW_SIZE` 0), and each stream then gets a window only as the budget allows; the oldest stream still receiving always gets more, so bodies arrive in turn instead of at once, and a body its handler reads as a stream always keeps a small window of its own (5,242 bytes by default). The first windows come back a second later, once every body has arrived. A connection holds at most the budget and one body more: measured with 100 streams on each of 20 connections that send all the windows allow and end no body, 2.17 MiB per connection (axum 0.8, same client: 102 MiB). | |
| Large bodies on many connections | The bodies received in full before their handler runs, on every connection of a worker, share the worker's `max_buffered_request_bytes` (see above). A stream whose announced length does not fit, or whose next DATA frame would not, is refused with `REFUSED_STREAM` before its handler runs, which clients retry; that refusal does not count against the client's reset budget. | `GIONG-E1120` |
| Large responses a client does not take: a zero window and many streams to an endpoint with a large answer | Handlers run while the response bytes the connection holds, answered and not sent yet, are within the same budget. Past it the connection's other handlers wait, those already running included, until the client takes enough or the stream it does not take is reset after `write_timeout`; so a connection holds at most the budget and the answer that went past it. A `&'static` body costs nothing, and a file only the 64 KiB piece of it being sent. Measured with 100 streams asking for 1 MiB on each of 5 connections with a zero window: 1.1 MiB per connection (100.4 MiB before this limit). | |
| A client that does not read ([CVE-2019-9517](https://nvd.nist.gov/vuln/detail/CVE-2019-9517)) | With 256 KiB of output waiting (answers to PING and SETTINGS included), the server stops reading the connection. A stream that the client's flow control keeps from sending for longer than `write_timeout` is reset with `CANCEL`. | |
| Protocol errors | The connection ends with GOAWAY and the error RFC 9113 calls for; a malformed request ends its stream only. | `GIONG-E1115` |

Timeouts are the same as for HTTP/1.1: `request_timeout` for a request's head and body, `write_timeout` for each write, `idle_timeout` while no stream is open (then a GOAWAY).

### Checked

- [h2spec](https://github.com/summerwind/h2spec) passes all 147 cases over TLS in strict mode; CI runs it on every change before it merges, over TLS and on the plain port.
- Two fuzz targets run every night: `hpack` decodes header blocks, encodes them again and compares, and does the same for Huffman codes; `h2` plays whole connections from a client that mostly follows the protocol and checks every frame the server writes against RFC 9113 and the client's flow control. The same checks run in `cargo test` on 100,000 header blocks and 3,000 connections.
- 22 end-to-end tests on real sockets, with a client that writes its frames by hand: requests with and without bodies, trailers, `100 Continue`, streamed bodies both ways, file bodies (and a file shorter than announced, which resets its stream), the client's flow control, the body budget (also before the client acknowledges the settings, and the worker's budget shared with other connections), the response budget, a handler that panics, a reset that drops its handler, every limit in the table, a client's WINDOW_UPDATEs for data already sent, idle connections, graceful shutdown, HTTP/1.1 and HTTP/2 on one port. 22 unit tests of frames, HPACK (every example in RFC 7541), requests, and the memory a connection keeps for its streams.

### Performance

Measured with `bench/h2.sh` (giong 0.5.0, 14 November 2026) against axum 0.8 on hyper's HTTP/2 (through `axum-server` for HTTPS). Both use rustls with the `ring` provider and set `TCP_NODELAY`. The server has one core of a 4-vCPU virtual machine (Xeon 2.3 GHz, Linux 6.18) and h2load (nghttp2) the other three. `json` is a 27-byte answer and `users` an 8.5 KiB one, each over 48 connections with 10 streams at once; `json-mux` is the 27-byte answer over 3 connections with 100 streams each, the way a browser loads a page. Medians of 5 rounds of 5 s, with the range in brackets; requests per second:

| Server | `json` | `users` | `json-mux` |
|---|---|---|---|
| **giong-http**, HTTPS | **501.9k** (450–518k) | **58.0k** (52–69k) | **720.1k** (706–802k) |
| axum, HTTPS | 131.0k (126–137k) | 23.3k (22–26k) | 184.5k (149–190k) |
| **giong-http**, prior knowledge | **557.3k** (533–580k) | **69.9k** (62–74k) | **696.5k** (618–740k) |
| axum, prior knowledge | 138.9k (126–146k) | 23.0k (22–26k) | 158.0k (152–171k) |

- **3.8 to 4.4 times axum's requests per second on small answers, 2.5 to 3.0 times on 8.5 KiB ones.** Part of that is the handler: giong-http's is bare and writes its JSON by hand, axum's is routed and serializes with serde. Over HTTP/1.1 that difference is worth about 1.7 times on `users` and 5% on `json` (giong-http against [giong-web](../giong-web/README.md#performance), which runs axum's handlers). The server's core is the limit in every case (97–100% busy), and no request failed. h2load's mean time per request follows: 0.83 ms against 3.63 ms for `json` over HTTPS, 8.1 against 20.5 ms for `users`.
- Our reading, not profiled: with 10 or 100 streams in flight on a connection, one read brings many requests and one write takes many answers, much as pipelining does over HTTP/1.1, and giong-http turns that batching into requests served as it does for pipelined ones ([giong-web's benchmark](../giong-web/README.md#performance)).
- Not measured yet: several cores, a load generator on another machine, request bodies.

Memory per connection, measured with `bench/hold` over HTTP/2 with prior knowledge: 5,000 connections on one worker thread, the server's resident memory before and after, divided by 5,000. KiB, the same in all rounds within 0.2% (giong-http's row measured again in 1.5.2 with `PARTS=memory MEM_SERVERS=giong-http bench/h2.sh 3`, `bench/results/h2-idle-memory/`):

| Server | Idle (one request answered) | One request in progress | Each further request in progress |
|---|---|---|---|
| **giong-http** | **2.7** | **4.1** | **1.5** |
| axum | 23.8 | 23.0 | 2.0 |

(Measured before idle HTTP/2 connections parked: a second after its last stream, one now ends its task and keeps about 350 bytes, 1.8 KiB over TLS; `bench/results/h2-park/`.) An idle connection gives its buffers back, so what it keeps until then is its task, its HPACK tables and its state. An HTTP/2 connection goes on in a task of its own once its preface arrives (or TLS picks `h2`), so it does not also keep the task that read its first bytes, which is as large as an HTTP/1.1 connection's: 2.5 KiB of heap per idle HTTP/2 connection, 6.2 KiB over TLS, and 1.2 KiB per idle HTTP/1.1 one (`bench/instr`'s `idle-h2`, `idle-h2-tls` and `idle-http1`). Results are in `bench/results/h2/`.

## Live connections on deploy

With the `unstable-handoff` feature (Linux, off by default), `Server::handoff_path` hands the
server's idle HTTP/1.1 connections, plain and TLS 1.3, to the next process of the service when
it shuts down: the socket and, for TLS, about 100 bytes of record state. Keep-alive clients
neither connect again nor repeat a TLS handshake. The new process spreads the connections
evenly over its workers. The listening socket is shared the usual way
(systemd socket activation or a supervisor), and the receiver must run as the same user from
the same executable, or the one `Server::handoff_allow_exe` names. On a rolling deploy with
1,000 keep-alive clients at 4,000 requests/s, a new process every 4 s: 0 failed requests and 0
new connections, against 3,100-5,000 failed requests and 4,400-6,100 new connections when only
the listening socket is passed on. Design, threat model and limits:
[docs/design/connection-handoff.md](../docs/design/connection-handoff.md); raw data in
`bench/results/handoff/`.

```rust,ignore
// `listener` from giong::net::activated_sockets(); errors GIONG-E0055 to E0058.
Server::new()
    .handoff_path("/run/app/handoff.sock")
    .serve(listener, handler)
    .await;
```

## A worker held up by one handler

A connection stays on the worker that accepted it, so a handler that computes or blocks for
long (it should not: `giong::spawn_compute` and `giong::spawn_blocking` are for that) holds up
every other connection of its worker, while other workers may have nothing to do. With the
`rescue` feature (Linux, off by default) and `Server::rescue_after`, a worker that ran out of
work answers the HTTP/1.1 requests waiting on the connections of a worker held up in one task,
with its own copy of the handler, and gives each connection back. Nothing of a connection moves
between threads, and responses keep the order of their requests.

```toml
giong-http = { version = "1.6.46", features = ["rescue"] }
```

```rust,ignore
// Each worker looks at the others every millisecond while requests arrive.
Server::new()
    .rescue_after(Duration::from_millis(1))
    .serve(listener, handler)
    .await;
```

Measured on `bench/giong-http` on a 4-vCPU cloud VM, open loop, 5 rounds (method, raw data and
the limits: `bench/results/rescue/`); p99 of the short requests:

| One request in 1,000 computes for 40 ms | off | `rescue_after` 1 ms | 250 µs | axum (Tokio) |
|---|---|---|---|---|
| 3 workers, 12,000 requests/s | 33.1 ms | **1.10 ms** | **0.58 ms** | 30.6 ms |
| 2 workers, 8,000 requests/s | 31.0 ms | 15.2 ms | 17.0 ms | 31.7 ms |

- It costs something while it is on: requests are received with a system call each, so a
  saturated server answers 0.839 and 0.861 times the requests per second on io_uring with one
  and two workers (0.985 and 0.965 on epoll), and at 8,000 requests/s a request takes 6 µs more
  CPU with a look every millisecond. Not set, it measures level with a server without it; without the feature, none
  of it is compiled.
- Handlers of about a millisecond that add up (1 in 20) gain only from a look finer than they
  are: nothing at 1 ms, a p99 28 to 36% lower at 250 µs. On that load axum's p99 is 0.80 ms
  against giong's 1.24 without `rescue_after`; a look every 250 µs brings giong about level
  (0.78 to 0.90 ms).
- Another worker answers a request that has arrived in full between two requests of its
  connection. A request still arriving, a body read as a stream, `Expect: 100-continue`, an
  upgrade and HTTP/2 stay with the connection's own worker, as do the request that worker is in
  and those behind it on the same connection. HTTPS, HTTP/3 and Unix sockets are served as
  before, and connections are not handed over on deploy while it is on. Idle connections
  park as they do without it, and keep more memory parked: 526 bytes each on io_uring and
  662 on epoll, against 212 and 336.
- With the io_uring driver on Linux 6.0, and on 6.1 before 6.1.7, it stays off: io_uring there
  can lose a wait on a socket that two threads read from (fixed in 6.1.7 and 6.2). The epoll
  driver rescues on those kernels too.

## HTTP/3

The `http3` feature adds HTTP/3 (RFC 9114) on [`giong-quic`](../giong-quic/README.md), for
the same handlers, on Linux and macOS. It needs Rust 1.85, and the default build does not
have it. Its API is stable from 1.6.0 on, as the rest of giong-http is
([docs/STABILITY.md](../docs/STABILITY.md)); `unstable-http3`, its name before, still works.

```toml
giong-http = { version = "1.6.46", features = ["http3", "client"] }
giong-quic = "1.6.46"
```

```rust,ignore
use giong_http::{Request, Response, Server};

async fn handler(req: Request) -> Response {
    Response::text(format!("hello over {}", req.version()))
}

async fn serve() -> std::io::Result<()> {
    let config = giong_quic::ServerConfig::from_pem(
        &std::fs::read("cert.pem")?,
        &std::fs::read("key.pem")?,
    )?
    .alpn(&[b"h3"]);
    let endpoint = giong_quic::Endpoint::server("0.0.0.0:443".parse().unwrap(), config)?;
    Server::new().serve_h3(endpoint, handler).await;
    Ok(())
}
```

- **Browsers find it through `Alt-Svc`.** Have the server that answers over TCP add
  `Response::header("alt-svc", "h3=\":443\"; ma=86400")`, with the UDP port of the
  endpoint.
- **Limits come from the endpoint**: the requests a client may have open at once are its
  `TransportConfig::max_streams`, and an idle connection closes after its
  `TransportConfig::idle_timeout`. On shutdown the client gets `GOAWAY`, requests in flight
  finish, and later ones are refused with `H3_REQUEST_REJECTED` so the client can retry them
  elsewhere.
- **Trailers** travel both ways as over HTTP/2, and so do streamed bodies.
- **The client**: `Client::builder().http3(quic)` uses HTTP/3 for origins that advertise it
  with `Alt-Svc`, and falls back to TCP for five minutes when the QUIC handshake does not
  answer; `http3_prior_knowledge(quic)` speaks it at once. Build `quic` with
  `giong_quic::ClientConfig::with_roots(giong_tls::system_roots()?)?.alpn(&[b"h3"])` to trust
  the machine's certificate authorities. With early data on in `quic`, only GET, HEAD and
  OPTIONS requests without a body go in 0-RTT. Not through a proxy.
- **Checked** with `h3spec` in CI: all 86 cases pass on both QUIC engines (with 0-RTT on,
  `GIONG_EARLY_DATA=1`, which one of them needs). `cargo run --release -p giong-http --features
  http3 --example h3` serves it locally (`curl -k --http3-only https://localhost:8443/`).
- **Measured** between two machines (2026-12-29) on 27-byte answers: 467k requests/s against 307k
  for h3 on quinn with one worker, and 1.51M against 816k with four, where giong has an endpoint
  per worker and quinn one endpoint on a four-thread Tokio runtime (one per core was not
  measured). On 8 KB answers 172k against 131k with one worker, and 351k, the most the interface
  takes, against 262k with four.
  What giong-quic loses to quinn is beside it, in
  [docs/BENCHMARKS.md](../docs/BENCHMARKS.md#quic).

## WebSocket

The `websocket` feature adds WebSocket (RFC 6455) to the server and, with `client`, to the client, with permessage-deflate (RFC 7692) on [`giong-flate`](../giong-flate/README.md): no third-party crate.

```toml
giong-http = { version = "1.6.46", features = ["websocket"] }
```

```rust,ignore
use giong_http::websocket::{self, Config};

async fn handler(req: Request) -> Response {
    match req.path() {
        "/echo" => websocket::upgrade(&req, &Config::new(), |ws| async move {
            while let Ok(Some(msg)) = ws.recv().await {
                if ws.send(msg).await.is_err() {
                    break;
                }
            }
        }),
        _ => Response::new(404),
    }
}
```

- `upgrade` checks the handshake (`400`, `426` or `403` with `GIONG-E1125` when it is not one) and answers `101`; the connection then runs `on_open` in a task of its own, and keeps its place under `max_connections`. `is_upgrade(&req)` tells upgrade requests from plain ones on the same path.
- Without being asked, giong answers pings, pings a peer quiet for half of `idle_timeout` (120 s) and closes it after all of it (`GIONG-E1131`), echoes the peer's close, fails a connection that breaks the protocol with the right close code (1002, 1007, 1009, with `GIONG-E1126` to `E1128`), and sends `1001` when the runtime shuts down. A handler that panics closes its connection with `1011`.
- Browsers: by default only pages of the same host may open a WebSocket (cross-site WebSocket hijacking); `Config::allow_origin` lists others, `any_origin` allows all.
- Limits: messages up to `max_message_size` (1 MiB; checked at each frame's head, after decompression too), and `max_queued_bytes` (1 MiB) waiting for a slow peer, past which `queue` refuses (`GIONG-E1133`).
- Broadcast: `Frame::text(...)` encodes a message once, and `ws.queue(&frame)` on each connection sends those same bytes (a reference count each, no copy; frames from 16 KiB go out with zero-copy sends). `queue` never waits.
- Batching: when a client sends several messages at once, the answers to all of them leave in one write.
- Compression: `Compression::Off` (default), `Shared` (no window kept between messages, one compressor per worker, nothing per connection) or `Dedicated` (each side keeps its window: the best ratio, about 330 KiB per connection). Clients that ask for a smaller server window (`server_max_window_bits`) get it.
- Client: `client.websocket("wss://host/path").config(...).connect().await` over plain TCP or TLS, with the same `WebSocket` type; refusals are `GIONG-E1134` with the server's status.
- In giong-web, the `websocket` feature re-exports this module; a route answers with `websocket::upgrade(req.http(), ...)`.
- Not yet: WebSocket over HTTP/2 (RFC 8441) and HTTP/3 (RFC 9220).

### Checked

- [Autobahn TestSuite](https://github.com/crossbario/autobahn-testsuite): every case passes, server and client, with compression `Dedicated` and `Shared` (517 cases each: 514 OK, 3 informational) and `Off` (301 cases, sections 12 and 13 being compression). `giong-http/autobahn/run.sh [mode]` and `run-client.sh [mode]` run it in Docker.
- A fuzz target for the frame parser (`fuzz/fuzz_targets/websocket.rs`), and 3,000 random frame streams in the tests, fed whole and in random pieces, compressed and not.

### Performance

Against Bun (uWebSockets underneath), fastwebsockets (on hyper), tokio-tungstenite and Go's gorilla/websocket. All are driven by the same load generator, each server on one pinned core (giong with one worker, Tokio current-thread, `GOMAXPROCS=1`), on a 4-vCPU cloud VM; best of 3 rounds. To reproduce: `bench/websocket.sh`; raw data in `bench/results/websocket/`.

| Case | giong | Best other |
|---|---|---|
| Echo, 100 connections × 16 messages of 1 KiB in flight | **883k msg/s** | Bun 731k (fastwebsockets 204k) |
| Echo, 1 connection, 20 B to 16 KiB | 24k to 30k msg/s, p99 59 to 72 µs | within 6% (fastwebsockets, tungstenite, Bun), except Bun at 16 KiB: 10% fewer, p99 117 µs against 72 |
| Echo, 100 connections, 20 B / 1 KiB / 16 KiB | 236k / 171k / 72k msg/s | Bun 258k, fastwebsockets 226k / 102k |
| Broadcast to 10,000 subscribers, one message at a time | **206k deliveries/s**, p99 78 ms | Bun 203k, p99 76 ms |
| Broadcast to 1,000 subscribers, one message at a time | 273k deliveries/s | Bun 328k |
| Broadcast bursts (16 messages in flight) to 1,000 / 10,000 subscribers | 1.93M / 1.30M deliveries/s | Bun 3.46M / 2.52M (fastwebsockets 0.45M / 0.29M) |
| Memory per idle connection (10,000 open) | 1.25 KB | Bun 0.99 KB, fastwebsockets 5.8 KB, gorilla 19.6 KB, tungstenite 133 KB (its default 128 KiB read buffer; its docs suggest about 4 KiB for many connections, not measured) |

Losses, as measured:
- Burst broadcast runs at about half of Bun's rate. Each subscriber that has frames waiting costs giong a writer task and a write submitted to the driver. Bun writes to each socket straight from the publishing call.
- With 100 busy connections and one message each in flight, fastwebsockets is ahead by 1.3x to 1.4x. A `send` that is not batched waits for its write: one turn of the event loop.
- An idle connection costs about 260 bytes more than Bun's. Most of that is the handler's own task, which giong-http cannot park the way it parks idle HTTP connections, because the handler owns it.

## Client

The `client` feature adds an HTTP/1.1 and HTTP/2 client, `giong_http::client` (HTTPS included, through giong-tls):

```toml
giong-http = { version = "1.6.46", features = ["client"] }
```

```rust,no_run
use giong_http::client::{Client, Error};

async fn demo() -> Result<(), Error> {
    // One client per worker; clones share its connections.
    let client = Client::new();
    let user = client
        .get("https://api.example.com/users/7")
        .header("authorization", "Bearer ...")
        .send()
        .await?
        .error_for_status()?;
    println!("{}", user.text()?);

    let created = client
        .post("https://api.example.com/users")
        .json(r#"{"name":"Ada"}"#)
        .send()
        .await?;
    println!("{}", created.status());
    Ok(())
}
```

- **Connections kept and shared.** A pool for each origin (scheme, host, port), up to 16 connections by default (`ClientBuilder::max_connections_per_host`). Further requests wait in line and are served first come, first served: a connection that comes back goes to the request that has waited longest.
- **Connections that closed are noticed.** An idle connection the server has closed is not used. An idempotent request (`GET`, `HEAD`, `PUT`, `DELETE`, `OPTIONS`) that meets a kept-alive connection closing under it is sent once more on a new one; a `POST` or `PATCH` is not, since the server may have processed it, and the error says so.
- **HTTP/2 when the server picks it.** `https` connections offer `h2` and `http/1.1` through ALPN; a server that picks `h2` gets every request to its origin on one connection, as many at once as it allows (another connection is opened, up to the limit, when it allows no more), and `Response::version()` says which was spoken. `ClientBuilder::http2(false)` sticks to HTTP/1.1; `ClientBuilder::http2_prior_knowledge(true)` speaks HTTP/2 to `http` URLs from the first byte, for servers known to accept it (gRPC backends, giong-http's own). What a server can make the client hold is bounded: 1 MiB of each response body and 4 MiB in all on a connection until the program reads them, header blocks by the head limit. A request the server refused unprocessed (`REFUSED_STREAM`, or left out by a GOAWAY) is sent again whatever its method; a dropped request resets its stream and the connection carries on. The client's side of HTTP/2 is fuzzed every night (`h2_client`).
- **Warm-up and idle checks, when asked.** `Client::preconnect(url)` opens a connection to the origin (DNS, TCP, proxy tunnel, TLS) without sending a request and returns the version it speaks; requests made meanwhile wait for it and share it when ALPN picks `h2`, and open their own when it picks `http/1.1` or the connection fails, so none is sent twice. `Client::ping_idle_http2(url, deadline)` sends a PING on each idle HTTP/2 connection to the origin and waits for the acknowledgements: one that answers counts as used, one that does not within `deadline` and still carries no request is closed at once (`GIONG-E1103`), so a connection that died silently is found before a request waits on it. The client never pings on its own.
- **HTTPS, verified.** Certificates are checked against the machine's certificate authorities and the host name; `ClientBuilder::tls` takes a `TlsConnector` for a private authority or a client certificate. A redirect from HTTPS to HTTP is refused.
- **Redirects** (301, 302, 303, 307, 308) are followed, up to 10. 303, and 301 or 302 after a `POST`, become a `GET` without the body; 307 and 308 repeat the request as it was. `Authorization`, `Cookie` and a `Host` set by hand are not sent to another origin.
- **Finite limits.** A request has 30 s in all (`ClientBuilder::timeout`, or `RequestBuilder::timeout` for one): waiting for a connection, connecting (10 s of it at most), sending, reading the response, redirects. A response body may have 16 MiB, its head 64 KiB. An unused connection is closed after 60 s.
- **Strict reading.** Bodies by `Content-Length`, chunked, or up to the end of the connection; 1xx responses are skipped. A response that could be read in two ways (two lengths, bare line feeds, folded headers, bytes after the body) is an error or keeps its connection out of the pool, so one response is never read as part of another. The code that reads a response on a connection, and decides whether the connection can carry the next request, is fuzzed every night (`response_body`): the body must end exactly where its framing says, whatever pieces the bytes arrive in, and a connection that received a byte past the body is never reused.
- **Proxies.** `ClientBuilder::proxy(Proxy::all("http://user:pass@proxy:3128")?.no_proxy(".svc.cluster.local, 10.0.0.0/8")?)`, or `Proxy::from_env()` for `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and `NO_PROXY` the way curl reads them (never read unless asked). It returns `Result<Option<Proxy>, Error>`, `None` when the environment names no proxy: `if let Some(proxy) = Proxy::from_env()? { builder = builder.proxy(proxy); }`. `https` goes through a `CONNECT` tunnel, so the proxy sees only the host name; so does a WebSocket, also to a `ws://` URL. The credentials go to the proxy, never to the server. Plain `http://` proxies only, for now (no SOCKS, no TLS to the proxy itself).
- **Compression.** Responses are asked for with `Accept-Encoding: gzip, deflate` and decompressed as they arrive (`ClientBuilder::decompress(false)` turns it off; a request with its own `Accept-Encoding` gets the bytes as sent). The size limit applies to the decompressed body, so 32 KiB that would expand to gigabytes fails at the limit instead of filling memory; the gzip checksum is checked, and a body cut short is an error, not a shorter body.
- **Streaming.** `RequestBuilder::send_streaming()` returns once the head has arrived; `StreamingResponse::chunk()` gives the body piece by piece (64 KiB at most, decompressed), with no limit on its size and the timeout applying to each piece. Read to its end, the connection goes back to the pool; dropped before, it is closed (over HTTP/2, only its stream is reset).
- **Errors that say what to do.** `Error::kind` is one of `Request`, `Connect`, `Timeout`, `TooLarge`, `Redirect`, `Closed`, `Protocol`, `Status`, `Decode` and `Proxy`, each with a giong code (GIONG-E1101 to E1110) and a page in [docs/errors](../docs/errors/README.md); `Error::is_transient` says whether retrying can help. Any status is a `Response`; `error_for_status` turns 4xx and 5xx into an error with the start of the body.

The client is not `Send`, like everything in giong: make one per worker (in the closure given to `Runtime::run`) and clone it into that worker's tasks.

### Client performance

Measured with `bench/http-client.sh` (giong 0.5.0, November 2026) against reqwest 0.12 (rustls, HTTP/2 on, on a current-thread Tokio runtime). Each client runs on one core and shares one client between 64 tasks that send `GET` requests back to back and read every body; giong-http's server answers on the other three cores of a 4-vCPU virtual machine (Xeon 2.3 GHz, Linux 6.18), over TCP on 127.0.0.1. `json` is a 27-byte answer, `users` an 8.5 KiB one. Medians of 5 rounds of 5 s, with the range in brackets; requests per second.

Over HTTP/1.1 (both clients told to speak it, since the server also offers HTTP/2):

| Client | Connections | `json` | `users` | `json` over HTTPS | `users` over HTTPS |
|---|---|---|---|---|---|
| **giong-http** | 64 | **150.1k** (120–167k) | **91.7k** (88–136k) | **145.3k** (118–156k) | **81.2k** (76–93k) |
| giong-http, its default | 16 | 113.8k (84–126k) | 82.3k (78–100k) | 99.9k (80–110k) | 84.2k (65–90k) |
| reqwest, its default | 64 (one per task) | 84.7k (66–87k) | 58.1k (56–81k) | 84.6k (62–88k) | 48.8k (40–56k) |

Over HTTP/2, every request on one connection:

| Client | `json` over HTTPS | `users` over HTTPS | `json`, prior knowledge | `users`, prior knowledge |
|---|---|---|---|---|
| **giong-http** | **250.7k** (242–264k) | **64.2k** (55–66k) | **265.7k** (251–273k) | **68.4k** (68–71k) |
| reqwest | 122.9k (116–135k) | 48.3k (43–51k) | 123.1k (119–124k) | 56.0k (43–65k) |

- **HTTP/1.1 with as many connections: 1.6 to 1.8 times reqwest's requests per second, with a lower p99** (0.66–1.5 ms against 1.15–2.0 ms). Every client's core is the limit (99–100% busy); the server's three cores are not (50–159% of 300).
- **With its default of 16 connections, still 1.2 to 1.7 times reqwest with 64.** Fewer requests in flight means fewer of them handled per trip into the kernel; the default is there to spare the server, and `max_connections_per_host` raises it.
- **HTTP/2: 2.0 to 2.2 times reqwest on small answers, 1.2 to 1.3 times on 8.5 KiB ones**, with half the latency on small ones (p50 0.24 against 0.49 ms, p99 0.41 against 0.84 ms over HTTPS). On one connection the two ends take turns (the client writes every request queued at once, the server answers them all at once), so neither is busy all the time: giong-http's core is 51–63% busy, reqwest's 60–88%. With 8.5 KiB answers the server's single worker for the single connection is the limit (94% of a core), which is why HTTP/1.1 over 64 connections, spread over the server's three workers, gets more there; with small answers, HTTP/2 gets 1.7 times what HTTP/1.1 does.
- Not measured: a server on another machine, `POST` bodies, more than one client core, many hosts at once.

Results are in `bench/results/http-client/`.

The client's own work per request went down after these were measured (1.5.2): an
HTTP/1.1 request and its response take 7 allocations instead of 11, 14 instead of 22 over
HTTP/2, and the client 13% fewer instructions over HTTP/1.1 (`bench/instr`). Against the
client before it, on the same VM, one after the other in every round
(`bench/http-client-ab.sh`): 1% to 3% more requests a second over HTTP/1.1, where most of
the client's core is the kernel's, and 2% to 11% over HTTP/2 (`bench/results/http-client-cost/`).

## Not there yet

Server push. Routing and compression of responses are in [`giong-web`](../giong-web/README.md). In the client: cookies, `br` and `zstd`, SOCKS proxies, HTTP/2 through an `http://` proxy (HTTPS through a proxy's tunnel gets HTTP/2), the `Upgrade: h2c` handshake.

## Tests

`cargo test -p giong-http --all-features`: 68 unit tests (including 500,000 random inputs for the parser and the chunked decoder, 300,000 for the client's response parser and URLs, 200,000 header lines read by the client's one-pass reader and checked against its careful one, 100,000 responses read by the client on a connection in random pieces, 50,000 damaged gzip and deflate bodies, 200,000 HPACK header blocks and Huffman strings, 3,000 HTTP/2 connections whose every frame is checked, and 3,000 from the client's side, checking what it holds and writes), 44 HTTP/2 tests (22 end-to-end on real sockets with a client that writes its frames by hand, 22 of frames, HPACK, requests and stream memory), 30 end-to-end tests of the server on real sockets (one of them over a Unix socket, four of the memory budget for requests being received, one of them with bodies received straight into the request buffer, one of bodies from 64 KiB to 3 MiB received straight into the request buffer between other requests), 14 end-to-end tests of streamed bodies (a 250 KB upload read piece by piece with the connection used again after it, chunked uploads, bodies past the handler's limit, broken framing, nothing read and no `100 Continue` until the handler asks, a handler that answers early, a body cut short, the timeout of each piece; streamed responses chunked and sent piece by piece, to an HTTP/1.0 client, without a body for `HEAD`, 204 and 304, aborted, and stopped when the client goes away), 10 of pieces shared by many streams (over HTTP/1.1, HTTPS, HTTP/2 and HTTP/3: the bytes and their framing, clients that stop reading or go away, and the allocation let go), 12 end-to-end HTTPS tests with a rustls client (TLS 1.2 and 1.3, pipelining, a 3 MB body, 400/413 errors, idle connections, clients that do not speak TLS, graceful shutdown, 16 client threads at once), 22 end-to-end tests of the client against this server, against servers that misbehave on purpose and through proxies, 15 of the client over HTTP/2 (against this server through ALPN, over kernel TLS where the kernel has it, and with prior knowledge, and against servers that refuse streams, send GOAWAY, reset streams, send malformed responses, close early, send past the window or wait for a window the client grants only once the connection has gone quiet), 15 documentation examples. One more client test, ignored by default (`-- --ignored`), fetches from crates.io over HTTPS.
