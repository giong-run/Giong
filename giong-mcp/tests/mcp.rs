//! giong-mcp end to end: a runtime with two workers, the server on a
//! loopback port, and a plain HTTP client on the test thread.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::rc::{Rc, Weak};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use giong::error::Code;
use giong::observe::{self, Source};
use giong_json::{json, Value};
use giong_mcp::Config;
#[cfg(feature = "unstable-grants")]
use giong_mcp::McpServer;

/// A listener on the Unix socket `path` made outside giong-mcp, as another
/// process would make it. Windows' standard library has no Unix sockets.
#[cfg(unix)]
fn other_unix_listener(path: &std::path::Path) -> std::os::unix::net::UnixListener {
    std::os::unix::net::UnixListener::bind(path).unwrap()
}

#[cfg(windows)]
fn other_unix_listener(path: &std::path::Path) -> socket2::Socket {
    let sock = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
    sock.bind(&socket2::SockAddr::unix(path).unwrap()).unwrap();
    sock.listen(8).unwrap();
    sock
}

/// A blocking connection to the Unix socket `path`, whose reads wait at
/// most 200 ms each: see [`read_answer`].
#[cfg(unix)]
fn unix_connect(path: &std::path::Path) -> std::os::unix::net::UnixStream {
    let s = std::os::unix::net::UnixStream::connect(path).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    s
}

#[cfg(windows)]
fn unix_connect(path: &std::path::Path) -> socket2::Socket {
    let sock = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
    sock.connect(&socket2::SockAddr::unix(path).unwrap())
        .unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    sock
}

/// Reads `s` to the end of the stream, within 30 s.
///
/// Each read waits at most 200 ms (see [`unix_connect`]) and is then made
/// again: on Windows, a blocking read of an `AF_UNIX` socket can miss the
/// end of the stream that arrives while it waits, and never return,
/// though the next read returns it at once (#597).
fn read_answer(mut s: impl Read) -> String {
    let start = std::time::Instant::now();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) && start.elapsed() < Duration::from_secs(30) => {}
            Err(e) => panic!(
                "{e} after {:?}, with {:?} read",
                start.elapsed(),
                String::from_utf8_lossy(&out)
            ),
        }
    }
    String::from_utf8(out).unwrap()
}

/// Runs `test` on a thread of its own and fails, naming the step it was
/// on, if it has not finished within `limit`: a hang then fails this test
/// in a minute instead of holding the CI job until its timeout. `test`
/// names each step by calling the function it is given.
fn within(limit: Duration, test: impl FnOnce(&dyn Fn(&'static str)) + Send + 'static) {
    let step = std::sync::Arc::new(std::sync::Mutex::new("start"));
    let (done, finished) = mpsc::channel();
    let at = step.clone();
    thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            test(&|name| *at.lock().unwrap() = name)
        }));
        let _ = done.send(result);
    });
    match finished.recv_timeout(limit) {
        Ok(Ok(())) => {}
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => panic!(
            "the test was still at step `{}` after {limit:?}",
            step.lock().unwrap()
        ),
    }
}

/// A server on the Unix socket `path` without a token: allowed on Unix,
/// where the file's mode keeps other users out; on Windows only when the
/// code says so, as on TCP.
fn unix_config(path: impl Into<std::path::PathBuf>) -> Config {
    let config = Config::unix(path);
    #[cfg(windows)]
    let config = config.allow_unauthenticated();
    config
}

/// One HTTP/1.1 request; returns the status and the body.
fn http(addr: SocketAddr, method: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!(
        "{method} /mcp HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    let mut has_host = false;
    for (k, v) in headers {
        has_host |= k.eq_ignore_ascii_case("host");
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_host {
        req.push_str(&format!("Host: {addr}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out[9..12].parse().unwrap();
    let body = out
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, body)
}

const JSON: (&str, &str) = ("Content-Type", "application/json");

fn rpc(addr: SocketAddr, method: &str, params: Value) -> Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string();
    let (status, body) = http(addr, "POST", &[JSON], &body);
    assert_eq!(status, 200, "{body}");
    giong_json::parse(&body).unwrap()
}

/// Calls a tool and returns its structured result, after checking it
/// against the output schema the tool declares.
fn tool(addr: SocketAddr, name: &str, args: Value) -> Value {
    let reply = rpc(
        addr,
        "tools/call",
        json!({ "name": name, "arguments": args }),
    );
    let result = &reply["result"];
    assert_eq!(result["isError"], false, "{reply}");
    // The same JSON as text, for clients that read only `content`, and
    // compact: models pay for every byte.
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains('\n'), "{text}");
    let parsed: Value = giong_json::parse(text).unwrap();
    assert_eq!(parsed, result["structuredContent"]);
    let tools = rpc(addr, "tools/list", json!({}));
    let schema = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
        .map(|t| t["outputSchema"].clone())
        .unwrap();
    if let Err(e) = conforms(&result["structuredContent"], &schema, name) {
        panic!("the {name} answer does not match its outputSchema: {e}\n{reply}");
    }
    result["structuredContent"].clone()
}

/// The part of JSON Schema the output schemas use: `type` (a name or a
/// list), `properties`, `required`, `additionalProperties`, `items`, `enum`
/// and `minimum`.
fn conforms(value: &Value, schema: &Value, at: &str) -> Result<(), String> {
    let types: Vec<&str> = match &schema["type"] {
        Value::String(t) => vec![t.as_str()],
        Value::Array(ts) => ts.iter().map(|t| t.as_str().unwrap()).collect(),
        Value::Null => vec![],
        other => return Err(format!("{at}: bad type {other}")),
    };
    let is = |t: &str| match t {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => {
            value.is_u64() || value.is_i64() || value.as_f64().is_some_and(|f| f.fract() == 0.0)
        }
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    };
    if !types.is_empty() && !types.iter().any(|t| is(t)) {
        return Err(format!("{at}: {value} is not {types:?}"));
    }
    if let Some(options) = schema["enum"].as_array() {
        if !options.contains(value) {
            return Err(format!("{at}: {value} is not one of {options:?}"));
        }
    }
    if let (Some(min), Some(n)) = (schema["minimum"].as_f64(), value.as_f64()) {
        if n < min {
            return Err(format!("{at}: {n} < {min}"));
        }
    }
    if let Some(object) = value.as_object() {
        for key in schema["required"].as_array().into_iter().flatten() {
            if !object.contains_key(key.as_str().unwrap()) {
                return Err(format!("{at}: {key} is missing"));
            }
        }
        for (key, v) in object {
            let sub = &schema["properties"][key];
            if !sub.is_null() {
                conforms(v, sub, &format!("{at}.{key}"))?;
            } else if schema["additionalProperties"].is_object() {
                conforms(v, &schema["additionalProperties"], &format!("{at}.{key}"))?;
            } else if schema["additionalProperties"] == false {
                return Err(format!("{at}: {key} is not allowed"));
            }
        }
    }
    if let (Some(items), Some(list)) = (schema.get("items"), value.as_array()) {
        for (i, v) in list.iter().enumerate() {
            conforms(v, items, &format!("{at}[{i}]"))?;
        }
    }
    Ok(())
}

struct TestPool;

impl Source for TestPool {
    fn kind(&self) -> &'static str {
        "test pool"
    }
    fn name(&self) -> String {
        "db:5432/app".into()
    }
    fn stats(&self) -> Vec<(&'static str, u64)> {
        vec![("connections", 4), ("waiting", 1)]
    }
}

/// A server on a free loopback port that needs no token.
fn open() -> Config {
    Config::tcp("127.0.0.1:0").allow_unauthenticated()
}

/// A two-worker runtime with an MCP server, until the closure returns.
fn with_service(cfg: Config, f: impl FnOnce(SocketAddr, giong::Handle) + Send + 'static) {
    with_service_on(giong::Builder::new(), cfg, f)
}

/// [`with_service`] on a runtime from `builder`, with two workers.
fn with_service_on(
    builder: giong::Builder,
    cfg: Config,
    f: impl FnOnce(SocketAddr, giong::Handle) + Send + 'static,
) {
    let rt = builder.workers(2).build().unwrap();
    let handle = rt.handle();
    let server = cfg.start(&handle).unwrap();
    let addr = server.local_addr().unwrap();
    assert_eq!(server.url(), Some(format!("http://{addr}/mcp")));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let h = handle.clone();
    let test = thread::spawn(move || {
        // A failed assertion still stops the service, so that the test
        // fails instead of hanging.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(addr, h.clone())));
        h.shutdown();
        let _ = done_tx.send(());
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    });
    rt.run(|_| async {
        // A pool-like source on every worker.
        let pool = Rc::new(TestPool);
        let source: Weak<dyn observe::Source> = Rc::downgrade(&pool) as _;
        observe::register(source);
        giong::shutdown_signal().await;
        drop(pool);
    })
    .unwrap();
    done_rx.recv().unwrap();
    test.join().unwrap();
    server.stop();
}

#[test]
fn initialize_and_list_the_tools() {
    with_service(open(), |addr, _| {
        let reply = rpc(
            addr,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" },
            }),
        );
        let result = &reply["result"];
        assert_eq!(result["protocolVersion"], "2025-06-18");
        assert_eq!(result["serverInfo"]["name"], "giong-mcp");
        assert!(result["capabilities"]["tools"].is_object());
        assert!(result["instructions"]
            .as_str()
            .unwrap()
            .contains("overview"));

        // The client's notification gets 202 and no body.
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string();
        let (status, body) = http(
            addr,
            "POST",
            &[JSON, ("MCP-Protocol-Version", "2025-06-18")],
            &note,
        );
        assert_eq!((status, body.as_str()), (202, ""));

        let tools = rpc(addr, "tools/list", json!({}));
        let names: Vec<&str> = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        let mut expected = vec![
            "overview",
            "workers",
            "tasks",
            "sources",
            "profile",
            "slow_requests",
        ];
        if cfg!(feature = "unstable-grants") {
            expected.push("grants");
        }
        if cfg!(feature = "web") {
            expected.push("routes");
        }
        assert_eq!(names, expected);
        for t in tools["result"]["tools"].as_array().unwrap() {
            // `profile` and `slow_requests` change what the workers do
            // while they measure.
            let measures = t["name"] == "profile" || t["name"] == "slow_requests";
            assert_eq!(t["annotations"]["readOnlyHint"], !measures);
            assert_eq!(t["inputSchema"]["type"], "object");
            assert_eq!(t["outputSchema"]["type"], "object");
        }
        assert_eq!(rpc(addr, "ping", json!({}))["result"], json!({}));
    });
}

/// Workers with nothing to do sleep without waking, and their sleep counts as
/// idle time while it lasts: a quiet service is not a busy one.
#[test]
fn an_idle_service_is_not_busy() {
    with_service(open(), |addr, _| {
        // Let the watcher take a few samples.
        thread::sleep(Duration::from_millis(450));
        let o = tool(addr, "overview", json!({}));
        for w in o["workers"].as_array().unwrap() {
            let busy = w["busy"].as_f64().expect("busy");
            assert!(busy < 0.5, "busy {busy}: {o}");
        }
    });
}

#[test]
fn overview_workers_tasks_and_sources() {
    with_service(open(), |addr, handle| {
        let line = line!() + 2;
        let parked: Vec<_> = (0..7)
            .map(|i| handle.spawn_on(i % 2, || giong::time::sleep(Duration::from_secs(60))))
            .collect();
        // Let the watcher take a few samples.
        thread::sleep(Duration::from_millis(350));

        let o = tool(addr, "overview", json!({}));
        assert_eq!(o["runtime"]["workers"], 2);
        assert_eq!(o["process"]["pid"], std::process::id());
        assert!(o["process"]["rss_bytes"].as_u64().unwrap() > 0);
        assert_eq!(o["workers"].as_array().unwrap().len(), 2);
        let choice = giong::Builder::new()
            .block_on(async { giong::driver_choice() })
            .unwrap();
        assert_eq!(o["workers"][0]["driver"], choice.kind.name());
        let c = &o["workers"][0]["driver_choice"];
        assert!(c["chosen_by"].is_string(), "{o}");
        assert_eq!(
            c["io_uring_error"].as_str(),
            choice.io_uring_error.as_deref()
        );
        // Where io_uring is blocked (CI's Docker job), giong says why it runs
        // on epoll; anywhere else, nothing is wrong.
        let warnings = o["warnings"].as_array().unwrap();
        match &choice.io_uring_error {
            Some(e) => {
                assert_eq!(warnings.len(), 1, "{o}");
                let w = warnings[0].as_str().unwrap();
                assert!(
                    w.starts_with("2 of 2 workers run on the epoll driver"),
                    "{w}"
                );
                assert!(w.ends_with(e.as_str()), "{w}");
            }
            None => assert!(warnings.is_empty(), "{o}"),
        }

        let w = tool(addr, "workers", json!({}));
        let w0 = &w["workers"][0];
        assert_eq!(w0["tasks"], 4, "{w0}");
        assert_eq!(w0["timers"], 4, "{w0}");
        assert!(w0["recv_buffers"]["total"].as_u64().unwrap() > 0);
        assert!(w0["last_second"]["busy"].as_f64().is_some(), "{w0}");
        assert_eq!(w0["blocked"], Value::Null);

        let t = tool(addr, "tasks", json!({}));
        assert_eq!(t["total_tasks"], 7, "{t}");
        let row = &t["by_location"][0];
        let loc = row["location"].as_str().unwrap();
        assert!(loc.contains(&format!("{}:{line}:", file!())), "{loc}");
        assert_eq!(row["tasks"], 7);
        assert_eq!(row["per_worker"], json!([4, 3]));
        let t1 = tool(addr, "tasks", json!({ "worker": 1, "limit": 1 }));
        assert_eq!(t1["total_tasks"], 3);
        assert_eq!(t1["by_location"].as_array().unwrap().len(), 1);
        // JSON Schema counts 1.0 as an integer, and some clients send it.
        let t1 = tool(addr, "tasks", json!({ "worker": 1.0, "limit": 1.0 }));
        assert_eq!(t1["total_tasks"], 3);

        let s = tool(addr, "sources", json!({}));
        let src = &s["sources"][0];
        assert_eq!(src["kind"], "test pool");
        assert_eq!(src["name"], "db:5432/app");
        assert_eq!(src["total"], json!({ "connections": 8, "waiting": 2 }));
        assert_eq!(src["per_worker"].as_array().unwrap().len(), 2);

        for p in parked {
            p.abort();
        }
    });
}

#[test]
fn hangs_the_guard_reported_are_in_the_overview() {
    let builder = giong::Builder::new().hang_guard(Duration::from_millis(50));
    with_service_on(builder, open(), |addr, handle| {
        let line = line!() + 1;
        let blocker = handle.spawn_on(1, || async {
            std::thread::sleep(Duration::from_millis(400));
        });
        giong::block_on(async { blocker.await.unwrap() });
        // The guard looks every 12.5 ms and has soon seen worker 1 move
        // again. How soon is its thread's turn to run, which a loaded machine
        // gives late (122 ms after the task ended, once, on a macOS runner):
        // the overview is asked until it says so. Its own watch samples
        // worker 1 apart from the guard, and can still find it awake and not
        // moved on since the stall when the guard has seen it move (#1089):
        // it is asked until it sees worker 1 move as well.
        let start = std::time::Instant::now();
        let o = loop {
            let o = tool(addr, "overview", json!({}));
            let over = o["hangs"][0]["ended"] == true && o["workers"][1]["blocked"].is_null();
            if over || start.elapsed() > Duration::from_secs(10) {
                break o;
            }
            thread::sleep(Duration::from_millis(20));
        };
        let hangs = o["hangs"].as_array().unwrap();
        assert_eq!(hangs.len(), 1, "{o}");
        let h = &hangs[0];
        assert_eq!(h["worker"], 1, "{o}");
        assert_eq!(h["ended"], true, "{o}");
        assert!(h["blocked_ms"].as_u64().unwrap() >= 200, "{o}");
        assert!(
            h["task"]
                .as_str()
                .unwrap()
                .contains(&format!("{}:{line}:", file!())),
            "{o}"
        );
        let warnings = not_about_the_driver(&o);
        assert_eq!(warnings.len(), 1, "{o}");
        assert!(
            warnings[0].starts_with("the hang guard reported 1 stall(s)"),
            "{o}"
        );
    });
}

#[test]
fn stuck_waits_the_guard_reported_are_in_the_overview() {
    let builder = giong::Builder::new().wait_guard(Duration::from_millis(50));
    with_service_on(builder, open(), |addr, handle| {
        // A task that waits for a lock it holds, until it is aborted.
        let line = line!() + 1;
        let stuck = handle.spawn_on(1, || async {
            let lock = giong::sync::Mutex::new(7_u32);
            let _first = lock.lock().await;
            let _second = lock.lock().await;
        });
        let ask = |done: &dyn Fn(&Value) -> bool| {
            let start = std::time::Instant::now();
            loop {
                let o = tool(addr, "overview", json!({}));
                if done(&o) || start.elapsed() > Duration::from_secs(10) {
                    return o;
                }
                thread::sleep(Duration::from_millis(20));
            }
        };
        let place = format!("{}:{line}:", file!());
        // A machine that stops for a moment can make the guard say first that
        // the lock is held.
        let o = ask(&|o| o["stuck_waits"][0]["cause"] == "own-task");
        let waits = o["stuck_waits"].as_array().unwrap();
        assert_eq!(waits.len(), 1, "{o}");
        let w = &waits[0];
        assert_eq!(w["cause"], "own-task", "{o}");
        assert_eq!(w["on"], "Mutex::lock", "{o}");
        assert_eq!(w["value"], "u32", "{o}");
        assert_eq!(w["worker"], 1, "{o}");
        assert_eq!(w["ended"], false, "{o}");
        assert!(w["task"].as_str().unwrap().contains(&place), "{o}");
        assert_eq!(w["holder"]["same_task"], true, "{o}");
        assert_eq!(w["holder"]["task"], w["task"], "{o}");
        let warnings = not_about_the_driver(&o);
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("the wait guard reported 1 stuck wait(s)")),
            "{o}"
        );

        stuck.abort();
        let o = ask(&|o| o["stuck_waits"][0]["ended"] == true);
        assert_eq!(o["stuck_waits"][0]["ended"], true, "{o}");
    });
}

#[test]
fn the_memory_limit_and_its_stage_are_in_the_overview() {
    // One page: less than the process holds, so the runtime refuses new
    // work at once; giong-mcp's own server keeps answering.
    let builder = giong::Builder::new().memory_limit(4096);
    with_service_on(builder, open(), |addr, _handle| {
        let start = std::time::Instant::now();
        let o = loop {
            let o = tool(addr, "overview", json!({}));
            if o["memory"]["stage"] != "normal" {
                break o;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "{o}");
            thread::sleep(Duration::from_millis(10));
        };
        let m = &o["memory"];
        assert!(m["limit_bytes"].as_u64().unwrap() <= 4096, "{o}");
        assert!(m["used_bytes"].as_u64().unwrap() > 4096, "{o}");
        assert!(
            ["refuse", "cut"].contains(&m["stage"].as_str().unwrap()),
            "{o}"
        );
        let warnings = not_about_the_driver(&o);
        assert!(
            warnings.iter().any(|w| w.starts_with("the process uses")),
            "{o}"
        );
    });
}

#[test]
fn a_blocked_worker_is_reported_with_its_task() {
    // Every worker gets the snapshot timeout, the healthy one too: 200 ms
    // was too little for it on a loaded Windows runner (#606). Worker 1
    // stays blocked through both calls below (0.5 s + 1 s + 1 s).
    with_service(
        open().snapshot_timeout(Duration::from_secs(1)),
        |addr, handle| {
            let line = line!() + 1;
            let blocker = handle.spawn_on(1, || async {
                std::thread::sleep(Duration::from_millis(4000));
            });
            thread::sleep(Duration::from_millis(500));

            let o = tool(addr, "overview", json!({}));
            let warnings = not_about_the_driver(&o);
            assert_eq!(warnings.len(), 1, "{o}");
            let warning = warnings[0];
            assert!(
                warning.starts_with("worker 1 has been inside one poll"),
                "{warning}"
            );
            assert!(
                warning.contains(&format!("{}:{line}:", file!())),
                "{warning}"
            );
            let b = &o["workers"][1]["blocked"];
            assert!(b["for_ms"].as_u64().unwrap() >= 200, "{b}");
            assert_eq!(o["workers"][0]["blocked"], Value::Null);

            // Worker 1 cannot describe itself, but the rest still answers.
            let w = tool(addr, "workers", json!({}));
            assert!(
                w["workers"][1]["snapshot_error"]
                    .as_str()
                    .unwrap()
                    .contains("did not answer"),
                "{w}"
            );
            assert!(w["workers"][1]["blocked"]["in_task"]
                .as_str()
                .unwrap()
                .contains(file!()));
            assert!(w["workers"][0]["snapshot_error"].is_null(), "{w}");

            giong::block_on(async { blocker.await.unwrap() });
            thread::sleep(Duration::from_millis(300));
            let o = tool(addr, "overview", json!({}));
            assert!(not_about_the_driver(&o).is_empty(), "{o}");
        },
    );
}

/// The overview's warnings, less the one that says why giong runs on epoll
/// (CI runs these tests in a container that blocks io_uring, too).
fn not_about_the_driver(overview: &Value) -> Vec<&str> {
    overview["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .filter(|w| !w.contains("because io_uring cannot be used here"))
        .collect()
}

#[test]
fn profile_finds_the_busy_task() {
    with_service(open(), |addr, handle| {
        // One that hardly runs, to tell the busy one from.
        let light = handle.spawn_on(0, || async {
            loop {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
        });
        let line = line!() + 1;
        let busy = handle.spawn_on(0, || async {
            loop {
                let start = std::time::Instant::now();
                while start.elapsed() < Duration::from_micros(300) {}
                giong::yield_now().await;
            }
        });
        let here = format!("{}:{line}:", file!());
        let p = on_a_running_machine(
            || tool(addr, "profile", json!({ "duration_ms": 300 })),
            |p| {
                let top = &p["total"][0];
                if !top["location"].as_str().unwrap().contains(&here) {
                    return Err("another task is at the top");
                }
                if top["share_of_all_workers"].as_f64().unwrap() <= 0.2 {
                    return Err("the busy task had little of the workers' time");
                }
                if p["workers"][0]["busy"].as_f64().unwrap() <= 0.5 {
                    return Err("its worker was idle");
                }
                Ok(())
            },
        );
        assert!(p["duration_ms"].as_f64().unwrap() >= 300.0);
        assert!(!handle.is_profiling(), "profiling is turned off again");
        busy.abort();
        light.abort();

        // Bad arguments are the tool's error, for the agent to fix.
        let reply = rpc(
            addr,
            "tools/call",
            json!({ "name": "profile", "arguments": { "duration_ms": 5 } }),
        );
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("duration_ms"));
        let reply = rpc(
            addr,
            "tools/call",
            json!({ "name": "tasks", "arguments": { "wrker": 1 } }),
        );
        assert_eq!(reply["result"]["isError"], true, "{reply}");
    });
}

#[test]
fn protocol_errors() {
    with_service(open(), |addr, _| {
        let reply = rpc(addr, "resources/list", json!({}));
        assert_eq!(reply["error"]["code"], -32601);
        let reply = rpc(addr, "tools/call", json!({ "name": "no_such_tool" }));
        assert_eq!(reply["error"]["code"], -32602);

        let (status, body) = http(addr, "POST", &[JSON], "{not json");
        assert_eq!(status, 400);
        assert_eq!(giong_json::parse(&body).unwrap()["error"]["code"], -32700);

        let (status, body) = http(
            addr,
            "POST",
            &[JSON],
            r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
        );
        assert_eq!(status, 200);
        assert_eq!(giong_json::parse(&body).unwrap()["error"]["code"], -32600);

        // A batch gets a batch back.
        let batch = r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":"b","method":"ping"}]"#;
        let (status, body) = http(addr, "POST", &[JSON], batch);
        assert_eq!(status, 200);
        let replies: Value = giong_json::parse(&body).unwrap();
        assert_eq!(replies.as_array().unwrap().len(), 2);
        assert_eq!(replies[1]["id"], "b");
    });
}

const STATELESS: &str = "2026-07-28";

/// The body of a request as clients of MCP 2026-07-28 send it.
fn stateless_body(method: &str, params: Value) -> Value {
    let mut body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    body["params"]["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "0" },
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    body
}

/// Sends `body` with these `Mcp-*` headers; returns the status and the
/// answer.
fn stateless(addr: SocketAddr, headers: &[(&str, &str)], body: &Value) -> (u16, Value) {
    let headers: Vec<_> = std::iter::once(&JSON).chain(headers).copied().collect();
    let (status, body) = http(addr, "POST", &headers, &body.to_string());
    (status, giong_json::parse(&body).unwrap())
}

#[test]
fn clients_without_a_handshake() {
    with_service(open(), |addr, _| {
        let version = ("MCP-Protocol-Version", STATELESS);
        let ask = |method: &str, params: Value| {
            let headers = [version, ("Mcp-Method", method)];
            stateless(addr, &headers, &stateless_body(method, params))
        };
        let server = "io.modelcontextprotocol/serverInfo";

        let (status, reply) = ask("server/discover", json!({}));
        assert_eq!(status, 200, "{reply}");
        let found = &reply["result"];
        assert_eq!(
            found["supportedVersions"],
            json!(["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"])
        );
        assert_eq!(found["resultType"], "complete");
        assert_eq!(found["_meta"][server]["name"], "giong-mcp");
        assert!(found["capabilities"]["tools"].is_object());
        let instructions = found["instructions"].as_str().unwrap();
        assert!(instructions.contains("overview"));
        assert!(found["ttlMs"].as_u64().is_some());
        assert_eq!(found["cacheScope"], "public");

        // The same tools as after a handshake.
        let (status, reply) = ask("tools/list", json!({}));
        assert_eq!(status, 200, "{reply}");
        let old = rpc(addr, "tools/list", json!({}));
        assert_eq!(reply["result"]["tools"], old["result"]["tools"]);
        assert_eq!(reply["result"]["resultType"], "complete");
        assert!(reply["result"]["ttlMs"].as_u64().is_some());

        let call = stateless_body("tools/call", json!({ "name": "overview" }));
        let method = ("Mcp-Method", "tools/call");
        // The name as it is, and as a header carries one it cannot spell.
        for name in ["overview", "=?base64?b3ZlcnZpZXc=?="] {
            let (status, reply) = stateless(addr, &[version, method, ("Mcp-Name", name)], &call);
            assert_eq!(status, 200, "{reply}");
            let result = &reply["result"];
            assert_eq!(result["isError"], false, "{reply}");
            assert_eq!(result["resultType"], "complete");
            assert_eq!(result["_meta"][server]["name"], "giong-mcp");
            let workers = result["structuredContent"]["workers"].as_array();
            assert_eq!(workers.unwrap().len(), 2);
            assert!(result["ttlMs"].is_null(), "figures are never kept");
        }

        // Nothing to listen for: the stream says so and ends.
        let body = stateless_body(
            "subscriptions/listen",
            json!({ "notifications": { "toolsListChanged": true } }),
        );
        let headers = [JSON, version, ("Mcp-Method", "subscriptions/listen")];
        let (status, stream) = http(addr, "POST", &headers, &body.to_string());
        assert_eq!(status, 200, "{stream}");
        let events: Vec<Value> = stream
            .split_terminator("\n\n")
            .map(|e| giong_json::parse(e.strip_prefix("data: ").unwrap()).unwrap())
            .collect();
        assert_eq!(events.len(), 2, "{stream}");
        let subscription = "io.modelcontextprotocol/subscriptionId";
        assert_eq!(
            events[0]["method"],
            "notifications/subscriptions/acknowledged"
        );
        assert_eq!(events[0]["params"]["_meta"][subscription], 1);
        assert_eq!(events[0]["params"]["notifications"], json!({}));
        assert_eq!(events[1]["id"], 1);
        assert_eq!(events[1]["result"]["_meta"][subscription], 1);

        // What the version removed, and what this server never had.
        for method in ["initialize", "ping", "resources/list"] {
            let (status, reply) = ask(method, json!({}));
            assert_eq!(status, 404, "{method}: {reply}");
            assert_eq!(reply["error"]["code"], -32601, "{method}: {reply}");
            assert_eq!(reply["id"], 1);
        }
    });
}

#[test]
fn requests_without_a_handshake_that_are_refused() {
    with_service(open(), |addr, _| {
        let version = ("MCP-Protocol-Version", STATELESS);
        let method = ("Mcp-Method", "tools/call");
        let name = ("Mcp-Name", "overview");
        let call = stateless_body("tools/call", json!({ "name": "overview" }));
        let refused = |headers: &[(&str, &str)], body: &Value, code: i64| {
            let (status, reply) = stateless(addr, headers, body);
            assert_eq!(status, 400, "{headers:?} {body}: {reply}");
            assert_eq!(reply["error"]["code"], code, "{headers:?} {body}: {reply}");
            reply
        };

        // Headers and body must say the same, once.
        let mismatch = -32020;
        for headers in [
            &[method, name][..],
            &[("MCP-Protocol-Version", "2025-11-25"), method, name],
            &[version, name],
            &[version, ("Mcp-Method", "tools/list"), name],
            &[version, ("Mcp-Method", "Tools/Call"), name],
            &[version, method],
            &[version, method, ("Mcp-Name", "tasks")],
            &[version, method, ("Mcp-Name", "=?base64?dGFza3M=?=")],
            &[version, method, ("Mcp-Name", "=?base64?!?=")],
            &[version, method, name, ("Mcp-Name", "tasks")],
            &[version, version, method, name],
        ] {
            let reply = refused(headers, &call, mismatch);
            assert_eq!(reply["id"], 1);
        }

        // Every request carries its version and the client's capabilities.
        for missing in ["protocolVersion", "clientCapabilities"] {
            let mut body = call.clone();
            let key = format!("io.modelcontextprotocol/{missing}");
            let meta = body["params"]["_meta"].as_object_mut().unwrap();
            meta.remove(&key).unwrap();
            let reply = refused(&[version, method, name], &body, -32602);
            let why = reply["error"]["message"].as_str().unwrap();
            assert!(why.contains(&key), "{why}");
        }
        let mut body = call.clone();
        body["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"] = "all".into();
        refused(&[version, method, name], &body, -32602);
        let bare = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
        refused(&[version, ("Mcp-Method", "tools/list")], &bare, -32602);

        // An unknown version is told the known ones, so that the client can
        // pick one: with and without a handshake.
        let unknown = ("MCP-Protocol-Version", "2099-01-01");
        let mut body = call.clone();
        body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = "2099-01-01".into();
        for body in [&body, &bare] {
            let reply = refused(&[unknown, method, name], body, -32022);
            assert_eq!(reply["error"]["data"]["requested"], "2099-01-01");
            let supported = reply["error"]["data"]["supported"].as_array().unwrap();
            assert_eq!(supported[0], STATELESS);
        }

        // One message a request, and none that answers the server. Where
        // the id is not known there is none, not a null.
        let batch = json!([call.clone()]);
        let answer = json!({ "jsonrpc": "2.0", "id": 1, "result": {} });
        for body in [&batch, &answer] {
            let reply = refused(&[version, method, name], body, -32600);
            assert!(!reply.as_object().unwrap().contains_key("id"), "{reply}");
        }

        // A notification is taken without a word.
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled" }).to_string();
        let (status, body) = http(addr, "POST", &[JSON, version], &note);
        assert_eq!((status, body.as_str()), (202, ""));
        // Unless its header names another one.
        let note = giong_json::parse(&note).unwrap();
        refused(&[version, method], &note, mismatch);

        // A call that is in order for something that does not exist is
        // answered, not refused.
        let body = stateless_body("tools/call", json!({ "name": "no_such_tool" }));
        let headers = [version, method, ("Mcp-Name", "no_such_tool")];
        let (status, reply) = stateless(addr, &headers, &body);
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    });
}

#[test]
fn only_local_callers_and_proper_requests_are_answered() {
    let token = "s3cret-0123456789abcdef";
    with_service(Config::tcp("127.0.0.1:0").token(token), move |addr, _| {
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let bearer = format!("Bearer {token}");
        let auth = ("Authorization", bearer.as_str());

        assert_eq!(http(addr, "POST", &[JSON], ping).0, 401);
        for wrong in [
            "Bearer nope",
            "Bearer ",
            "Bearer",
            "Basic czNjcmV0LTAxMjM0NTY3ODlhYmNkZWY=",
        ] {
            let (status, _) = http(addr, "POST", &[JSON, ("Authorization", wrong)], ping);
            assert_eq!(status, 401, "{wrong}");
        }
        assert_eq!(http(addr, "POST", &[JSON, auth], ping).0, 200);
        // The scheme's name is not case-sensitive (RFC 9110).
        let lower = format!("bearer {token}");
        assert_eq!(
            http(
                addr,
                "POST",
                &[JSON, ("Authorization", lower.as_str())],
                ping
            )
            .0,
            200
        );
        // DNS rebinding: a page on evil.example resolving its name to 127.0.0.1.
        assert_eq!(
            http(
                addr,
                "POST",
                &[JSON, auth, ("Host", "evil.example:80")],
                ping
            )
            .0,
            403
        );
        assert_eq!(
            http(
                addr,
                "POST",
                &[JSON, auth, ("Origin", "https://evil.example")],
                ping
            )
            .0,
            403
        );
        assert_eq!(
            http(
                addr,
                "POST",
                &[JSON, auth, ("Origin", "http://localhost:6274")],
                ping
            )
            .0,
            200
        );
        assert_eq!(http(addr, "GET", &[auth], "").0, 405);
        assert_eq!(
            http(addr, "POST", &[auth, ("Content-Type", "text/plain")], ping).0,
            415
        );
        assert_eq!(
            http(
                addr,
                "POST",
                &[JSON, auth, ("MCP-Protocol-Version", "1999-01-01")],
                ping
            )
            .0,
            400
        );
    });
}

#[test]
fn it_listens_on_loopback_or_a_unix_socket_only() {
    // A missed end of stream once held it for 34 minutes (#597).
    within(
        Duration::from_secs(60),
        listens_on_loopback_or_a_unix_socket_only,
    );
}

fn listens_on_loopback_or_a_unix_socket_only(step: &dyn Fn(&'static str)) {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let err = Config::tcp("0.0.0.0:0").start(&handle).unwrap_err();
    assert_eq!(giong::error::code(&err), Some(Code::McpNotLocal));
    let err = Config::tcp("example.com:7777").start(&handle).unwrap_err();
    assert_eq!(giong::error::code(&err), Some(Code::McpBadAddress));

    let dir = std::env::temp_dir().join(format!("giong-mcp-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mcp.sock");
    // A stale socket file, as a killed process leaves behind.
    step("bind a stale socket");
    drop(other_unix_listener(&path));
    step("start over the stale socket");
    let server = unix_config(&path).start(&handle).unwrap();
    assert_eq!(server.local_addr(), None);
    assert_eq!(server.unix_path(), Some(path.as_path()));
    assert_eq!(server.url(), None);
    // Only the service's user can connect, whatever the umask.
    #[cfg(unix)]
    {
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{mode:o}");
    }
    // No temporary name is left behind.
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    step("connect");
    let mut s = unix_connect(&path);
    step("send the request");
    let body = r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#;
    write!(
        s,
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    step("read the answer");
    let out = read_answer(&s);
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    assert!(out.contains(r#""id":7"#), "{out}");
    step("stop");
    server.stop();
    assert!(!path.exists(), "the socket file is removed on stop");
    let _ = std::fs::remove_dir(&dir);
}

/// A batch of `n` `workers` calls.
fn workers_batch(n: usize) -> String {
    let call = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"workers"}}"#;
    format!("[{}]", vec![call; n].join(","))
}

#[test]
fn what_one_request_can_cost_is_bounded() {
    with_service(open(), |addr, _| {
        // The review's attack: a 254 KiB body of 3,275 calls whose answers
        // are big. It was answered with 14 MB, built in memory.
        assert_eq!(http(addr, "POST", &[JSON], &workers_batch(3275)).0, 413);
        // What still fits in a body is refused as a whole.
        let (status, body) = http(addr, "POST", &[JSON], &workers_batch(800));
        assert_eq!(status, 200);
        assert!(body.len() < 512, "{} bytes", body.len());
        let reply: Value = giong_json::parse(&body).unwrap();
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert!(reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("at most 16"));

        // Up to 16 messages are answered, for clients of MCP 2025-03-26.
        let (status, body) = http(addr, "POST", &[JSON], &workers_batch(16));
        assert_eq!(status, 200);
        let replies: Value = giong_json::parse(&body).unwrap();
        assert_eq!(replies.as_array().unwrap().len(), 16);
        assert_eq!(replies[15]["result"]["isError"], false);
        let (_, body) = http(
            addr,
            "POST",
            &[JSON, ("MCP-Protocol-Version", "2025-03-26")],
            &workers_batch(2),
        );
        assert_eq!(
            giong_json::parse(&body).unwrap().as_array().unwrap().len(),
            2
        );

        // Later versions have no batches.
        for version in ["2025-06-18", "2025-11-25"] {
            let (status, body) = http(
                addr,
                "POST",
                &[JSON, ("MCP-Protocol-Version", version)],
                &workers_batch(1),
            );
            assert_eq!(status, 200);
            let reply: Value = giong_json::parse(&body).unwrap();
            assert_eq!(reply["error"]["code"], -32600, "{version}: {reply}");
        }

        // Bodies are small; a larger one is refused before it is read.
        let big = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{"pad":"{}"}}}}"#,
            "x".repeat(70 * 1024)
        );
        assert_eq!(http(addr, "POST", &[JSON], &big).0, 413);
    });
}

#[test]
fn many_clients_at_once_do_not_grow_the_process() {
    with_service(open(), |addr, _| {
        #[cfg(target_os = "linux")]
        let rss = || {
            std::fs::read_to_string("/proc/self/status")
                .unwrap()
                .lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap()
                * 1024
        };
        #[cfg(target_os = "macos")]
        let rss = || {
            let pid = std::process::id().to_string();
            let out = std::process::Command::new("ps")
                .args(["-o", "rss=", "-p", &pid])
                .output()
                .unwrap();
            let kb: u64 = String::from_utf8(out.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            kb * 1024
        };
        // The working set, Windows' resident memory.
        #[cfg(windows)]
        let rss = || {
            use windows_sys::Win32::System::ProcessStatus::{
                K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
            };
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            // SAFETY: all-zero is a valid value of this plain structure.
            let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            // SAFETY: the pseudo handle of this process, and a structure of
            // the size given.
            let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
            assert!(ok != 0, "GetProcessMemoryInfo failed");
            counters.WorkingSetSize as u64
        };
        let before = rss();
        let clients: Vec<_> = (0..24)
            .map(|_| thread::spawn(move || http(addr, "POST", &[JSON], &workers_batch(800))))
            .collect();
        for c in clients {
            assert_eq!(c.join().unwrap().0, 200);
        }
        // 24 such requests took a 4-worker service from 4 MB to 2 GB.
        // ThreadSanitizer's shadow memory grows with every allocation, so
        // its builds only check that every client is answered.
        let grown = rss().saturating_sub(before);
        if !cfg!(giong_tsan) {
            assert!(grown < 64 << 20, "the process grew by {} MB", grown >> 20);
        }
    });
}

#[test]
fn malformed_messages_are_invalid_requests() {
    with_service(open(), |addr, _| {
        for message in [
            r#"{"jsonrpc":"2.0","id":1,"method":5}"#,
            r#"{"jsonrpc":"2.0","id":1}"#,
            r#"{"jsonrpc":"2.0","id":1,"params":{}}"#,
        ] {
            let (status, body) = http(addr, "POST", &[JSON], message);
            assert_eq!(status, 200, "{message}");
            let reply: Value = giong_json::parse(&body).unwrap();
            assert_eq!(reply["error"]["code"], -32600, "{message}: {reply}");
        }
        // A client's answer to a request of the server's gets no answer.
        for message in [
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":1,"message":"no"}}"#,
        ] {
            assert_eq!(http(addr, "POST", &[JSON], message), (202, String::new()));
        }
    });
}

#[test]
fn tcp_needs_a_proper_token() {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let err = Config::tcp("127.0.0.1:0").start(&handle).unwrap_err();
    assert_eq!(giong::error::code(&err), Some(Code::McpNoToken), "{err}");
    assert!(err.to_string().contains("GIONG_MCP_TOKEN"), "{err}");
    for token in [
        "",
        "   ",
        "s3cret",
        "has a space in it 0123",
        "line\nbreak-0123456789",
    ] {
        let err = Config::tcp("127.0.0.1:0")
            .token(token)
            .start(&handle)
            .unwrap_err();
        assert_eq!(
            giong::error::code(&err),
            Some(Code::McpBadToken),
            "{token:?}"
        );
    }
    // Explicitly open, or a proper token: both start.
    let open = open().start(&handle).unwrap();
    let closed = Config::tcp("127.0.0.1:0")
        .token("0123456789abcdef")
        .start(&handle)
        .unwrap();
    // A Unix socket needs none: its file mode keeps other users out.
    let dir = std::env::temp_dir().join(format!("giong-mcp-token-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    let unix = Config::unix(dir.join("s")).start(&handle).unwrap();
    // Except on Windows, where the file cannot be restricted to one user.
    #[cfg(windows)]
    let unix = {
        let err = Config::unix(dir.join("s")).start(&handle).unwrap_err();
        assert_eq!(giong::error::code(&err), Some(Code::McpNoToken), "{err}");
        Config::unix(dir.join("s"))
            .token("0123456789abcdef")
            .start(&handle)
            .unwrap()
    };
    // But an empty one is still a mistake there.
    let err = Config::unix(dir.join("t"))
        .token("")
        .start(&handle)
        .unwrap_err();
    assert_eq!(giong::error::code(&err), Some(Code::McpBadToken));
    drop((open, closed, unix));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_busy_address_is_a_coded_error() {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = holder.local_addr().unwrap();
    let err = Config::tcp(addr.to_string())
        .allow_unauthenticated()
        .start(&handle)
        .unwrap_err();
    assert_eq!(giong::error::code(&err), Some(Code::McpBind), "{err}");
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    let text = err.to_string();
    assert!(
        text.contains("giong-mcp") && text.contains(&addr.to_string()),
        "{text}"
    );
    assert!(text.contains("GIONG_MCP"), "{text}");

    // A live Unix socket is not replaced.
    let dir = std::env::temp_dir().join(format!("giong-mcp-busy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mcp.sock");
    let first = unix_config(&path).start(&handle).unwrap();
    let err = unix_config(&path).start(&handle).unwrap_err();
    assert_eq!(giong::error::code(&err), Some(Code::McpBind), "{err}");
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    // Nor is a file that is not a socket.
    let file = dir.join("file");
    std::fs::write(&file, b"keep").unwrap();
    let err = unix_config(&file).start(&handle).unwrap_err();
    assert_eq!(giong::error::code(&err), Some(Code::McpBind), "{err}");
    assert_eq!(std::fs::read(&file).unwrap(), b"keep");

    // A process that replaced the socket after this one started keeps it
    // when this one stops.
    std::fs::remove_file(&path).unwrap();
    let successor = other_unix_listener(&path);
    first.stop();
    assert!(path.exists(), "the successor's socket was removed");
    drop(successor);
    let _ = std::fs::remove_dir_all(&dir);
}

struct PanickingPool;

impl Source for PanickingPool {
    fn kind(&self) -> &'static str {
        "broken pool"
    }
    fn name(&self) -> String {
        "db:5432/broken".into()
    }
    fn stats(&self) -> Vec<(&'static str, u64)> {
        panic!("stats() went wrong");
    }
}

#[test]
fn a_panicking_source_is_not_a_stopped_worker() {
    // The panic hook prints a backtrace first when RUST_BACKTRACE is set,
    // which takes seconds under ThreadSanitizer or in an emulated kernel.
    let cfg = open().snapshot_timeout(Duration::from_secs(10));
    with_service(cfg, |addr, handle| {
        let (registered, done) = mpsc::channel();
        let task = handle.spawn_on(1, move || async move {
            let pool = Rc::new(PanickingPool);
            let source: Weak<dyn observe::Source> = Rc::downgrade(&pool) as _;
            observe::register(source);
            let _ = registered.send(());
            giong::time::sleep(Duration::from_secs(60)).await;
            drop(pool);
        });
        done.recv().unwrap();
        let w = tool(addr, "workers", json!({}));
        let error = w["workers"][1]["snapshot_error"].as_str().unwrap();
        assert!(error.contains("panicked"), "{error}");
        assert!(error.contains("stats() went wrong"), "{error}");
        assert!(w["workers"][0]["snapshot_error"].is_null(), "{w}");
        task.abort();
    });
}

/// The `grants` tool lists the grants alive, their rules and counts, and
/// the refusals they journaled, without taking them from the journal.
#[cfg(feature = "unstable-grants")]
#[test]
fn grants_lists_live_grants_and_their_refusals() {
    use giong::grant::{Grant, Secret};
    with_service(open(), |addr, _| {
        let g = Grant::builder("mcp-test-tool")
            .connect("api.example.com:443")
            .secret(
                &Secret::new("API_KEY", "never shown"),
                "api.example.com:443",
            )
            .build()
            .unwrap();
        let kept = g.clone();
        giong::block_on(async move {
            g.scope(|| async {
                let e = giong::net::TcpStream::connect("blocked.example.net:80")
                    .await
                    .unwrap_err();
                assert_eq!(
                    giong::error::code(&e),
                    Some(giong::error::Code::GrantDenied)
                );
            })
            .await;
        });
        for _ in 0..2 {
            let r = tool(addr, "grants", json!({ "limit": 10 }));
            let grant = r["grants"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["label"] == "mcp-test-tool")
                .unwrap_or_else(|| panic!("the live grant: {r}"));
            assert_eq!(grant["rules"], json!(["connect api.example.com:443"]));
            let secrets = json!(["API_KEY to api.example.com:443"]);
            assert_eq!(grant["secrets"], secrets);
            assert!(!r.to_string().contains("never shown"), "{r}");
            assert_eq!(grant["refused"], 1, "{r}");
            assert_eq!(grant["audit"], false);
            // Another test of this process may have had one refused since.
            let decisions = r["decisions"].as_array().unwrap();
            let refusal = decisions.iter().find(|d| d["grant"] == "mcp-test-tool");
            let refusal = refusal.unwrap_or_else(|| panic!("its refusal: {r}"));
            assert_eq!(refusal["verdict"], "refused", "{r}");
            assert_eq!(refusal["rule"], "connect blocked.example.net:80", "{r}");
            assert!(
                refusal["target"]
                    .as_str()
                    .unwrap()
                    .contains("blocked.example.net"),
                "{r}"
            );
        }
        drop(kept);
        let r = tool(addr, "grants", json!({}));
        assert!(
            !r["grants"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["label"] == "mcp-test-tool"),
            "{r}"
        );
    });
}

/// The `routes` tool lists the giong-web apps the workers serve, grouping
/// workers with the same routes.
#[cfg(feature = "web")]
#[test]
fn routes_lists_the_apps_on_every_worker() {
    use giong_web::{Error, Req, Response, Router};

    async fn ok(_req: Req) -> Result<Response, Error> {
        Ok(Response::text("ok"))
    }

    let rt = giong::Builder::new().workers(2).build().unwrap();
    let handle = rt.handle();
    let server = open().start(&handle).unwrap();
    let addr = server.local_addr().unwrap();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let h = handle.clone();
    let test = thread::spawn(move || {
        let outcome = std::panic::catch_unwind(|| {
            // Both workers have built their apps.
            ready_rx.recv().unwrap();
            ready_rx.recv().unwrap();
            let r = tool(addr, "routes", json!({}));
            let apps = r["apps"].as_array().unwrap();
            // Worker 0 serves an extra admin app; both serve the main one.
            assert_eq!(apps.len(), 2, "{r}");
            let main = apps
                .iter()
                .find(|a| a["workers"] == json!([0, 1]))
                .expect("the shared app");
            let routes = main["routes"].as_array().unwrap();
            assert_eq!(routes.len(), 2);
            assert_eq!(routes[0]["method"], "GET");
            assert_eq!(routes[0]["pattern"], "/users/{id}");
            assert_eq!(routes[0]["params"], json!(["id"]));
            assert_eq!(routes[1]["method"], "PUT");
            assert_eq!(routes[1]["pattern"], "/files/{*path}");
            assert_eq!(routes[1]["catch_all"], true);
            assert_eq!(routes[1]["stream_limit"], 4096);
            assert!(routes[0]["added_at"]
                .as_str()
                .unwrap()
                .contains(&format!("{}:", file!())));
            let admin = apps
                .iter()
                .find(|a| a["workers"] == json!([0]))
                .expect("worker 0's admin app");
            assert_eq!(admin["routes"][0]["pattern"], "/admin");
            assert!(r["unanswered"].as_array().unwrap().is_empty());
            assert!(r.get("note").is_none());
            // Arguments are refused.
            let reply = rpc(
                addr,
                "tools/call",
                json!({ "name": "routes", "arguments": { "x": 1 } }),
            );
            assert_eq!(reply["result"]["isError"], true, "{reply}");
        });
        h.shutdown();
        let _ = done_tx.send(());
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    });
    rt.run(move |w| {
        let ready = ready_tx.clone();
        async move {
            let app = Router::new()
                .get("/users/{id}", ok)
                .put("/files/{*path}", ok)
                .stream_bodies(4096)
                .build(());
            let admin = (w == 0).then(|| Router::new().get("/admin", ok).build(()));
            ready.send(()).unwrap();
            giong::shutdown_signal().await;
            drop((app, admin));
        }
    })
    .unwrap();
    done_rx.recv().unwrap();
    test.join().unwrap();
    server.stop();
}

/// The `routes` answer, byte for byte, when giong-web serves an app on
/// both workers: giong-web hands its route lists to giong-mcp through a
/// hook in giong, and the text must be what it was when giong-mcp read
/// `giong_web::RouteList::live` itself.
#[cfg(feature = "web")]
#[test]
fn routes_answer_text_is_unchanged() {
    use giong_web::{Error, Req, Response, Router};

    async fn ok(_req: Req) -> Result<Response, Error> {
        Ok(Response::text("ok"))
    }

    let rt = giong::Builder::new().workers(2).build().unwrap();
    let handle = rt.handle();
    let server = open().start(&handle).unwrap();
    let addr = server.local_addr().unwrap();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let h = handle.clone();
    let test = thread::spawn(move || {
        let outcome = std::panic::catch_unwind(|| {
            ready_rx.recv().unwrap();
            ready_rx.recv().unwrap();
            let reply = rpc(
                addr,
                "tools/call",
                json!({ "name": "routes", "arguments": {} }),
            );
            let text = reply["result"]["content"][0]["text"].as_str().unwrap();
            // Where the routes were added is this file's line and column,
            // which edits above move: read them back, then compare the rest.
            let parsed: Value = giong_json::parse(text).unwrap();
            let at = |i: usize| {
                let at = parsed["apps"][0]["routes"][i]["added_at"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                assert!(at.starts_with(&format!("{}:", file!())), "{at}");
                // As the answer's JSON text writes it: a Windows path's
                // backslashes are escaped there.
                at.replace('\\', "\\\\")
            };
            let (get_at, put_at) = (at(0), at(1));
            let expected = format!(
                "{{\"apps\":[{{\"workers\":[0,1],\"routes\":[\
                 {{\"method\":\"GET\",\"pattern\":\"/users/{{id}}\",\"params\":[\"id\"],\
                 \"catch_all\":false,\"stream_limit\":4096,\"middleware\":1,\
                 \"added_at\":\"{get_at}\"}},\
                 {{\"method\":\"PUT\",\"pattern\":\"/files/{{*path}}\",\"params\":[\"path\"],\
                 \"catch_all\":true,\"stream_limit\":4096,\"middleware\":1,\
                 \"added_at\":\"{put_at}\"}}]}}],\"unanswered\":[]}}"
            );
            assert_eq!(text, expected);
        });
        h.shutdown();
        let _ = done_tx.send(());
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    });
    rt.run(move |_| {
        let ready = ready_tx.clone();
        async move {
            let app = Router::new()
                .get("/users/{id}", ok)
                .put("/files/{*path}", ok)
                .stream_bodies(4096)
                .layer(giong_web::middleware::RequestId::new())
                .build(());
            ready.send(()).unwrap();
            giong::shutdown_signal().await;
            drop(app);
        }
    })
    .unwrap();
    done_rx.recv().unwrap();
    test.join().unwrap();
    server.stop();
}

/// Without any giong-web app the answer says why the list is empty.
#[cfg(feature = "web")]
#[test]
fn routes_without_an_app_says_so() {
    with_service(open(), |addr, _| {
        let r = tool(addr, "routes", json!({}));
        assert!(r["apps"].as_array().unwrap().is_empty());
        assert!(r["note"].as_str().unwrap().contains("no giong-web app"));
    });
}

/// Keeps one HTTP/1.1 connection to `addr` busy with requests for `path`
/// until `stop` is set, `pause` apart. Returns how many were answered.
fn load(
    addr: SocketAddr,
    path: &'static str,
    pause: Duration,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> thread::JoinHandle<usize> {
    thread::spawn(move || {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: test\r\n\r\n");
        let mut answered = 0;
        let mut buf = Vec::new();
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            s.write_all(req.as_bytes()).unwrap();
            // Every answer is "HTTP/1.1 200 OK ... Content-Length: 2 ... ok".
            loop {
                let mut chunk = [0u8; 1024];
                let n = s.read(&mut chunk).unwrap();
                assert!(n > 0, "the server closed the connection");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    if buf.len() >= end + 4 + 2 {
                        buf.drain(..end + 6);
                        break;
                    }
                }
            }
            answered += 1;
            if !pause.is_zero() {
                thread::sleep(pause);
            }
        }
        answered
    })
}

/// The answer of `measure` that `right` finds nothing wrong with.
///
/// A machine that stands still while a window is measured adds time that
/// nothing in the service took, and the answer rightly says so (#1107: on a
/// macOS runner the slowest requests took 390 ms, 80 of them behind a hold).
/// A thread that only sleeps is late when the machine is, and Linux counts how
/// long each thread waited for a processor ([`waited_for_a_cpu`]): a window
/// with a wrong answer is measured again if one of the two says so, twenty
/// times at most. (On a processor taken away for half of the time, six windows in
/// ten have a wrong answer.)
fn on_a_running_machine(
    mut measure: impl FnMut() -> Value,
    right: impl Fn(&Value) -> Result<(), &'static str>,
) -> Value {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    use std::sync::{mpsc, Arc};
    let stop = Arc::new(AtomicBool::new(false));
    // How late the thread was, after every sleep. The next one counts from
    // the end of the last: the machine can stop between the two as well.
    let (tell, slept) = mpsc::channel();
    let witness = {
        let stop = stop.clone();
        thread::spawn(move || {
            const TICK: Duration = Duration::from_millis(10);
            let mut from = Instant::now();
            while !stop.load(Relaxed) {
                thread::sleep(TICK);
                let to = Instant::now();
                let over = (to - from).saturating_sub(TICK);
                let _ = tell.send((from, to, over));
                from = to;
            }
        })
    };
    let mut windows = 0;
    let (answer, found) = loop {
        windows += 1;
        let waited = waited_for_a_cpu();
        let begun = Instant::now();
        let answer = measure();
        let ended = Instant::now();
        let found = right(&answer);
        // Up to the first sleep that began after the window: one the window
        // ended in may not be over, and is the late one if the machine
        // stood still at the end.
        let mut late = Duration::ZERO;
        for (from, to, over) in &slept {
            if from > ended {
                break;
            }
            if to > begun {
                late = late.max(over);
            }
        }
        for (thread, wait) in waited_for_a_cpu() {
            let before = waited.get(&thread).copied().unwrap_or_default();
            late = late.max(wait.saturating_sub(before));
        }
        // A quarter of the shortest wait or hold these tests look for: less
        // cannot outweigh it.
        if found.is_ok() || late <= Duration::from_millis(8) || windows == 20 {
            break (answer, found);
        }
        eprintln!("window {windows}: {found:?}, the machine {late:?} late, once more");
    };
    stop.store(true, Relaxed);
    witness.join().unwrap();
    if let Err(wrong) = found {
        panic!("{wrong}: {answer}");
    }
    answer
}

/// How long each thread of this process has waited for a processor so far.
/// When something else takes the processor, a thread that mostly sleeps still
/// gets its turn within 2 ms while one that is always busy gets none for
/// 300 ms: only this shows it. Empty where the system does not say.
fn waited_for_a_cpu() -> std::collections::HashMap<std::ffi::OsString, Duration> {
    let threads = std::fs::read_dir("/proc/self/task");
    let waited = |thread: std::fs::DirEntry| {
        let stat = std::fs::read_to_string(thread.path().join("schedstat")).ok()?;
        let ns = stat.split(' ').nth(1)?.parse().ok()?;
        Some((thread.file_name(), Duration::from_nanos(ns)))
    };
    threads
        .into_iter()
        .flatten()
        .filter_map(|thread| waited(thread.ok()?))
        .collect()
}

/// A one-worker service answering HTTP/1.1 with `handler` on a loopback
/// port, and an MCP server, until the closure returns.
///
/// One at a time: each caller drives its service with five client threads
/// that send as fast as they are answered, and the tests of this file run
/// in parallel. Two of them at once on a three-core macOS runner left the
/// service's worker unscheduled for up to 177 ms, inside 1 ms sleeps: the
/// slowest requests were then the ones caught in that gap, and both
/// slow_requests verdicts were about it instead of the pool or the hold.
fn with_http_service<H, Fut>(handler: H, f: impl FnOnce(SocketAddr, SocketAddr) + Send + 'static)
where
    H: Fn(giong_http::Request) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = giong_http::Response> + 'static,
{
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A test that failed while holding it leaves it poisoned: the next one
    // still runs.
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let server = open().start(&handle).unwrap();
    let mcp = server.local_addr().unwrap();
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();
    let h = handle.clone();
    let test = thread::spawn(move || {
        let addr = addr_rx.recv().unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(mcp, addr)));
        h.shutdown();
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    });
    rt.run(move |_| {
        let handler = handler.clone();
        let addr_tx = addr_tx.clone();
        async move {
            let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            let server = giong_http::Server::new();
            giong::until_shutdown(server.serve(listener, handler)).await;
        }
    })
    .unwrap();
    test.join().unwrap();
    server.stop();
}

/// The route an answer of `slow_requests` lists under `name`.
fn route<'a>(answer: &'a Value, name: &str) -> &'a Value {
    answer["routes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["route"] == name)
        .unwrap_or_else(|| panic!("no route {name} in {answer}"))
}

/// Whether a `slow_requests` answer blames the waits for a connection for
/// the slowest `POST /checkout` requests; otherwise what is wrong with it.
fn blames_the_pool(answer: &Value) -> Result<(), &'static str> {
    let check = |right: bool, wrong| if right { Ok(()) } else { Err(wrong) };
    let checkout = route(answer, "POST /checkout");
    let verdict = &checkout["verdict"];
    check(
        checkout["requests"].as_u64().unwrap() > 50,
        "few requests were served",
    )?;
    check(
        checkout["p50_ms"].as_f64().unwrap() < 20.0,
        "half of the requests were slow",
    )?;
    check(
        verdict["cause"] == "pool_wait",
        "the cause is not pool_wait",
    )?;
    check(verdict["confidence"] != "low", "the confidence is low")?;
    // What the verdict is built from: the phase that grew most from the
    // faster half to the tail, by the whole 30 ms wait. Not its share
    // of the excess: a stall of the runner (47 ms on macOS, #387) grows
    // the tail's query and blocked time too, and with a dozen requests
    // in the tail it took the share from about 0.95 to 0.67.
    check(verdict["phase"] == "pool", "the phase is not pool")?;
    let grew = |phase: &str| {
        let key = format!("{phase}_ms");
        checkout["tail"][&key].as_f64().unwrap() - checkout["faster_half"][&key].as_f64().unwrap()
    };
    // Most of the 30 ms wait, not all of it: the tail is cut at a
    // latency bucket, so it also holds a few requests that waited for
    // no connection and were slow for another reason (a runner stall).
    // On macOS 116 tail requests averaged 28.6 ms of pool wait, one of
    // them slow at 63 ms with none. Pool still grew the most of any
    // phase.
    check(grew("pool") >= 25.0, "the tail waited little for the pool")?;
    for phase in [
        "read", "poll", "query", "upstream", "other", "write", "blocked",
    ] {
        check(grew("pool") > grew(phase), "another phase grew more")?;
    }
    // The slow request the verdict comes from: the one that waited
    // longest for a connection. Not necessarily the slowest of all: on a
    // loaded runner (Windows Server schedules threads in long slices) a
    // request can be slowest because the system did not run the worker
    // at all, which no wait explains (as in the blocker test below).
    let waited = |s: &Value| s["pool"]["longest_ms"].as_f64().unwrap_or(-1.0);
    let worst = checkout["slowest"]
        .as_array()
        .unwrap()
        .iter()
        .max_by(|a, b| waited(a).total_cmp(&waited(b)))
        .unwrap();
    check(
        worst["pool"]["what"] == "postgres",
        "the longest wait is not for postgres",
    )?;
    check(
        waited(worst) >= 29.0,
        "the longest wait for the pool is short",
    )
}

#[test]
fn slow_requests_blame_a_pool_that_makes_requests_wait() {
    use giong::observe::{Route, Wait};
    static CHECKOUT: Route = Route::from_static("POST /checkout");
    let handler = move |req: giong_http::Request| {
        let path = req.path().to_owned();
        async move {
            if path == "/checkout" {
                observe::set_route(&CHECKOUT);
                // One request in ten waits 30 ms for a connection; every
                // query takes 1 ms.
                let n = COUNT.with(|c| {
                    c.set(c.get() + 1);
                    c.get()
                });
                if n % 10 == 0 {
                    let _wait = observe::wait(Wait::Pool, "postgres");
                    giong::time::sleep(Duration::from_millis(30)).await;
                }
                let _query = observe::wait(Wait::Query, "postgres");
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            giong_http::Response::text("ok")
        }
    };
    thread_local! { static COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }
    with_http_service(handler, |mcp, addr| {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let clients: Vec<_> = (0..4)
            .map(|_| load(addr, "/checkout", Duration::ZERO, stop.clone()))
            .collect();
        let health = load(addr, "/health", Duration::from_millis(5), stop.clone());
        thread::sleep(Duration::from_millis(100));
        // The p95 tail: the one request in ten that waits for a connection
        // fills it, so it is about pool waits however the runner stalls. A
        // stall while another task polls is blocked time for every request
        // in flight; at p99 a few stalls of 65 ms (macOS, with timers late
        // too) filled the eleven-request tail and made "worker_blocked" win.
        let answer = on_a_running_machine(
            || {
                tool(
                    mcp,
                    "slow_requests",
                    json!({ "duration_ms": 1500, "quantile": 0.95 }),
                )
            },
            blames_the_pool,
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let served: usize = clients.into_iter().map(|c| c.join().unwrap()).sum();
        health.join().unwrap();
        assert!(served > 100, "{served}");

        if std::env::var_os("SHOW_ANSWER").is_some() {
            println!("{}", giong_json::to_string_pretty(&answer));
        }
        let checkout = route(&answer, "POST /checkout");
        assert!(checkout["p99_ms"].as_f64().unwrap() >= 30.0, "{answer}");
        assert!(checkout["verdict"]["suggestion"]
            .as_str()
            .unwrap()
            .contains("postgres pool"));
        assert_eq!(checkout["slowest"][0]["protocol"], "http/1.1", "{answer}");
        assert!(answer["summary"]
            .as_str()
            .unwrap()
            .starts_with("POST /checkout: p95"));
        // Requests no code named.
        let health = route(&answer, "(no route)");
        assert!(health["requests"].as_u64().unwrap() > 10, "{answer}");
        // Tracing is off again.
        let overview = tool(mcp, "overview", json!({}));
        assert!(overview.is_object());
    });
}

/// Whether a `slow_requests` answer about `GET /fast` blames the holds of
/// `GET /report` for them; otherwise what is wrong with it.
fn names_the_report(answer: &Value) -> Result<(), &'static str> {
    let check = |right: bool, wrong| if right { Ok(()) } else { Err(wrong) };
    check(
        answer["routes"].as_array().unwrap().len() == 1,
        "not one route",
    )?;
    let fast = route(answer, "GET /fast");
    let verdict = &fast["verdict"];
    check(
        verdict["cause"] == "worker_blocked",
        "the cause is not worker_blocked",
    )?;
    check(
        verdict["suggestion"]
            .as_str()
            .unwrap()
            .contains("GET /report"),
        "the suggestion does not name GET /report",
    )?;
    // The slow request the verdict's culprit comes from: the one held
    // longest. Not necessarily the slowest of all: on a loaded runner
    // (Windows Server schedules threads in long slices) a request can be
    // slowest because the system did not run the worker at all, which no
    // task's hold explains and none is blamed for.
    let held = |s: &Value| s["blocked_by"]["held_ms"].as_f64().unwrap_or(-1.0);
    let worst = fast["slowest"]
        .as_array()
        .unwrap()
        .iter()
        .max_by(|a, b| held(a).total_cmp(&held(b)))
        .unwrap();
    check(
        worst["blocked_by"]["route"] == "GET /report",
        "the longest hold is not GET /report's",
    )?;
    // That request spent its time behind the hold. Not the tail's mean:
    // latencies are bucketed to a quarter, so on a slow runner (#381)
    // the tail took in hundreds of `/fast` requests that were never
    // behind one of the few holds.
    check(
        worst["blocked_ms"].as_f64().unwrap() >= 10.0,
        "the request held longest did not wait behind the hold",
    )?;
    let lp = &answer["long_polls"][0];
    check(
        lp["giong_http_connection"] == true,
        "the longest poll is not a connection's",
    )?;
    check(
        lp["max_ms"].as_f64().unwrap() >= 40.0,
        "the longest poll is shorter than a hold",
    )
}

#[test]
fn slow_requests_name_the_route_that_blocks_the_worker() {
    use giong::observe::Route;
    static REPORT: Route = Route::from_static("GET /report");
    static FAST: Route = Route::from_static("GET /fast");
    // `/fast` requests in their handler right now. `/report` blocks only
    // while one is: on one worker, a hold that starts between `/fast`
    // requests delays none of them (on macOS the four clients fell into
    // step with the 1 ms timer, and every hold missed them).
    static FAST_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    // `/fast` requests served so far, to size the tail to this runner.
    static FAST_DONE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let handler = |req: giong_http::Request| {
        let path = req.path().to_owned();
        async move {
            use std::sync::atomic::Ordering::Relaxed;
            if path == "/report" {
                observe::set_route(&REPORT);
                for _ in 0..1000 {
                    if FAST_IN_FLIGHT.load(Relaxed) > 0 {
                        break;
                    }
                    giong::yield_now().await;
                }
                // A blocking call on the I/O worker. Longer on Windows:
                // there the requests behind a 40 ms hold also waited about
                // 50 ms more, the worker not run after its sleep (Windows
                // Server gives threads long slices, and the four clients
                // keep the CPUs busy). That time is rightly no one's, and
                // the larger half of their extra time made the verdict
                // "unattributed_wait"; a hold longer than such a wait stays
                // the larger half.
                let hold = if cfg!(windows) { 200 } else { 40 };
                std::thread::sleep(Duration::from_millis(hold));
            } else {
                observe::set_route(&FAST);
                FAST_IN_FLIGHT.fetch_add(1, Relaxed);
                giong::time::sleep(Duration::from_millis(1)).await;
                FAST_IN_FLIGHT.fetch_sub(1, Relaxed);
                FAST_DONE.fetch_add(1, Relaxed);
            }
            giong_http::Response::text("ok")
        }
    };
    with_http_service(handler, |mcp, addr| {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fast: Vec<_> = (0..4)
            .map(|_| load(addr, "/fast", Duration::ZERO, stop.clone()))
            .collect();
        let report = load(addr, "/report", Duration::from_millis(100), stop.clone());
        thread::sleep(Duration::from_millis(100));
        // The tail is sized to this runner: about 8 requests. The holds
        // delay only the few `/fast` requests in flight when one starts
        // (about 3 per hold, 11 to 15 holds in the window), so the tail
        // must stay well inside those 30 to 45. A fixed quantile does not:
        // p99 of ~3,800 requests fell among the 1 ms ones when the held
        // requests were fewer than 1% (the tail was then rightly
        // "uniformly this slow"), and p99.9 of the 1,136 requests a slow
        // Windows runner served was one request, which the scheduler
        // rather than the hold had made slowest (#744).
        let counted = FAST_DONE.load(std::sync::atomic::Ordering::Relaxed);
        thread::sleep(Duration::from_millis(300));
        let rate = FAST_DONE.load(std::sync::atomic::Ordering::Relaxed) - counted;
        let expected = (rate * 5).max(1) as f64;
        let quantile = (1.0 - 8.0 / expected).clamp(0.99, 0.999);
        let answer = on_a_running_machine(
            || {
                tool(
                    mcp,
                    "slow_requests",
                    json!({ "duration_ms": 1500, "route": "/fast", "quantile": quantile }),
                )
            },
            names_the_report,
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for c in fast {
            c.join().unwrap();
        }
        report.join().unwrap();

        if std::env::var_os("SHOW_ANSWER").is_some() {
            println!("{}", giong_json::to_string_pretty(&answer));
        }
    });
}

/// Work under a grant sees itself through a server that it started, and not
/// what that keeps from it: other grants with their refusals, and what is
/// gathered for whoever watches the service.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_server_shows_what_the_work_that_started_it_may_see() {
    use giong::grant::Grant;
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let service = rt.handle();
    let (tell, told) = mpsc::channel();
    /// Ends the service, also when the test fails.
    struct Stop(giong::Handle);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.shutdown();
        }
    }
    let stop = Stop(service.clone());
    let test = thread::spawn(move || {
        let Stop(handle) = &stop;
        let ((plain, granted), _kept): ((McpServer, McpServer), Grant) = told.recv().unwrap();
        let look = |server: &McpServer| {
            let at = server.local_addr().unwrap();
            let seen = tool(at, "grants", json!({}));
            let of = |list: &str, key: &str| -> Vec<String> {
                let all = seen[list].as_array().unwrap().iter();
                let names = all.map(|one| one[key].as_str().unwrap().to_owned());
                names.collect()
            };
            let overview = tool(at, "overview", json!({}));
            assert_eq!(overview["workers"].as_array().unwrap().len(), 1);
            // Says so, rather than that there was nothing.
            let refused = ["profile", "slow_requests"].map(|name| {
                let call = json!({ "name": name, "arguments": { "duration_ms": 300 } });
                let answer = &rpc(at, "tools/call", call)["result"];
                let text = answer["content"][0]["text"].as_str().unwrap();
                let refused = text.contains("under a capability grant started this server");
                assert_eq!(answer["isError"], refused, "{text}");
                refused
            });
            (of("grants", "label"), of("decisions", "grant"), refused)
        };
        let all = look(&plain);
        assert!(all.0.iter().any(|l| l == "tenant"), "{all:?}");
        assert!(all.1.iter().any(|l| l == "tenant"), "{all:?}");
        assert_eq!(all.2, [false; 2]);
        assert!(!handle.is_profiling() && !handle.is_request_tracing());
        let own = vec!["plugin".to_owned()];
        assert_eq!(look(&granted), (own.clone(), vec![], [true; 2]));
        assert!(!handle.is_profiling() && !handle.is_request_tracing());
        // Also while others gather both: that is not for this work to see.
        handle.set_profiling(true);
        handle.set_request_tracing(true);
        assert_eq!(look(&granted), (own, vec![], [true; 2]));
        assert!(handle.is_profiling() && handle.is_request_tracing());
    });
    rt.run(move |_| {
        let (service, tell) = (service.clone(), tell.clone());
        async move {
            let tenant = Grant::builder("tenant").build().unwrap();
            let refused = tenant.scope(|| giong::net::TcpStream::connect("192.0.2.1:9"));
            refused.await.unwrap_err();
            let plugin = Grant::builder("plugin")
                .listen("127.0.0.1:0")
                .build()
                .unwrap();
            let start = || open().start(&service).unwrap();
            let servers = (start(), plugin.scope(|| async { start() }).await);
            tell.send((servers, tenant)).unwrap();
            // Something for a profile to show.
            let _busy = giong::spawn(async {
                loop {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
            });
            giong::shutdown_signal().await;
        }
    })
    .unwrap();
    test.join().unwrap();
}

/// The server works under the grants of the work that starts it: that work
/// needs the grant to listen.
#[cfg(feature = "unstable-grants")]
#[test]
fn starting_a_server_needs_a_grant() {
    use giong::grant::Grant;
    let denied = |config: Config| {
        let e = config.start(&giong::handle()).expect_err("it started");
        assert_eq!(giong::error::code(&e), Some(Code::GrantDenied), "{e}");
        assert!(giong::grant::is_refusal(&e), "{e}");
    };
    giong::block_on(async {
        let nothing = Grant::builder("nothing").build().unwrap();
        let work = async { denied(Config::tcp("127.0.0.1:0").allow_unauthenticated()) };
        nothing.scope(|| work).await;
        let listen = Grant::builder("listen").listen("127.0.0.1:0").build();
        let work = async {
            let config = Config::tcp("127.0.0.1:0").allow_unauthenticated();
            drop(config.start(&giong::handle()).unwrap());
        };
        listen.unwrap().scope(|| work).await;
        #[cfg(unix)]
        {
            use giong::grant::Access;
            // A rule names no link, and the directory is behind one on macOS.
            let tmp = std::env::temp_dir().canonicalize().unwrap();
            let base = tmp.join(format!("giong-mcp-g-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(base.join("in")).unwrap();
            std::fs::create_dir_all(base.join("out")).unwrap();
            let (dir, out) = (base.join("in"), base.join("out"));
            std::os::unix::fs::symlink(&out, dir.join("link")).unwrap();
            let grant = Grant::builder("one directory")
                .files(&dir, Access::ReadWrite)
                .build()
                .unwrap();
            let work = async {
                denied(Config::unix(out.join("mcp.sock")));
                denied(Config::unix(dir.join("link/mcp.sock")));
                assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
                let granted = Config::unix(dir.join("mcp.sock"));
                drop(granted.start(&giong::handle()).unwrap());
            };
            grant.scope(|| work).await;
            std::fs::remove_dir_all(&base).unwrap();
        }
    });
}

/// The socket file is made, and removed, in the directory the grant was built
/// for, also when another directory has taken its name.
#[cfg(all(feature = "unstable-grants", target_os = "linux"))]
#[test]
fn a_unix_socket_is_bound_where_it_was_granted() {
    use giong::grant::{Access, Grant};
    // A rule names no link, and the directory is behind one on macOS.
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    let base = tmp.join(format!("giong-mcp-dir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("run")).unwrap();
    let (dir, moved) = (base.join("run"), base.join("moved"));
    let grant = Grant::builder("one directory")
        .files(&dir, Access::ReadWrite)
        .build()
        .unwrap();
    std::fs::rename(&dir, &moved).unwrap();
    std::fs::create_dir(&dir).unwrap();
    let count = |dir: &std::path::Path| std::fs::read_dir(dir).unwrap().count();
    let path = dir.join("mcp.sock");
    let work = async {
        let server = Config::unix(&path).start(&giong::handle()).unwrap();
        assert_eq!(server.unix_path(), Some(&*path));
        assert_eq!((count(&dir), count(&moved)), (0, 1));
        drop(unix_connect(&moved.join("mcp.sock")));
        drop(server);
        assert_eq!((count(&dir), count(&moved)), (0, 0));
    };
    giong::block_on(grant.scope(|| work));
    std::fs::remove_dir_all(&base).unwrap();
}
