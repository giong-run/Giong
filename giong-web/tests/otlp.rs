//! `middleware::Otlp`: spans sent to a collector over real TCP, decoded
//! back from OTLP protobuf; trace context taken from `traceparent` and
//! handed to the handler; a collector that is down counted, not felt.

use std::cell::RefCell;
use std::future::Future;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use giong::budget::{Budget, Limits};
use giong::metrics::Registry;
use giong::net::TcpListener;
use giong_proto::wire::{Reader, WireType};
use giong_web::middleware::Otlp;
use giong_web::{App, Error, Req, Request, Response, Router, Server};

/// One decoded field: number and value (a varint, fixed or bytes).
#[derive(Debug, Clone)]
enum Value {
    Int(u64),
    Bytes(Vec<u8>),
}

fn fields(buf: &[u8]) -> Vec<(u32, Value)> {
    let mut r = Reader::new(buf);
    let mut out = Vec::new();
    while let Some((field, wire)) = r.tag().unwrap() {
        let v = match wire {
            WireType::Varint => Value::Int(r.varint().unwrap()),
            WireType::I64 => Value::Int(r.fixed64().unwrap()),
            WireType::I32 => Value::Int(u64::from(r.fixed32().unwrap())),
            WireType::Len => Value::Bytes(r.bytes().unwrap().to_vec()),
            other => panic!("unexpected wire type {other:?}"),
        };
        out.push((field, v));
    }
    out
}

fn all(buf: &[u8], field: u32) -> Vec<Vec<u8>> {
    fields(buf)
        .into_iter()
        .filter_map(|(f, v)| match (f == field, v) {
            (true, Value::Bytes(b)) => Some(b),
            _ => None,
        })
        .collect()
}

fn one(buf: &[u8], field: u32) -> Option<Value> {
    fields(buf)
        .into_iter()
        .find(|(f, _)| *f == field)
        .map(|(_, v)| v)
}

fn bytes(buf: &[u8], field: u32) -> Vec<u8> {
    match one(buf, field) {
        Some(Value::Bytes(b)) => b,
        other => panic!("field {field}: {other:?}"),
    }
}

fn int(buf: &[u8], field: u32) -> u64 {
    match one(buf, field) {
        Some(Value::Int(n)) => n,
        other => panic!("field {field}: {other:?}"),
    }
}

/// `KeyValue`s of a message's field `field`, as `(key, string or int)`.
fn attributes(buf: &[u8], field: u32) -> Vec<(String, String)> {
    all(buf, field)
        .iter()
        .map(|kv| {
            let key = String::from_utf8(bytes(kv, 1)).unwrap();
            let any = bytes(kv, 2);
            let value = match fields(&any).remove(0) {
                (1, Value::Bytes(s)) => String::from_utf8(s).unwrap(),
                (3, Value::Int(n)) => n.to_string(),
                other => panic!("{other:?}"),
            };
            (key, value)
        })
        .collect()
}

fn attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A collector: keeps every body posted to `/v1/traces`.
type Bodies = Rc<RefCell<Vec<Vec<u8>>>>;

async fn collect(req: Req<Bodies>) -> Result<Response, Error> {
    assert_eq!(
        req.header_str("content-type"),
        Some("application/x-protobuf")
    );
    assert_eq!(req.header_str("x-collector-key"), Some("k1"));
    req.state().borrow_mut().push(req.body().to_vec());
    Ok(Response::new(200))
}

async fn user(req: Req) -> Result<Response, Error> {
    let trace = req.trace().expect("Otlp ran");
    Ok(Response::text(format!(
        "{} {}",
        trace.traceparent(),
        trace.sampled()
    )))
}

async fn held(_: Req) -> Result<Response, Error> {
    std::future::pending().await
}

async fn busy(_: Req) -> Result<Response, Error> {
    Err(Error::new(503, "db_down", "the database is down"))
}

fn app(otlp: Otlp) -> App {
    Router::new()
        .get("/users/{id}", user)
        .get("/busy", busy)
        .get("/held", held)
        .layer(otlp)
        .build(())
}

async fn get(app: &App, target: &str, headers: &[(&str, &str)]) -> Response {
    let mut raw = format!("GET {target} HTTP/1.1\r\nHost: t\r\n");
    for (n, v) in headers {
        raw.push_str(&format!("{n}: {v}\r\n"));
    }
    raw.push_str("\r\n");
    let req = Request::from_bytes(raw.as_bytes())
        .unwrap()
        .with_peer_addr("198.51.100.7:4000".parse().unwrap());
    app.handle(req).await
}

/// One process-wide setting: the export delay, through the environment
/// (`Otlp::new` waits 5 s).
fn short_delay() {
    // SAFETY-free on edition 2021; every test in this file sets the same
    // value before reading it.
    std::env::set_var("OTEL_BSP_SCHEDULE_DELAY", "50");
}

#[test]
fn spans_reach_the_collector_with_their_context() {
    short_delay();
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies: Bodies = Rc::default();
        let collector = Router::new()
            .post("/v1/traces", collect)
            .build(bodies.clone());
        giong::spawn(async move { Server::new().serve(listener, collector).await });

        std::env::set_var("OTEL_EXPORTER_OTLP_ENDPOINT", format!("http://{addr}"));
        std::env::set_var("OTEL_SERVICE_NAME", "users-svc");
        std::env::set_var("OTEL_EXPORTER_OTLP_HEADERS", "x-collector-key=k1");
        let registry = Registry::new();
        let app = app(Otlp::from_env().unwrap().metrics(&registry));

        // A root request, a child of a caller's span, one the caller did
        // not sample, and a failure.
        let root = get(&app, "/users/42?secret=1", &[]).await;
        let root_parent = String::from_utf8(root.body_bytes().to_vec()).unwrap();
        assert!(root_parent.ends_with("-01 true"), "{root_parent}");
        let caller = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let child = get(
            &app,
            "/users/7",
            &[("traceparent", caller), ("tracestate", "congo=t61")],
        )
        .await;
        let child_parent = String::from_utf8(child.body_bytes().to_vec()).unwrap();
        assert!(
            child_parent.starts_with("00-4bf92f3577b34da6a3ce929d0e0e4736-"),
            "{child_parent}"
        );
        let unsampled = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00";
        let off = get(&app, "/users/8", &[("traceparent", unsampled)]).await;
        assert!(String::from_utf8(off.body_bytes().to_vec())
            .unwrap()
            .ends_with("-00 false"));
        assert_eq!(get(&app, "/busy", &[]).await.status(), 503);

        // The exporter sends within its 50 ms delay; wait up to 20 s.
        let mut spans = Vec::new();
        for _ in 0..400 {
            spans = bodies
                .borrow()
                .iter()
                .flat_map(|body| {
                    let rs = bytes(body, 1);
                    let resource = bytes(&rs, 1);
                    assert_eq!(
                        attr(&attributes(&resource, 1), "service.name"),
                        Some("users-svc")
                    );
                    let ss = bytes(&rs, 2);
                    let scope = bytes(&ss, 1);
                    assert_eq!(bytes(&scope, 1), b"giong-web");
                    all(&ss, 2)
                })
                .collect();
            if spans.len() >= 3 {
                break;
            }
            giong::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(spans.len(), 3, "the unsampled request is not exported");
        let find = |name: &str, path: &str| {
            spans
                .iter()
                .find(|s| {
                    bytes(s, 5) == name.as_bytes()
                        && attr(&attributes(s, 9), "url.path") == Some(path)
                })
                .unwrap_or_else(|| panic!("no span {name} {path}"))
                .clone()
        };

        let s = find("GET /users/{id}", "/users/42");
        let a = attributes(&s, 9);
        assert_eq!(attr(&a, "http.request.method"), Some("GET"));
        assert_eq!(attr(&a, "http.route"), Some("/users/{id}"));
        assert_eq!(attr(&a, "http.response.status_code"), Some("200"));
        assert_eq!(attr(&a, "network.protocol.version"), Some("1.1"));
        assert_eq!(attr(&a, "client.address"), Some("198.51.100.7"));
        assert_eq!(int(&s, 6), 2, "SERVER");
        assert!(int(&s, 8) >= int(&s, 7));
        assert_eq!(one(&s, 4).map(|_| ()), None, "a root span has no parent");
        // The traceparent the handler saw names this span.
        assert_eq!(&root_parent[3..35], hex(&bytes(&s, 1)));
        assert_eq!(&root_parent[36..52], hex(&bytes(&s, 2)));
        assert_eq!(int(&s, 16), 0x101);

        let s = find("GET /users/{id}", "/users/7");
        assert_eq!(hex(&bytes(&s, 1)), "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(hex(&bytes(&s, 4)), "00f067aa0ba902b7");
        assert_eq!(bytes(&s, 3), b"congo=t61");
        assert_eq!(int(&s, 16), 0x301, "sampled, parent known to be remote");

        let s = find("GET /busy", "/busy");
        let a = attributes(&s, 9);
        assert_eq!(attr(&a, "http.response.status_code"), Some("503"));
        assert_eq!(attr(&a, "error.type"), Some("db_down"));
        let status = bytes(&s, 15);
        assert_eq!(int(&status, 3), 2, "STATUS_CODE_ERROR");

        // They are counted once the collector has answered, which is after it
        // has them.
        let mut text = String::new();
        for _ in 0..400 {
            text = registry.encode();
            if text.contains("giong_otlp_spans_exported_total 3") {
                break;
            }
            giong::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(text.contains("giong_otlp_spans_exported_total 3"), "{text}");
        assert!(
            text.contains("giong_otlp_export_failures_total 0"),
            "{text}"
        );
    });
}

#[test]
fn a_collector_that_is_down_costs_requests_nothing() {
    short_delay();
    giong::block_on(async {
        // A port nobody listens on. It stays bound, without listening,
        // for the whole test, so that no listener of another test of this
        // run gets the port and answers the exports.
        let held = {
            use socket2::{Domain, Socket, Type};
            let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            s.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
                .unwrap();
            s
        };
        let addr = held.local_addr().unwrap().as_socket().unwrap();
        let registry = Registry::new();
        let app = app(Otlp::new(&format!("http://{addr}"), "svc")
            .header("x-collector-key", "k1")
            .metrics(&registry));
        // Otlp::new sends every 5 s; the batch of 512 goes at once.
        for _ in 0..512 {
            assert_eq!(get(&app, "/users/1", &[]).await.status(), 200);
        }
        let mut text = String::new();
        for _ in 0..400 {
            text = registry.encode();
            if text.contains("giong_otlp_export_failures_total 1") {
                break;
            }
            giong::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            text.contains("giong_otlp_export_failures_total 1"),
            "{text}"
        );
        assert!(
            text.contains("giong_otlp_spans_dropped_total 512"),
            "{text}"
        );
        assert!(text.contains("giong_otlp_spans_exported_total 0"), "{text}");
    });
}

/// The exporter sends the spans of every request: it is not charged to the
/// budget of the one whose span came first.
#[test]
fn the_exporter_is_outside_the_budget_of_the_first_request() {
    giong::block_on(async {
        let app = app(Otlp::new("http://127.0.0.1:1", "svc"));
        let tenant = Budget::new("tenant", Limits::new());
        let response = tenant.enter(get(&app, "/users/1", &[])).await;
        assert_eq!(response.status(), 200);
        assert_eq!(tenant.stats().tasks.peak, 0, "{:?}", tenant.stats());
    });
}

/// A collector with a thread and a runtime of its own, for the runtimes of a
/// test that come one after the other.
struct Collector {
    addr: SocketAddr,
    registry: Registry,
}

impl Collector {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            giong::block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                tx.send(listener.local_addr().unwrap()).unwrap();
                let collector = Router::new()
                    .post("/v1/traces", collect)
                    .build(Bodies::default());
                Server::new().serve(listener, collector).await;
            });
        });
        Collector {
            addr: rx.recv().unwrap(),
            registry: Registry::new(),
        }
    }

    fn otlp(&self) -> Otlp {
        Otlp::new(&format!("http://{}", self.addr), "svc")
            .header("x-collector-key", "k1")
            .metrics(&self.registry)
    }

    /// Sends the spans of 512 requests, a full batch, which goes at once, and
    /// waits until `batches` are counted as exported.
    async fn export(&self, app: &App, batches: usize) {
        for _ in 0..512 {
            assert_eq!(get(app, "/users/1", &[]).await.status(), 200);
        }
        let want = format!("giong_otlp_spans_exported_total {}\n", 512 * batches);
        for _ in 0..400 {
            if self.registry.encode().contains(&want) {
                break;
            }
            giong::time::sleep(Duration::from_millis(50)).await;
        }
        let text = self.registry.encode();
        assert!(text.contains(&want), "not {want}{text}");
    }
}

/// The exporter ends with its runtime. The next runtime on the thread took it
/// that one was running, also for a middleware made since, at the address of
/// one that was gone.
#[test]
fn every_runtime_of_a_thread_exports() {
    let collector = Collector::new();
    let kept = collector.otlp();
    for round in 1..=4 {
        let otlp = match round {
            1 | 2 => kept.clone(),
            _ => collector.otlp(),
        };
        giong::block_on(collector.export(&app(otlp), round));
    }
}

/// A request that its runtime's end cuts off has a span too, which comes when
/// the exporter may be gone already, or the whole runtime.
#[test]
fn requests_cut_off_by_the_end_of_their_runtime() {
    let collector = Collector::new();
    let app = Rc::new(app(collector.otlp()));
    // Dropped after the runtime.
    let mut late = Box::pin(get(&app, "/held", &[]));
    giong::block_on(async {
        // Dropped with the runtime, before the exporter and after it.
        let hold = || {
            let app = app.clone();
            giong::spawn(async move { get(&app, "/held", &[]).await })
        };
        let _before = hold();
        giong::yield_now().await;
        collector.export(&app, 1).await;
        let _after = hold();
        std::future::poll_fn(|cx| {
            assert!(late.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        giong::yield_now().await;
    });
    drop(late);
    let text = collector.registry.encode();
    assert!(
        text.contains("giong_otlp_spans_dropped_total 1\n"),
        "{text}"
    );
    giong::block_on(collector.export(&app, 2));
}
