//! `giong bench` against servers that misbehave in the ways real ones do:
//! a stall, `Connection: close`, chunked bodies, big bodies, silence,
//! garbage. The numbers it prints are what people paste into PRs and K's
//! no-regression rule rests on, so a wrong number is a bug even when the
//! command "works". The builder's own tests (tests/bench.rs) cover the happy
//! paths and `--against`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use giong_json::Value;

use crate::harness::*;

/// How a test server answers one request; `n` counts requests from 0.
type Answer = dyn Fn(u64, &mut TcpStream) -> std::io::Result<bool> + Send + Sync;

/// A keep-alive HTTP/1.1 server on a free loopback port. `answer` writes the
/// response and returns whether to keep the connection.
fn serve(answer: Arc<Answer>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let count = Arc::new(AtomicU64::new(0));
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { return };
            let (answer, count) = (answer.clone(), count.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let mut got = Vec::new();
                loop {
                    while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut buf) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => got.extend_from_slice(&buf[..n]),
                        }
                    }
                    let end = got.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                    got.drain(..end);
                    let n = count.fetch_add(1, Ordering::Relaxed);
                    match answer(n, &mut s) {
                        Ok(true) => {}
                        _ => return,
                    }
                }
            });
        }
    });
    format!("http://127.0.0.1:{port}/")
}

const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

fn bench(url: &str, extra: &[&str], timeout: Duration) -> (Out, Value) {
    let dir = TempDir::new("bench");
    let mut run = giong(["bench", url]);
    for a in extra {
        run = run.arg(*a);
    }
    let out = run.arg("--json").dir(dir.path()).timeout(timeout).run();
    let v = out.report("bench");
    (out, v)
}

fn round(v: &Value) -> &Value {
    &v["data"]["rounds"][0]
}

fn us(v: &Value, k: &str) -> f64 {
    v[k].as_f64()
        .unwrap_or_else(|| panic!("no number {k} in {v}"))
}

/// The point of a fixed rate: a one-second stall is charged to every
/// request that was due during it, not only to the one that hit it.
#[test]
fn a_stall_is_charged_to_every_request_that_waited() {
    if !has_command("bench") {
        return;
    }
    let started = Arc::new(std::sync::OnceLock::<Instant>::new());
    let url = serve(Arc::new(move |_, s: &mut TcpStream| {
        let t0 = *started.get_or_init(Instant::now);
        // Once, about a second in, every connection stalls for a second.
        let e = t0.elapsed();
        if e > Duration::from_millis(1000) && e < Duration::from_millis(1100) {
            std::thread::sleep(Duration::from_millis(1000));
        }
        s.write_all(OK).map(|()| true)
    }));
    let (out, v) = bench(
        &url,
        &[
            "--rate",
            "200",
            "--conns",
            "8",
            "--duration",
            "3",
            "--warmup",
            "0",
        ],
        Duration::from_secs(60),
    );
    let r = round(&v);
    // About 200 requests were due in the stall: well over 1% of 600, so the
    // p99 must show it. A tool that measures from send time reports ~0.1 ms.
    assert!(
        us(r, "p99_us") >= 300_000.0,
        "p99 {} µs hides a 1 s stall\n{}",
        r["p99_us"],
        out.dump()
    );
    assert!(
        r["answered"].as_u64().unwrap() >= 550,
        "requests due in the stall were dropped from the count\n{}",
        out.dump()
    );
}

#[test]
fn a_fixed_delay_is_measured_as_that_delay() {
    if !has_command("bench") {
        return;
    }
    // The handler times its own sleep: on a starved machine the 20 ms sleep
    // itself overruns, and then no latency bound can judge giong bench.
    let sleeps_us = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let sleeps = Arc::clone(&sleeps_us);
    let url = serve(Arc::new(move |_, s: &mut TcpStream| {
        let t = Instant::now();
        std::thread::sleep(Duration::from_millis(20));
        sleeps.lock().unwrap().push(t.elapsed().as_micros() as u64);
        s.write_all(OK).map(|()| true)
    }));
    let (out, v) = bench(
        &url,
        &[
            "--rate",
            "50",
            "--conns",
            "4",
            "--duration",
            "2",
            "--warmup",
            "0.2",
        ],
        Duration::from_secs(60),
    );
    let r = round(&v);
    let p50 = us(r, "p50_us");
    assert!(
        p50 >= 19_000.0,
        "p50 {p50} µs for a 20 ms handler\n{}",
        out.dump()
    );
    assert_eq!(r["failed"], 0, "{}", out.dump());
    // The upper bound needs a machine that keeps time: none of the handler's
    // sleeps took twice as long as asked (past that, connections fall behind
    // their schedule and latency from the due time rightly grows), and giong
    // bench did not report its own generator late (GIONG-E5062).
    let mut sleeps = sleeps_us.lock().unwrap().clone();
    sleeps.sort_unstable();
    let slowest = sleeps.last().copied().unwrap_or(0);
    let median = sleeps.get(sleeps.len() / 2).copied().unwrap_or(0);
    let lagged = v["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|f| f["code"] == "GIONG-E5062");
    let timing = format!(
        "the handler's 20 ms sleeps: median {median} µs, slowest {slowest} µs, {} of them; \
         generator lag reported: {lagged}",
        sleeps.len()
    );
    if lagged || slowest >= 40_000 {
        eprintln!(
            "a_fixed_delay_is_measured_as_that_delay: this machine does not keep time \
             ({timing}); upper bound not checked (p50 {p50} µs)"
        );
        return;
    }
    assert!(
        p50 < 60_000.0,
        "p50 {p50} µs for a 20 ms handler ({timing})\n{}",
        out.dump()
    );
}

#[test]
fn connection_close_answers_are_not_failures() {
    if !has_command("bench") {
        return;
    }
    let url = serve(Arc::new(|_, s: &mut TcpStream| {
        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")?;
        Ok(false)
    }));
    let (out, v) = bench(
        &url,
        &[
            "--rate",
            "200",
            "--conns",
            "4",
            "--duration",
            "1",
            "--warmup",
            "0",
        ],
        Duration::from_secs(60),
    );
    let r = round(&v);
    assert_eq!(r["failed"], 0, "{}", out.dump());
    assert!(r["answered"].as_u64().unwrap() >= 190, "{}", out.dump());
}

#[test]
fn chunked_and_big_bodies_are_read_whole() {
    if !has_command("bench") {
        return;
    }
    let chunked = serve(Arc::new(|_, s: &mut TcpStream| {
        s.write_all(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
        )
        .map(|()| true)
    }));
    let big_body = Arc::new(vec![b'x'; 1 << 20]);
    let big = serve(Arc::new(move |_, s: &mut TcpStream| {
        s.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                big_body.len()
            )
            .as_bytes(),
        )?;
        s.write_all(&big_body).map(|()| true)
    }));
    for url in [chunked, big] {
        let (out, v) = bench(
            &url,
            &[
                "--rate",
                "100",
                "--conns",
                "2",
                "--duration",
                "1",
                "--warmup",
                "0",
            ],
            Duration::from_secs(60),
        );
        let r = round(&v);
        assert_eq!(r["failed"], 0, "{url}\n{}", out.dump());
        assert!(
            r["answered"].as_u64().unwrap() >= 95,
            "{url}\n{}",
            out.dump()
        );
    }
}

/// A server that accepts and never answers must end the run with failures
/// (or a coded failure), within the duration plus a bounded wait: the
/// loadgen promises "warmup plus duration, plus up to `timeout`".
#[test]
fn a_silent_server_does_not_hang_the_run() {
    if !has_command("bench") {
        return;
    }
    let url = serve(Arc::new(|_, _s: &mut TcpStream| {
        std::thread::sleep(Duration::from_secs(3600));
        Ok(false)
    }));
    let (out, v) = bench(
        &url,
        &[
            "--rate",
            "50",
            "--conns",
            "2",
            "--duration",
            "1",
            "--warmup",
            "0",
        ],
        Duration::from_secs(90),
    );
    assert_ne!(
        out.code(),
        0,
        "a server that never answers measured fine\n{}",
        out.dump()
    );
    assert!(
        v.get("error").is_some()
            || v["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["severity"] == "error"),
        "{}",
        out.dump()
    );
}

#[test]
fn garbage_answers_are_failures_not_a_crash() {
    if !has_command("bench") {
        return;
    }
    let url = serve(Arc::new(|_, s: &mut TcpStream| {
        s.write_all(b"this is not http\n")?;
        Ok(false)
    }));
    let (out, _v) = bench(
        &url,
        &[
            "--rate",
            "50",
            "--conns",
            "2",
            "--duration",
            "1",
            "--warmup",
            "0",
        ],
        Duration::from_secs(60),
    );
    assert_ne!(out.code(), 0, "{}", out.dump());
    assert!(!out.stderr.contains("panicked"), "{}", out.dump());
}

#[test]
fn an_unreachable_url_fails_fast_with_a_code() {
    if !has_command("bench") {
        return;
    }
    // A port nothing listens on. It stays bound without listening for the
    // whole test, so a connection is refused and no other test of this run
    // gets the same port from bind(0) and serves on it (one did: giong
    // dev's tests free and bind their service's port again, and on Windows,
    // where the port used to be freed at once, #602).
    let held = {
        use socket2::{Domain, Socket, Type};
        let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        s.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
            .unwrap();
        s
    };
    let port = held.local_addr().unwrap().as_socket().unwrap().port();
    let url = format!("http://127.0.0.1:{port}/");
    let (out, v) = bench(&url, &["--duration", "1"], Duration::from_secs(30));
    out.expect_code(2);
    assert_eq!(v["error"]["code"], "GIONG-E5060", "{}", out.dump());
    assert!(
        out.elapsed < Duration::from_secs(15),
        "took {:?}",
        out.elapsed
    );
    drop(held);
}

/// Values that make no sense are usage errors, before any load is sent; a
/// value that is accepted must not make the run endless.
#[test]
fn nonsense_flag_values_are_refused() {
    if !has_command("bench") {
        return;
    }
    let url = serve(Arc::new(|_, s: &mut TcpStream| {
        s.write_all(OK).map(|()| true)
    }));
    for bad in [
        // `--rate 0` means max, on purpose (a unit test of bench.rs says so).
        &["--rate", "-5"][..],
        &["--rate", "NaN"],
        &["--rate", "inf"],
        &["--duration", "0"],
        &["--duration", "-1"],
        &["--duration", "inf"],
        &["--duration", "1e300"],
        &["--warmup", "-1"],
        &["--warmup", "NaN"],
        &["--conns", "0"],
        &["--conns", "-1"],
        &["--conns", "99999999"],
    ] {
        let (out, v) = bench(&url, bad, Duration::from_secs(20));
        assert_eq!(out.code(), 2, "{bad:?} was accepted\n{}", out.dump());
        assert_eq!(v["error"]["code"], "GIONG-E5000", "{bad:?}\n{}", out.dump());
    }
}

/// A service with the routes `giong bench` has to choose from, on the
/// standard library: `/health` answers with the status in `E2E_HEALTH`, else
/// 404 as `/` does, and its giong-mcp (a Unix socket in `GIONG_MCP`) lists a
/// route that changes something, one with a parameter, one that fails and one
/// that answers. It prints every request, so a test can count them in the log.
const ROUTED: &str = r##"use std::io::{Read, Write};
const ROUTES: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"structuredContent":{"apps":[{"workers":[0],"routes":[
    {"method":"POST","pattern":"/items","params":[],"catch_all":false,"added_at":"src/main.rs:1"},
    {"method":"GET","pattern":"/items/{id}","params":["id"],"catch_all":false,"added_at":"src/main.rs:2"},
    {"method":"GET","pattern":"/broken","params":[],"catch_all":false,"added_at":"src/main.rs:3"},
    {"method":"GET","pattern":"/items","params":[],"catch_all":false,"added_at":"src/main.rs:4"}]}]}}}"#;
/// Reads one request, its body included, and answers it.
fn answer(s: &mut (impl Read + Write)) {
    let (mut buf, mut got) = ([0u8; 4096], Vec::new());
    let line = loop {
        let text = String::from_utf8_lossy(&got).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head.lines().find_map(|l| l.strip_prefix("Content-Length: "));
            if body.len() >= length.map_or(0, |n| n.parse().unwrap()) {
                break head.lines().next().unwrap().to_string();
            }
        }
        match s.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => got.extend_from_slice(&buf[..n]),
        }
    };
    println!("request {line}");
    let health = std::env::var("E2E_HEALTH").map_or(404, |status| status.parse().unwrap());
    let (status, body) = match line.trim_end_matches(" HTTP/1.1") {
        "POST /mcp" => (200, ROUTES),
        "GET /health" => (health, "up"),
        "GET /items" => (200, "[]"),
        "GET /broken" => (500, "boom"),
        _ => (404, "no such route"),
    };
    let _ = write!(
        s,
        "HTTP/1.1 {status} x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}
fn main() {
    #[cfg(unix)]
    if let Some(path) = std::env::var("GIONG_MCP").ok().and_then(|v| v.strip_prefix("unix:").map(String::from)) {
        let l = std::os::unix::net::UnixListener::bind(path).unwrap();
        std::thread::spawn(move || l.incoming().flatten().for_each(|mut s| answer(&mut s)));
    }
    let l = std::net::TcpListener::bind(std::env::var("LISTEN").unwrap()).unwrap();
    for mut s in l.incoming().flatten() {
        std::thread::spawn(move || answer(&mut s));
    }
}
"##;

/// `giong bench` in the project of [`ROUTED`], with a short light load.
fn bench_project(dir: &TempDir, extra: &[&str], health: bool) -> (Out, Value) {
    bench_project_at(dir, "", extra, health)
}

/// [`bench_project`], said in the directory `at` of it.
fn bench_project_at(dir: &TempDir, at: &str, extra: &[&str], health: bool) -> (Out, Value) {
    bench_in(&dir.join(at), extra, if health { 200 } else { 404 })
}

/// The same in `dir`, where `/health` answers with the status `health`.
fn bench_in(dir: &std::path::Path, extra: &[&str], health: u16) -> (Out, Value) {
    let mut run = giong(["bench", "--conns", "2", "--warmup", "0"]);
    for a in ["--rate", "50", "--duration", "0.3", "--json"]
        .iter()
        .chain(extra)
    {
        run = run.arg(*a);
    }
    let out = run
        .dir(dir)
        .env("E2E_HEALTH", health.to_string())
        .env("GIONG_HOME", dir.join("home"))
        .timeout(Duration::from_secs(300))
        .run();
    let v = out.report("bench");
    (out, v)
}

/// `giong bench` in a project fresh from `giong new` built for a minute,
/// measured 173,675 answers of 404 on `/` and gave up. It measures /health
/// now, else `/`. A route that nobody named gets no request at all: one of
/// them may call somebody else's service, which the load would reach.
#[test]
fn without_a_path_health_or_the_root_is_measured_and_nothing_else() {
    if !toolchain("without_a_path_health_or_the_root_is_measured_and_nothing_else") {
        return;
    }
    let dir = TempDir::new("bench-path");
    new_package(&dir, "routed", "");
    dir.write("src/main.rs", ROUTED);
    let notes = |v: &Value| v["data"]["notes"].to_string();
    // The lines of the requests in the log, without those for the routes.
    let requests = || {
        let log = dir.read(".giong/bench/service.log");
        let lines = log.lines().filter_map(|l| l.strip_prefix("request "));
        let mut lines: Vec<String> = lines
            .filter(|l| !l.contains("/mcp"))
            .map(|l| l.trim_end_matches(" HTTP/1.1").to_string())
            .collect();
        lines.sort();
        lines.dedup();
        lines
    };

    let (out, v) = bench_project(&dir, &[], true);
    out.expect_code(0);
    assert_eq!(v["data"]["path"], "/health", "{}", out.dump());
    assert!(notes(&v).contains("measured /health, because no path was given"));

    // Neither answers with success, and a redirect is none: the load would
    // measure how fast the service sends clients elsewhere.
    for status in [404, 301] {
        let (out, v) = bench_in(dir.path(), &[], status);
        out.expect_code(2);
        assert_eq!(v["error"]["code"], "GIONG-E5063", "{}", out.dump());
        let what = v["error"]["message"].as_str().unwrap();
        assert!(what.contains(&format!("/health {status}, / 404")), "{what}");
        assert_eq!(requests(), ["GET /", "GET /health"], "{}", out.dump());
        // Its GET routes, as --path takes them.
        let fix = v["error"]["fix"].as_str().unwrap();
        assert!(fix.contains("--path"), "{fix}");
        // giong bench asks the service for them on a Unix socket.
        #[cfg(unix)]
        assert!(
            fix.ends_with("GET routes of the service: /broken, /items, /items/1"),
            "{fix}"
        );
    }
    let left = std::fs::read_dir(dir.join(".giong")).unwrap().flatten();
    let sockets = left.filter(|e| e.file_name().to_string_lossy().ends_with(".sock"));
    assert_eq!(sockets.count(), 0, "the socket of the routes stayed");

    // A service that does not tell its routes: the refusal says what does.
    dir.write("src/main.rs", &ROUTED.replace("GIONG_MCP", "NO_MCP"));
    let (out, v) = bench_project(&dir, &[], false);
    out.expect_code(2);
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("giong routes lists"), "{fix}");

    // One that changes something goes to `/` alone.
    let (out, _) = bench_project(&dir, &["--data", "{}"], true);
    out.expect_code(2);
    assert_eq!(requests(), ["POST /"], "{}", out.dump());

    // A path the user names is the one measured, whatever else would answer.
    let (out, v) = bench_project(&dir, &["--path", "/items"], true);
    out.expect_code(0);
    assert_eq!(v["data"]["path"], "/items", "{}", out.dump());
    assert!(!notes(&v).contains("no path was given"));
}

/// A project with nothing to measure is told so before it is built: a worker
/// was built for a minute and waited for another, and a gRPC service built
/// for two. The sources here do not compile, so a build would be told.
#[test]
fn a_project_that_takes_no_http_is_refused_before_it_is_built() {
    if !toolchain("a_project_that_takes_no_http_is_refused_before_it_is_built") {
        return;
    }
    let dir = TempDir::new("bench-none");
    new_package(&dir, "jobs", "");
    dir.write("src/main.rs", "fn main() { this_does_not_compile }\n");
    let refused = |extra: &[&str], code: &str, says: &str| {
        let (out, v) = bench_project(&dir, extra, false);
        assert_ne!(out.code(), 0, "{}", out.dump());
        assert_eq!(v["error"]["code"], code, "{}", out.dump());
        assert!(v["error"].to_string().contains(says), "{}", out.dump());
    };
    refused(&[], "GIONG-E5060", "nothing in this project listens");
    assert!(!dir.join("target/release").exists(), "it was built");
    // A path that somebody named answers, whatever the project looks like.
    refused(&["--path", "/x"], "GIONG-E5002", "this_does_not_compile");
    refused(&[], "GIONG-E5060", "--path");
    // It may listen: that is seen once it runs.
    dir.write(
        "src/main.rs",
        "fn main() { std::env::var(\"LISTEN\"); this_does_not_compile }\n",
    );
    refused(&[], "GIONG-E5002", "this_does_not_compile");

    dir.write(
        "grpc/Cargo.toml",
        "[package]\nname = \"giong-grpc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    dir.write("grpc/src/lib.rs", "");
    new_package(
        &dir,
        "rpc",
        "[dependencies]\ngiong-grpc = { path = \"grpc\" }\n",
    );
    dir.write(
        "src/main.rs",
        "use giong_grpc::{Code, Server};\nfn main() { \"LISTEN\" }\n",
    );
    refused(&[], "GIONG-E5063", "ghz");
    // giong-web answers plain HTTP, beside gRPC and without a word of LISTEN.
    dir.write(
        "web/Cargo.toml",
        "[package]\nname = \"giong-web\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    dir.write("web/src/lib.rs", "");
    let web = "giong-web = { path = \"web\" }\n";
    let grpc = "giong-grpc = { path = \"grpc\" }\n";
    for (name, dependencies) in [("web", web.to_string()), ("both", format!("{web}{grpc}"))] {
        new_package(&dir, name, &format!("[dependencies]\n{dependencies}"));
        dir.write(
            "src/main.rs",
            "use giong_grpc::Server;\nfn main() { this_does_not_compile }\n",
        );
        refused(&[], "GIONG-E5002", "cargo build --release failed");
    }
    // One that only calls such a service may answer plain HTTP.
    new_package(&dir, "rpc", &format!("[dependencies]\n{grpc}"));
    dir.write(
        "src/main.rs",
        "use giong_grpc::Channel;\nfn main() { \"LISTEN\"; this_does_not_compile }\n",
    );
    refused(&[], "GIONG-E5002", "cargo build --release failed");
}

/// The address may be read in code of the same owner outside the workspace,
/// which a dependency by path names: such a project is built and asked.
#[test]
fn a_service_that_listens_in_a_crate_outside_the_workspace_is_measured() {
    if !toolchain("a_service_that_listens_in_a_crate_outside_the_workspace_is_measured") {
        return;
    }
    let dir = TempDir::new("bench-outside");
    dir.write(
        "kit/Cargo.toml",
        "[package]\nname = \"kit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    dir.write(
        "kit/src/lib.rs",
        &ROUTED.replace("fn main() {", "pub fn serve() {"),
    );
    dir.write(
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nkit = { path = \"../kit\" }\n\n[workspace]\n",
    );
    dir.write("app/src/main.rs", "fn main() {\n    kit::serve()\n}\n");
    let app = dir.join("app");
    let (out, v) = bench_in(&app, &[], 200);
    out.expect_code(0);
    assert_eq!(v["data"]["path"], "/health", "{}", out.dump());
}

/// A path the service refuses is known after one answer: it was found out
/// after the probe's three seconds of load, or the whole first round.
#[test]
fn a_path_the_service_refuses_gets_no_load() {
    if !toolchain("a_path_the_service_refuses_gets_no_load") {
        return;
    }
    let dir = TempDir::new("bench-refused");
    new_package(&dir, "routed", "");
    dir.write("src/main.rs", ROUTED);
    let (out, v) = bench_project(&dir, &["--path", "/nope"], true);
    out.expect_code(2);
    assert_eq!(v["error"]["code"], "GIONG-E5063", "{}", out.dump());
    let what = v["error"]["message"].as_str().unwrap();
    assert!(what.contains("GET /nope answered 404"), "{what}");
    let log = dir.read(".giong/bench/service.log");
    let sent = log.matches("request GET /nope").count();
    assert!((1..=5).contains(&sent), "{sent} requests were sent\n{log}");
}

/// The service runs where `giong dev` runs it, at the root of the workspace,
/// also when the command is said deeper: a relative path in its settings
/// (`sqlite:data/app.db`) then names the same file. Said in `src/`, it made a
/// new database there.
#[test]
fn the_service_runs_at_the_root_of_the_workspace() {
    if !toolchain("the_service_runs_at_the_root_of_the_workspace") {
        return;
    }
    let dir = TempDir::new("bench-where");
    dir.write("Cargo.toml", "[workspace]\nmembers = [\"routed\"]\n");
    dir.write(
        "routed/Cargo.toml",
        "[package]\nname = \"routed\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let marks = "fn main() {\n    std::fs::write(\"ran-here\", \"\").unwrap();";
    dir.write("routed/src/main.rs", &ROUTED.replace("fn main() {", marks));
    let (out, v) = bench_project_at(&dir, "routed/src", &["--path", "/items"], true);
    out.expect_code(0);
    assert_eq!(v["data"]["path"], "/items", "{}", out.dump());
    assert!(dir.join("ran-here").is_file(), "{}", out.dump());
    assert!(!dir.join("routed/src/ran-here").exists());
}

/// With `--against`, both builds answer the request before any load, one after
/// the other: the first was asked twice and the second not at all. The
/// service has a second address of its own, which two at once cannot bind.
#[test]
fn both_builds_answer_before_the_load() {
    let git = |args: &[&str], dir: &std::path::Path| {
        let mut git = std::process::Command::new("git");
        git.args(args).current_dir(dir).output()
    };
    let here = std::path::Path::new(".");
    if !toolchain("both_builds_answer_before_the_load") || git(&["--version"], here).is_err() {
        return;
    }
    let dir = TempDir::new("bench-both");
    new_package(&dir, "routed", "");
    let alone = format!(
        "fn main() {{\n    let _alone = std::net::TcpListener::bind(\"127.0.0.1:{}\").unwrap();",
        free_port()
    );
    let source = ROUTED.replace("fn main() {", &alone);
    dir.write("src/main.rs", &source);
    dir.write(".gitignore", "target\n.giong\nhome\n");
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "v1",
        ],
    ] {
        let done = git(args, dir.path()).unwrap();
        assert!(done.status.success(), "git {args:?}: {done:?}");
    }
    let against = ["--against", "HEAD", "--rounds", "1"];
    let (out, v) = bench_project(&dir, &against, true);
    out.expect_code(0);
    assert_eq!(v["data"]["path"], "/health", "{}", out.dump());

    // The change no longer has the route.
    dir.write(
        "src/main.rs",
        &source.replace("GET /items\"", "GET /gone\""),
    );
    let load = [&against[..], &["--path", "/items"]].concat();
    let (out, v) = bench_project(&dir, &load, true);
    out.expect_code(2);
    let what = v["error"]["message"].as_str().unwrap();
    assert!(what.contains("GET /items answered 404"), "{what}");
    assert!(what.contains("no load was sent"), "{what}");
}

/// A service that fails now and then is measured, with its failures counted:
/// the first answer alone does not end the run.
#[test]
fn a_first_answer_that_fails_does_not_end_the_run() {
    let url = serve(Arc::new(|n, s: &mut TcpStream| {
        s.write_all(if n == 0 {
            b"HTTP/1.1 503 x\r\nContent-Length: 0\r\n\r\n"
        } else {
            OK
        })
        .map(|()| true)
    }));
    let load = ["--rate", "50", "--conns", "2", "--duration", "0.3"];
    let (out, v) = bench(&url, &load, Duration::from_secs(60));
    out.expect_code(0);
    assert_eq!(round(&v)["failed"], 0, "{}", out.dump());
}
