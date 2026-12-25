//! The `overview` of a process whose sandbox was sealed
//! (`giong::sandbox::seal`). When the MCP server started before the seal, it
//! says about the process and its limits what it said before; when it started
//! after, it says that it does not know them all. A sealed process stays
//! sealed, so each test runs itself again in a child.

#![cfg(target_os = "linux")]

use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::Command;
use std::time::Duration;

use giong::sandbox::{Layer, LayerState, Sandbox};
use giong_json::{json, Value};
use giong_mcp::{Config, McpServer};

const CHILD: &str = "GIONG_MCP_TEST_SEALED_CHILD";

#[test]
fn the_overview_stays_whole_after_the_seal() {
    in_child("the_overview_stays_whole_after_the_seal", || async {
        started_before().await
    });
}

#[test]
fn a_server_started_after_the_seal_says_what_it_does_not_know() {
    in_child(
        "a_server_started_after_the_seal_says_what_it_does_not_know",
        || async { started_after().await },
    );
}

/// Runs the test `name` again in a child, and `case` there.
fn in_child<F: Future<Output = ()> + 'static>(name: &str, case: fn() -> F) {
    if std::env::var_os(CHILD).is_some() {
        return giong::Builder::new()
            .sandbox(Sandbox::best_effort())
            .build()
            .unwrap()
            .run(move |worker| async move {
                if worker == 0 {
                    case().await;
                    giong::handle().shutdown();
                }
                giong::shutdown_signal().await;
            })
            .unwrap();
    }
    // LeakSanitizer attaches to the process with ptrace, which a sealed
    // process refuses (scripts/check.sh asan).
    let asan = std::env::var("ASAN_OPTIONS").unwrap_or_default();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, "1")
        .env("ASAN_OPTIONS", format!("{asan} detect_leaks=0"))
        .env_remove("GIONG_SANDBOX")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    let passed = out.status.success() && text.contains("1 passed");
    assert!(passed, "{text}\n{err}");
}

async fn seal() {
    let report = giong::sandbox::seal().await.unwrap();
    let seccomp = report.layer(Layer::Seccomp).unwrap();
    assert_eq!(seccomp.state, LayerState::Applied, "{report:?}");
    std::fs::read("/proc/uptime").expect_err("the seal refuses new opens");
}

fn start() -> (McpServer, SocketAddr) {
    let config = Config::tcp("127.0.0.1:0").allow_unauthenticated();
    let server = config.start(&giong::handle()).unwrap();
    let addr = server.local_addr().unwrap();
    (server, addr)
}

async fn started_before() {
    let (_server, addr) = start();
    let ask = || async move { giong::spawn_blocking(move || overview(addr)).await.unwrap() };
    let before = ask().await;
    seal().await;
    let after = ask().await;

    for field in ["uptime_s", "rss_bytes", "threads", "open_fds", "fd_limit"] {
        let figure = after["process"][field].as_f64();
        assert!(figure.is_some_and(|f| f >= 0.0), "{field}: {after}");
    }
    for field in [
        "cpus",
        "cpu_quota",
        "memory_bytes",
        "pids_max",
        "open_files",
    ] {
        assert_eq!(after["limits"][field], before["limits"][field], "{field}");
    }
    let holds = |of: &Value| of["limits"]["pids_current"].is_null();
    assert_eq!(holds(&after), holds(&before), "{after}");
    assert_eq!(after["runtime"], before["runtime"]);
    // One per CPU, or by a quota: nobody has set the number.
    let from = giong::handle().workers_from();
    assert_eq!(after["runtime"]["workers_from"], from);
    assert_ne!(from, "set");
    assert_eq!(after["warnings"], before["warnings"]);
    // Read again each time, not remembered. The two ends of the connection
    // that asks are open too.
    let pairs = || std::os::unix::net::UnixStream::pair().unwrap();
    let more: Vec<_> = (0..50).map(|_| pairs()).collect();
    let open = giong::observe::open_fds().unwrap();
    let told = ask().await["process"]["open_fds"].as_u64().unwrap();
    assert!((open..=open + 2).contains(&told), "{told}, not {open}");
    assert!(told >= 100);
    drop(more);
}

async fn started_after() {
    seal().await;
    // The server's runtime gets no ring any more and takes epoll, unless it
    // is told to use io_uring.
    std::env::remove_var("GIONG_DRIVER");
    let (_server, addr) = start();
    let told = giong::spawn_blocking(move || overview(addr)).await.unwrap();
    assert!(told["process"]["uptime_s"].is_null(), "{told}");
    let warnings = told["warnings"].to_string();
    assert!(
        warnings.contains("Start giong-mcp before the seal"),
        "{told}"
    );
}

/// What the `overview` tool answers.
fn overview(addr: SocketAddr) -> Value {
    let params = json!({ "name": "overview", "arguments": {} });
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
    let body = body.to_string();
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    write!(
        s,
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    s.read_to_string(&mut answer).unwrap();
    let (_, body) = answer.split_once("\r\n\r\n").unwrap();
    let reply = giong_json::parse(body).unwrap();
    reply["result"]["structuredContent"].clone()
}
