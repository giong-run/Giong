//! `middleware::Metrics` and `metrics::route`, through `App::handle`.

use giong::metrics::Registry;
use giong_web::middleware::{Metrics, RequestId};
use giong_web::{metrics, App, Error, Req, Request, Response, Router};

fn send<S: 'static>(app: &App<S>, raw: &str) -> Response {
    let req = Request::from_bytes(raw.as_bytes()).unwrap_or_else(|s| panic!("{s}: {raw:?}"));
    giong::block_on(app.handle(req))
}

fn request<S: 'static>(app: &App<S>, method: &str, target: &str, headers: &str) -> Response {
    send(
        app,
        &format!("{method} {target} HTTP/1.1\r\nHost: t\r\n{headers}\r\n"),
    )
}

fn body(resp: &Response) -> String {
    String::from_utf8_lossy(resp.body_bytes()).into_owned()
}

fn header<'a>(resp: &'a Response, name: &str) -> Option<&'a str> {
    resp.headers()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
}

async fn user(req: Req) -> Result<Response, Error> {
    let id: u32 = req.param("id")?;
    Ok(Response::text(format!("user {id}")))
}

async fn fail(_req: Req) -> Result<Response, Error> {
    Err(std::io::Error::other("database exploded"))?
}

fn app(registry: &Registry) -> App {
    Router::new()
        .get("/metrics", metrics::route(registry))
        .get("/users/{id}", user)
        .post("/fail", fail)
        .layer(Metrics::new(registry))
        .layer(RequestId::new())
        .build(())
}

fn line_value(text: &str, prefix: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(prefix)?.strip_prefix(' '))
        .and_then(|v| v.parse().ok())
}

#[test]
fn requests_are_counted_by_method_route_and_status() {
    let registry = Registry::new();
    let app = app(&registry);
    for id in 0..3 {
        assert_eq!(
            request(&app, "GET", &format!("/users/{id}"), "").status(),
            200
        );
    }
    assert_eq!(request(&app, "GET", "/users/x", "").status(), 400);
    assert_eq!(request(&app, "POST", "/fail", "").status(), 500);
    assert_eq!(request(&app, "GET", "/nowhere", "").status(), 404);
    assert_eq!(request(&app, "BREW", "/users/1", "").status(), 405);

    let resp = request(
        &app,
        "GET",
        "/metrics",
        "Accept: application/openmetrics-text;version=1.0.0,text/plain;q=0.5\r\n",
    );
    assert_eq!(resp.status(), 200);
    assert_eq!(
        header(&resp, "content-type"),
        Some("application/openmetrics-text; version=1.0.0; charset=utf-8")
    );
    let text = body(&resp);
    assert!(text.ends_with("# EOF\n"), "{text}");
    assert!(
        text.contains("# TYPE http_server_request_duration_seconds histogram\n"),
        "{text}"
    );
    let count = |method: &str, route: &str, status: &str| {
        line_value(
            &text,
            &format!(
                "http_server_request_duration_seconds_count{{http_request_method=\"{method}\",\
                 http_route=\"{route}\",http_response_status_code=\"{status}\"}}"
            ),
        )
    };
    assert_eq!(count("GET", "/users/{id}", "200"), Some(3), "{text}");
    assert_eq!(count("GET", "/users/{id}", "400"), Some(1), "{text}");
    assert_eq!(count("POST", "/fail", "500"), Some(1), "{text}");
    // No route matched: no route label value; an unknown method is _OTHER.
    assert_eq!(count("GET", "", "404"), Some(1), "{text}");
    assert_eq!(count("_OTHER", "", "405"), Some(1), "{text}");
    assert!(!text.contains("BREW"), "{text}");
}

#[test]
fn scrapers_without_openmetrics_get_the_older_text_format() {
    let registry = Registry::new();
    registry.counter("jobs_total", "Jobs.", &[]).inc();
    let app = app(&registry);
    let resp = request(&app, "GET", "/metrics", "");
    assert_eq!(
        header(&resp, "content-type"),
        Some("text/plain; version=0.0.4; charset=utf-8")
    );
    let text = body(&resp);
    assert!(
        text.contains("# TYPE jobs_total counter\njobs_total 1\n")
            || text.contains("# TYPE jobs_total counter\n# HELP jobs_total Jobs.\njobs_total 1\n"),
        "{text}"
    );
    assert!(!text.contains("# EOF"), "{text}");
}

#[test]
fn two_workers_apps_count_into_one_family() {
    let registry = Registry::new();
    let rt = giong::Builder::new().workers(2).build().unwrap();
    let reg = registry.clone();
    rt.run(move |_| {
        let registry = reg.clone();
        async move {
            let app = app(&registry);
            for _ in 0..50 {
                let req = Request::from_bytes(b"GET /users/7 HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
                assert_eq!(app.handle(req).await.status(), 200);
            }
        }
    })
    .unwrap();
    let text = registry.encode();
    assert_eq!(
        line_value(
            &text,
            "http_server_request_duration_seconds_count{http_request_method=\"GET\",\
             http_route=\"/users/{id}\",http_response_status_code=\"200\"}"
        ),
        Some(100),
        "{text}"
    );
    assert_eq!(
        text.matches("# TYPE http_server_request_duration_seconds")
            .count(),
        1
    );
}

#[test]
#[should_panic(expected = "GIONG-E0300")]
fn buckets_that_break_the_rules_panic_when_the_middleware_is_made() {
    let _ = Metrics::new(&Registry::new()).buckets(&[1.0, 0.1]);
}

#[test]
fn other_buckets_for_the_same_family_fail_the_request_with_the_code() {
    let registry = Registry::new();
    let a = Router::new()
        .get("/users/{id}", user)
        .layer(Metrics::new(&registry))
        .build(());
    let b = Router::new()
        .get("/users/{id}", user)
        .layer(Metrics::new(&registry).buckets(&[0.1, 1.0]))
        .build(());
    assert_eq!(request(&a, "GET", "/users/1", "").status(), 200);
    let resp = request(&b, "GET", "/users/1", "");
    assert_eq!(resp.status(), 500);
}
