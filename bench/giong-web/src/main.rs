//! The benchmark routes on giong-web: the same handlers as bench/axum, with
//! routing, path and query parameters and serde JSON.
//!
//! MIDDLEWARE=1 adds request ids, gzip and a timeout, as bench/axum does
//! with tower-http's equivalents. TRACE=1 turns request tracing on
//! (`Handle::set_request_tracing`), to measure what it costs
//! (bench/request-tracing.sh). `BENCH_HOST` (default 127.0.0.1) lets a load
//! generator on another machine reach it. Built with `--features fast-gzip`,
//! the gzip of small bodies goes through libdeflate
//! (bench/results/web-fast-gzip). `GIONG_WORKERS=N` runs N workers instead of
//! one per CPU, `RING_ENTRIES=N` gives each an io_uring of another size, and
//! `MAX_CONNECTIONS=N` replaces the server's limit
//! (bench/results/idle-rest).
use std::hint::black_box;
use std::time::Duration;

use giong::net::TcpListener;
use giong_web::middleware::{Compression, RequestId, Timeout};
use giong_web::{json, Error, Req, Response, Router, Server};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
struct Msg {
    message: &'static str,
}

#[derive(Serialize)]
struct User {
    id: u32,
    name: String,
    email: String,
    active: bool,
    score: f64,
}

#[derive(Deserialize)]
struct N {
    n: Option<u32>,
}

fn fib(n: u32) -> u64 {
    if n < 2 { n as u64 } else { fib(n - 1) + fib(n - 2) }
}

fn make_user(i: u32) -> User {
    User {
        id: i,
        name: format!("User {i}"),
        email: format!("user{i}@example.com"),
        active: i % 2 == 0,
        score: i as f64 * 1.5,
    }
}

async fn hello(_req: Req) -> Result<Response, Error> {
    json(200, &Msg { message: "Hello, World!" })
}

async fn users(_req: Req) -> Result<Response, Error> {
    let list: Vec<User> = (0..100).map(make_user).collect();
    json(200, &list)
}

async fn user(req: Req) -> Result<Response, Error> {
    let id: u32 = req.param("id")?;
    json(200, &make_user(id))
}

async fn compute(req: Req) -> Result<Response, Error> {
    let q: N = req.query()?;
    let n = black_box(q.n.unwrap_or(25).min(40));
    json(200, &serde_json::json!({ "result": fib(n) }))
}

/// The number in environment variable `name`, if it is set to one.
fn number(name: &str) -> Option<usize> {
    std::env::var(name).ok()?.parse().ok()
}

fn main() -> std::io::Result<()> {
    let middleware = std::env::var_os("MIDDLEWARE").is_some();
    // GIONG_WORKERS=N: N workers instead of one per CPU (bench/vs-node.sh
    // compares one worker with one Node process).
    let mut builder = giong::Builder::new();
    if let Some(n) = number("GIONG_WORKERS") {
        builder = builder.workers(n);
    }
    if let Some(n) = number("RING_ENTRIES") {
        builder = builder.ring_entries(n as u32);
    }
    let rt = builder
        .shutdown_on_signals(true)
        .shutdown_grace(Duration::from_secs(5))
        .build()?;
    if std::env::var_os("TRACE").is_some() {
        rt.handle().set_request_tracing(true);
    }
    rt.run(move |_| async move {
            let mut router = Router::new()
                .get("/json", hello)
                .get("/users", users)
                .get("/users/{id}", user)
                .get("/compute", compute);
            if middleware {
                router = router
                    .layer(RequestId::new())
                    .layer(Compression::new())
                    .layer(Timeout::new(Duration::from_secs(10)));
            }
            let host = std::env::var("BENCH_HOST").unwrap_or_else(|_| "127.0.0.1".into());
            let listener = TcpListener::bind(format!("{host}:3011")).expect("bind");
            let mut server = Server::new();
            if let Some(n) = number("MAX_CONNECTIONS") {
                server = server.max_connections(n);
            }
            server.serve(listener, router.build(())).await;
        })
}
