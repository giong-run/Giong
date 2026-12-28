//! Checks shared by the randomised tests (`fuzz_tests.rs`) and the
//! coverage-guided fuzz targets (`giong-web/fuzz`).
//!
//! * [`check_routes`]: routes and a request path made from the input. The
//!   route table finds what a slow reference matcher finds, with the same
//!   parameters (see `route/model.rs`).
//! * [`check_request`] (feature `serde`): the input as a request to an app
//!   with every middleware. Whatever it is, the answer is well formed: a
//!   valid status and headers, a problem+json body with a code for every
//!   error, gzip that decodes to what the handler wrote, one log line that
//!   is JSON and agrees with the response, and the request id sent back.
//! * [`check_gzip`]: the input gzipped by [`Compression`]'s compressor
//!   decompresses to the same bytes, with both compressors when the
//!   `fast-gzip` feature is on.
//!
//! * [`check_multipart`]: the input as a `multipart/form-data` body, read
//!   whole and in pieces of sizes the input picks: both reads agree, part
//!   for part, error for error, and every file name is a bare name.
//! * [`check_trace_context`] (feature `otlp`): the input as a
//!   `traceparent`, a `tracestate` and a span's strings. The trace context
//!   follows a valid caller exactly and starts a new trace otherwise, and
//!   the span encodes to protobuf that decodes to what went in.
//!
//! * [`check_jwt`] (feature `jwt`): the input as a token, and in the
//!   claims of a token signed here, then changed at a byte the input
//!   picks: no panic, the signed token passes, the changed one does not.
//!
//! [`Compression`]: crate::middleware::Compression

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

/// Routes and a request from `data`; panics if the route table and the
/// reference matcher disagree.
pub fn check_routes(data: &[u8]) {
    crate::route::model::check(data);
}

/// The bytes after the first, repeated 1 to 128 times and gzipped at a
/// level from 1 to 9 (the first byte picks both); panics unless they
/// decompress to the same bytes. The copies let a short input reach the
/// 16 KiB limit of the `fast-gzip` path and the 64 KiB chunks.
pub fn check_gzip(data: &[u8]) {
    let Some((&pick, bytes)) = data.split_first() else {
        return;
    };
    let level = 1 + (pick & 0x0f) % 9;
    let body = bytes.repeat(1 << (pick >> 5));
    run(crate::middleware::check_round_trip(&body, level));
}

/// `data` as a trace context and a span (see the module's notes); panics
/// if they do not hold.
#[cfg(feature = "otlp")]
pub fn check_trace_context(data: &[u8]) {
    crate::otlp::check(data);
}

/// Runs `fut` to the end without a runtime: nothing it is given waits for
/// I/O or a timer, and `yield_now` wakes itself.
fn run<F: Future>(fut: F) -> F::Output {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    // SAFETY: the vtable's functions do nothing with the null pointer.
    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = pin!(fut);
    loop {
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
    }
}

#[cfg(feature = "serde")]
pub use app::check_request;

#[cfg(feature = "serde")]
pub(crate) mod app {
    use std::cell::RefCell;
    use std::rc::Rc;

    use giong_json::Value;
    use serde::{Deserialize, Serialize};

    use super::run;
    use crate::header::{is_token, is_value, list_contains};
    use crate::middleware::{Compression, Cors, Logger, RequestId};
    use crate::{json, App, Error, Req, Request, Response, Router, SetCookie, Sink};

    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct Search<'a> {
        q: Option<std::borrow::Cow<'a, str>>,
        page: Option<u32>,
        exact: Option<bool>,
        sort: Option<Sort>,
    }

    #[derive(Deserialize, Serialize)]
    struct Item<'a> {
        #[serde(borrow)]
        name: std::borrow::Cow<'a, str>,
        n: Option<i64>,
        tags: Vec<String>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Sort {
        Asc,
        Desc,
    }

    async fn user(req: Req) -> Result<Response, Error> {
        let id: u64 = req.param("id")?;
        Ok(Response::text(format!("user {id}")))
    }

    async fn me(_req: Req) -> Result<Response, Error> {
        Ok(Response::text("me"))
    }

    async fn file(req: Req) -> Result<Response, Error> {
        let path: String = req.param("path")?;
        Ok(Response::text(path))
    }

    async fn search(req: Req) -> Result<Response, Error> {
        let s: Search = req.query()?;
        let n = req.query_param::<i32>("n")?;
        Ok(Response::text(format!("{:?} {:?} {n:?}", s.q, s.page)))
    }

    async fn form(req: Req) -> Result<Response, Error> {
        if req.method() == "PUT" {
            let pairs: Vec<(String, String)> = req.form()?;
            return Ok(Response::text(format!("{pairs:?}")));
        }
        let s: Search = req.form()?;
        Ok(Response::text(format!("{:?} {:?}", s.q, s.exact)))
    }

    /// Goes where the cookie `to` says, and gives the client the cookie
    /// `echo` back: neither may start a header of its own.
    async fn go(req: Req) -> Result<Response, Error> {
        let resp = Response::redirect(303, req.cookie("to").unwrap_or("/"));
        Ok(match req.cookie("echo").map(str::to_string) {
            Some(value) => resp.cookie(SetCookie::try_new("echo", value)?),
            None => resp,
        })
    }

    async fn echo(req: Req) -> Result<Response, Error> {
        Ok(Response::text(req.body().to_vec()))
    }

    async fn json_echo(req: Req) -> Result<Response, Error> {
        let value: Value = req.json()?;
        json(200, &value)
    }

    async fn create_item(req: Req) -> Result<Response, Error> {
        let item: Item = req.json()?;
        json(201, &item)
    }

    async fn conflict(req: Req) -> Result<Response, Error> {
        let id: u32 = req.param("id")?;
        Err(Error::conflict("item_busy", format!("item {id} is busy")))
    }

    thread_local! {
        static LINES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        static APP: App = build();
    }

    fn build() -> App {
        let api = Router::new()
            .post("/echo", echo)
            .post("/json", json_echo)
            .post("/items", create_item)
            .delete("/items/{id}", conflict);
        Router::new()
            .get("/users/{id}", user)
            .get("/users/me", me)
            .get("/files/{*path}", file)
            .get("/search", search)
            .post("/form", form)
            .put("/form", form)
            .get("/go", go)
            .nest("/api", api)
            .layer(RequestId::new().trust_incoming(true))
            .layer(
                Logger::new(Sink::Custom(Rc::new(|line| {
                    LINES.with(|l| l.borrow_mut().push(line.to_string()));
                })))
                .include_query(true),
            )
            .layer(
                Cors::new()
                    .allow_origin("https://app.example")
                    .allow_methods(&["GET", "POST", "DELETE"])
                    .allow_headers(&["content-type"])
                    .expose_headers(&["x-request-id"])
                    .allow_credentials(true),
            )
            .layer(Compression::new().min_size(32))
            .build(())
    }

    /// `data` as a request; panics if the answer is not well formed.
    pub fn check_request(data: &[u8]) {
        let Ok(req) = Request::from_bytes(data) else {
            return;
        };
        check(req);
    }

    /// Answers `req` and checks the answer. Shared with the randomised
    /// tests, which build their requests on purpose.
    pub(crate) fn check(req: Request) -> Response {
        let method = req.method().to_string();
        let body = req.body().to_vec();
        let path = req.path().to_string();
        let accepts_gzip = req
            .headers()
            .filter(|(n, _)| n.eq_ignore_ascii_case("accept-encoding"))
            .filter_map(|(_, v)| std::str::from_utf8(v).ok())
            .any(|v| v.to_ascii_lowercase().contains("gzip") || v.contains('*'));
        let incoming_id = req
            .headers()
            .find(|(n, _)| n.eq_ignore_ascii_case("x-request-id"))
            .and_then(|(_, v)| std::str::from_utf8(v).ok())
            .map(str::to_string);

        crate::files::check(&req);
        LINES.with(|l| l.borrow_mut().clear());
        let resp = APP.with(|app| run(app.handle(req)));
        let what = format!("{method} {path:?}");

        let status = resp.status();
        assert!((100..=599).contains(&status), "{what}: status {status}");
        for (name, value) in resp.headers() {
            assert!(is_token(name), "{what}: header name {name:?}");
            assert!(is_value(value), "{what}: header {name}: {value:?}");
        }

        // The request id: sent back, and kept when it was a valid one.
        let ids: Vec<&str> = resp
            .headers()
            .filter(|(n, _)| n.eq_ignore_ascii_case("x-request-id"))
            .map(|(_, v)| v)
            .collect();
        assert_eq!(ids.len(), 1, "{what}: {ids:?}");
        let id = ids[0];
        if let Some(incoming) = incoming_id.as_deref().filter(|i| valid_id(i)) {
            assert_eq!(id, incoming, "{what}");
        }
        assert!(valid_id(id), "{what}: id {id:?}");

        // The body, decompressed when it was.
        let encoded = resp.get_header("content-encoding");
        let plain = match encoded {
            Some("gzip") => {
                assert!(accepts_gzip, "{what}: gzip for a client that did not ask");
                assert!(
                    resp.headers().any(|(n, v)| n.eq_ignore_ascii_case("vary")
                        && list_contains(v, "Accept-Encoding")),
                    "{what}: gzip without Vary"
                );
                crate::middleware::gunzip(resp.body_bytes())
            }
            None => resp.body_bytes().to_vec(),
            Some(other) => panic!("{what}: Content-Encoding {other}"),
        };

        if status >= 400 {
            check_problem(&resp, &plain, id, &what);
        } else if status == 200 && method == "POST" && path == "/api/echo" {
            assert_eq!(plain, body, "{what}: the echo differs");
        } else if status == 200 && method == "POST" && path == "/api/json" {
            // The app read the body with giong-json and answered with
            // `json()`, so the answer is that value as giong-json writes it.
            // Floats are read correctly rounded and written in the fewest
            // digits that read back the same, so the value read back from the
            // answer is the one sent (`2e-75` stays `2e-75`).
            let sent: Value = giong_json::serde::from_slice(&body).expect("the app accepted it");
            let back: Value = giong_json::serde::from_slice(&plain).expect("json() writes JSON");
            let expected = giong_json::serde::to_vec(&sent).expect("a Value can be written");
            assert_eq!(
                String::from_utf8_lossy(&plain),
                String::from_utf8_lossy(&expected),
                "{what}"
            );
            assert!(back == sent, "{what}: the value read back differs");
        } else if status == 201 {
            let sent: Item = giong_json::serde::from_slice(&body).expect("the app accepted it");
            let back: Item = giong_json::serde::from_slice(&plain).expect("json() writes JSON");
            assert_eq!(
                (sent.name, sent.n, sent.tags),
                (back.name, back.n, back.tags),
                "{what}"
            );
        }

        // One log line per request, agreeing with the response.
        let lines = LINES.with(|l| std::mem::take(&mut *l.borrow_mut()));
        assert_eq!(lines.len(), 1, "{what}: log lines {lines:?}");
        let line: Value = giong_json::serde::from_str(&lines[0])
            .unwrap_or_else(|e| panic!("{what}: log line is not JSON ({e}): {}", lines[0]));
        assert_eq!(line["status"], u64::from(status), "{what}: {line}");
        assert_eq!(line["method"], method.as_str(), "{what}: {line}");
        assert_eq!(line["request_id"], id, "{what}: {line}");
        assert_eq!(line["bytes"], resp.body_bytes().len(), "{what}: {line}");
        if status >= 400 && status != 405 {
            let code = &line["error"]["code"];
            assert!(code.is_string(), "{what}: no code in {line}");
        }
        resp
    }

    fn valid_id(id: &str) -> bool {
        (1..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:/+=".contains(&b))
    }

    /// An error answer is problem+json with the response's status, a code,
    /// the reason phrase and the request id.
    fn check_problem(resp: &Response, body: &[u8], id: &str, what: &str) {
        assert_eq!(
            resp.get_header("content-type"),
            Some("application/problem+json"),
            "{what}"
        );
        assert_eq!(resp.get_header("cache-control"), Some("no-store"), "{what}");
        let problem: Value = giong_json::serde::from_slice(body).unwrap_or_else(|e| {
            panic!(
                "{what}: problem is not JSON ({e}): {:?}",
                String::from_utf8_lossy(body)
            )
        });
        let status = resp.status();
        assert_eq!(problem["status"], u64::from(status), "{what}: {problem}");
        assert_eq!(
            problem["title"],
            giong_http::reason_phrase(status),
            "{what}: {problem}"
        );
        assert!(problem["detail"].is_string(), "{what}: {problem}");
        assert_eq!(problem["request_id"], id, "{what}: {problem}");
        let code = problem["code"].as_str().unwrap_or_default();
        assert!(
            code.starts_with("GIONG-E12") || code == "item_busy",
            "{what}: code {code:?}"
        );
        let err = Error::of(resp).unwrap_or_else(|| panic!("{what}: no Error"));
        assert_eq!((err.status(), err.code()), (status, code), "{what}");
    }
}

/// The bytes after the first two as a `multipart/form-data` body with the
/// boundary `B0undary`; the first two bytes pick the piece sizes it is read
/// in. Panics unless reading it whole and in pieces gives the same parts
/// (or the same kind of error), and every file name is a bare name.
pub fn check_multipart(data: &[u8]) {
    use crate::multipart::{parse_all, MultipartLimits, Problem};
    let Some((&[a, b], body)) = data.split_first_chunk::<2>() else {
        return;
    };
    let limits = MultipartLimits::new()
        .max_parts(64)
        .max_field_bytes(4096)
        .max_header_bytes(1024);
    let whole = parse_all("B0undary", &[body], limits);
    // Pieces of 1 to 256 bytes, sizes cycling through a pattern from a, b.
    let mut pieces = Vec::new();
    let mut at = 0;
    let mut k = 0u32;
    while at < body.len() {
        let n = 1 + ((u32::from(a) * (k + 1) + u32::from(b) * k * k) % 256) as usize;
        let end = (at + n).min(body.len());
        pieces.push(&body[at..end]);
        at = end;
        k += 1;
    }
    let split = parse_all("B0undary", &pieces, limits);
    match (&whole, &split) {
        (Ok(x), Ok(y)) => assert_eq!(x, y, "whole and split reads differ"),
        (Err(Problem::Malformed(_)), Err(Problem::Malformed(_)))
        | (Err(Problem::TooLarge(_)), Err(Problem::TooLarge(_))) => {}
        _ => panic!("whole read {whole:?}, split read {split:?}"),
    }
    if let Ok(parts) = whole {
        assert!(parts.len() <= 64);
        for (head, data) in parts {
            if let Some(name) = head.file_name {
                assert!(
                    !name.contains(['/', '\\']) && name != "." && name != "..",
                    "{name:?}"
                );
            } else {
                assert!(data.len() <= 4096);
            }
        }
    }
}

/// Reads a whole form from `pieces` and returns the data bytes seen; for
/// the speed comparison in `bench/results/web-multipart`.
pub fn bench_multipart(boundary: &str, pieces: &[&[u8]]) -> usize {
    use crate::multipart::{Event, MultipartLimits, Parser};
    let mut parser = Parser::new(boundary, MultipartLimits::new());
    let mut pieces = pieces.iter();
    let mut total = 0;
    let mut eof = false;
    loop {
        match parser.next(eof).expect("a valid form") {
            Some(Event::Data(d)) => total += d.len(),
            Some(Event::Done) => return total,
            Some(_) => {}
            None => match pieces.next() {
                Some(p) => parser.push(p),
                None => eof = true,
            },
        }
    }
}

/// The HMAC secret of [`check_jwt`]'s tokens.
#[cfg(feature = "jwt")]
const JWT_SECRET: &[u8] = b"the fuzz target's secret, 32 bytes or more";

/// `data` as a token; then, for a shared secret and for a public key, a token
/// whose claims carry `data` (after its first byte), signed here, and the same
/// token changed at the byte `data`'s first byte picks. Panics if the signed
/// token is refused, the changed one passes, or the table of tokens that
/// passed changes an answer.
#[cfg(feature = "jwt")]
pub fn check_jwt(data: &[u8]) {
    use crate::jwt::{Hmac, JwtKeys, Rules};
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let encode = |b: &[u8]| -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for c in b.chunks(3) {
            let n = (u32::from(c[0]) << 16)
                | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                | u32::from(*c.get(2).unwrap_or(&0));
            for i in 0..=c.len() {
                out.push(T[(n >> (18 - 6 * i)) as usize & 63] as char);
            }
        }
        out
    };
    let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).expect("a seed is 32 bytes");
    let jwks = format!(
        r#"{{"keys":[{{"kty":"OKP","crv":"Ed25519","x":"{}"}}]}}"#,
        encode(pair.public_key().as_ref())
    );
    let keys = JwtKeys::new()
        .hmac(None, Hmac::Hs256, JWT_SECRET)
        .jwks(&jwks)
        .expect("a JWK Set");
    let passed = crate::jwt::Passed::new();
    let rules = Rules {
        issuer: None,
        audience: None,
        leeway: 0.0,
    };
    // The first look at a token with the table, the second, and one without.
    let verify = |token: &str| {
        let plain = keys.verify(token, 0.0, &rules, None);
        for _ in 0..2 {
            let with = keys.verify(token, 0.0, &rules, passed.as_ref());
            match (&plain, &with) {
                (Ok(a), Ok(b)) => assert!(a.claims == b.claims && a.sub == b.sub, "{token}"),
                (Err(a), Err(b)) => assert_eq!(a, b, "{token}"),
                _ => panic!("the table changed an answer: {plain:?}, {with:?}: {token}"),
            }
        }
        plain
    };
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = verify(text);
    }
    // A token over the input's claims, valid until the end of time.
    let (at, claims) = match data.split_first() {
        Some((&at, rest)) => (usize::from(at), rest),
        None => return,
    };
    // Short enough that the token stays under the 8 KiB limit.
    let claims = &claims[..claims.len().min(2000)];
    let hex: String = claims.iter().map(|b| format!("{b:02x}")).collect();
    let claims = format!(r#"{{"exp":9999999999,"d":"{hex}"}}"#);
    for alg in ["HS256", "EdDSA"] {
        let message = format!(
            "{}.{}",
            encode(format!(r#"{{"alg":"{alg}"}}"#).as_bytes()),
            encode(claims.as_bytes())
        );
        let sig = if alg == "HS256" {
            let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, JWT_SECRET);
            encode(ring::hmac::sign(&key, message.as_bytes()).as_ref())
        } else {
            encode(pair.sign(message.as_bytes()).as_ref())
        };
        let token = format!("{message}.{sig}");
        if let Err(why) = verify(&token) {
            panic!("a token signed here was refused: {why:?}: {token}");
        }
        let mut changed = token.into_bytes();
        let at = at % changed.len();
        changed[at] = match changed[at] {
            b'.' => b'A',
            b'A' => b'B',
            _ => b'A',
        };
        if let Ok(changed) = String::from_utf8(changed) {
            assert!(
                verify(&changed).is_err(),
                "a changed token passed: {changed}"
            );
        }
    }
}

/// Verifies `token` with `keys` at `now` (seconds), with no issuer or
/// audience: for benchmarks.
#[cfg(feature = "jwt")]
pub fn bench_jwt(keys: &crate::jwt::JwtKeys, token: &str, now: f64) -> bool {
    bench_jwt_with(keys, token, now, None)
}

/// [`bench_jwt`] with a table of the tokens that passed, as the middleware
/// has one: the second call with a token finds it there.
#[cfg(feature = "jwt")]
pub fn bench_jwt_again(keys: &crate::jwt::JwtKeys) -> impl Fn(&str, f64) -> bool + '_ {
    let passed = crate::jwt::Passed::new();
    move |token, now| bench_jwt_with(keys, token, now, passed.as_ref())
}

#[cfg(feature = "jwt")]
fn bench_jwt_with(
    keys: &crate::jwt::JwtKeys,
    token: &str,
    now: f64,
    passed: Option<&crate::jwt::Passed>,
) -> bool {
    let rules = crate::jwt::Rules {
        issuer: None,
        audience: None,
        leeway: 0.0,
    };
    keys.verify(token, now, &rules, passed).is_ok()
}
