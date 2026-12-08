//! `middleware::RateLimit`: counted by address and by key, the 429 and its
//! header fields, one table per name shared by every worker.

use std::net::SocketAddr;
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use giong_web::middleware::RateLimit;
use giong_web::{App, Error, Req, Request, Response, Router};

async fn ok(_: Req) -> Result<Response, Error> {
    Ok(Response::text("ok"))
}

fn get(app: &App, path: &str, peer: Option<&str>, headers: &[(&str, &str)]) -> Response {
    let mut raw = format!("GET {path} HTTP/1.1\r\nHost: t\r\n");
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    raw.push_str("\r\n");
    let mut req = Request::from_bytes(raw.as_bytes()).unwrap();
    if let Some(peer) = peer {
        req = req.with_peer_addr(peer.parse::<SocketAddr>().unwrap());
    }
    giong::block_on(app.handle(req))
}

fn header(resp: &Response, name: &str) -> Option<String> {
    resp.headers()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.to_owned())
}

fn code(resp: &Response) -> String {
    let body = String::from_utf8_lossy(resp.body_bytes()).into_owned();
    body.split("\"code\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("")
        .to_owned()
}

#[test]
fn a_client_over_its_limit_gets_429_with_the_header_fields() {
    let app = Router::new()
        .get("/", ok)
        .layer(RateLimit::per_ip("it-ip", 3, Duration::from_secs(60)))
        .build(());
    let a = Some("192.0.2.1:5000");
    for left in [2, 1, 0] {
        let resp = get(&app, "/", a, &[]);
        assert_eq!(resp.status(), 200);
        let field = header(&resp, "RateLimit").unwrap();
        assert!(
            field.starts_with(&format!("\"it-ip\";a={left};w=")),
            "{field}"
        );
    }
    let resp = get(&app, "/", a, &[]);
    assert_eq!((resp.status(), code(&resp).as_str()), (429, "GIONG-E1216"));
    // One request every 20 s: the next one passes in 20 s.
    assert_eq!(header(&resp, "Retry-After").as_deref(), Some("20"));
    assert_eq!(
        header(&resp, "RateLimit-Policy").as_deref(),
        Some("\"it-ip\";q=3;w=60")
    );
    assert_eq!(
        header(&resp, "RateLimit").as_deref(),
        Some("\"it-ip\";a=0;w=20")
    );
    // Another port of the same address is the same client; another address
    // and another IPv6 /64 are not.
    assert_eq!(get(&app, "/", Some("192.0.2.1:6000"), &[]).status(), 429);
    assert_eq!(get(&app, "/", Some("192.0.2.2:5000"), &[]).status(), 200);
    for _ in 0..3 {
        assert_eq!(
            get(&app, "/", Some("[2001:db8:0:1::1]:1"), &[]).status(),
            200
        );
    }
    assert_eq!(
        get(&app, "/", Some("[2001:db8:0:1::2]:1"), &[]).status(),
        429
    );
    assert_eq!(
        get(&app, "/", Some("[2001:db8:0:2::1]:1"), &[]).status(),
        200
    );
    // No address (a Unix socket): not counted, no field.
    for _ in 0..5 {
        let resp = get(&app, "/", None, &[]);
        assert_eq!(resp.status(), 200);
        assert_eq!(header(&resp, "RateLimit"), None);
    }
}

#[test]
fn keys_come_from_the_request() {
    let app = Router::new()
        .get("/", ok)
        .layer(RateLimit::per_key(
            "it-key",
            1,
            Duration::from_secs(10),
            |req: &Req| req.header_str("x-api-key").map(str::to_owned),
        ))
        .build(());
    let peer = Some("192.0.2.9:1");
    assert_eq!(
        get(&app, "/", peer, &[("x-api-key", "alpha")]).status(),
        200
    );
    let resp = get(&app, "/", peer, &[("x-api-key", "alpha")]);
    assert_eq!((resp.status(), code(&resp).as_str()), (429, "GIONG-E1216"));
    assert_eq!(header(&resp, "Retry-After").as_deref(), Some("10"));
    assert_eq!(get(&app, "/", peer, &[("x-api-key", "beta")]).status(), 200);
    // Without a key: not counted.
    for _ in 0..3 {
        assert_eq!(get(&app, "/", peer, &[]).status(), 200);
    }
}

#[test]
fn routers_of_one_name_share_the_count() {
    let make = || {
        Router::new()
            .get("/", ok)
            .layer(RateLimit::per_ip("it-shared", 2, Duration::from_secs(60)).burst(2))
            .build(())
    };
    let (one, two) = (make(), make());
    let peer = Some("198.51.100.4:1");
    assert_eq!(get(&one, "/", peer, &[]).status(), 200);
    assert_eq!(get(&two, "/", peer, &[]).status(), 200);
    assert_eq!(get(&one, "/", peer, &[]).status(), 429);
    assert_eq!(get(&two, "/", peer, &[]).status(), 429);
}

/// Two workers, each with its own router, counting the same client at
/// the same time: one table, so exactly the limit passes in all.
#[test]
fn every_worker_counts_into_one_table() {
    let rt = giong::Builder::new().workers(2).build().unwrap();
    let statuses = Arc::new(Mutex::new(Vec::new()));
    let s = statuses.clone();
    // Both routers are built before either counts: a table lasts as long as
    // a RateLimit of its name.
    let built = Arc::new(Barrier::new(2));
    rt.run(move |_| {
        let (s, built) = (s.clone(), built.clone());
        async move {
            let app = Router::new()
                .get("/", ok)
                .layer(RateLimit::per_ip("it-workers", 10, Duration::from_secs(60)))
                .build(());
            built.wait();
            for _ in 0..10 {
                let req = Request::from_bytes(b"GET / HTTP/1.1\r\nHost: t\r\n\r\n")
                    .unwrap()
                    .with_peer_addr("203.0.113.5:1".parse().unwrap());
                let status = app.handle(req).await.status();
                s.lock().unwrap().push(status);
                giong::yield_now().await;
            }
        }
    })
    .unwrap();
    let statuses = statuses.lock().unwrap();
    let passed = statuses.iter().filter(|s| **s == 200).count();
    let refused = statuses.iter().filter(|s| **s == 429).count();
    assert_eq!((passed, refused), (10, 10), "{statuses:?}");
}
