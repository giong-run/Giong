//! Engines the gateway starts itself (`Launch`): started on the first
//! request, stopped when idle, errors when they cannot start, and exclusive
//! groups. The engine is this test binary run again as a mock engine (the
//! `mock_engine_process` test, which does nothing in a normal run).

use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong_gateway::{Backend, Engine, ErrorKind, Gateway, Launch, Model};
use giong_http::client::Client;
use giong_http::{Request, Response, Server};

/// The port the mock engine listens on, when this binary runs as one.
const PORT_VAR: &str = "GIONG_GATEWAY_TEST_ENGINE_PORT";
/// Milliseconds the mock waits before it listens.
const DELAY_VAR: &str = "GIONG_GATEWAY_TEST_ENGINE_DELAY_MS";
/// An exit code the mock exits with at once.
const EXIT_VAR: &str = "GIONG_GATEWAY_TEST_ENGINE_EXIT";

/// Not a test of its own: the mock engine, when the gateway starts this
/// binary with [`PORT_VAR`] set. It answers `GET` (the health check) with
/// `200` and a chat with its own port, so a test can tell engines apart.
#[test]
fn mock_engine_process() {
    let Ok(port) = std::env::var(PORT_VAR) else {
        return;
    };
    if let Ok(code) = std::env::var(EXIT_VAR) {
        std::process::exit(code.parse().unwrap());
    }
    let delay = std::env::var(DELAY_VAR).map_or(0, |d| d.parse().unwrap());
    giong::block_on(async move {
        giong::time::sleep(Duration::from_millis(delay)).await;
        let listener = TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
        Server::new()
            .serve(listener, move |req: Request| {
                let port = port.clone();
                async move {
                    if req.method() == "GET" {
                        return Response::new(200)
                            .header("content-type", "application/json")
                            .body(r#"{"status":"ok"}"#);
                    }
                    Response::new(200)
                        .header("content-type", "application/json")
                        .body(format!(
                            r#"{{"id":"c","object":"chat.completion","choices":[{{"index":0,"message":{{"role":"assistant","content":"port {port}"}},"finish_reason":"stop"}}]}}"#
                        ))
                }
            })
            .await;
    });
}

/// A launch of the mock engine on the backend's `{port}`.
fn mock_launch() -> Launch {
    Launch::command(std::env::current_exe().unwrap().to_str().unwrap())
        .args([
            "mock_engine_process",
            "--exact",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env(PORT_VAR, "{port}")
}

fn launched(launch: Launch) -> Backend {
    Backend::url("http://127.0.0.1:{port}")
        .engine(Engine::LlamaCpp)
        .launch(launch)
}

/// Serves `gateway` on a free loopback port; its base URL.
fn front(gateway: Gateway) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    giong::spawn(async move {
        Server::new().serve(listener, gateway).await;
    });
    url
}

fn run<F: std::future::Future<Output = ()>>(f: F) {
    giong::block_on(async {
        giong::time::timeout(Duration::from_secs(60), f)
            .await
            .expect("the test took over 60 s");
    });
}

async fn chat(url: &str, model: &str) -> giong_http::client::Response {
    Client::new()
        .post(&format!("{url}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(format!(r#"{{"model":"{model}"}}"#))
        .send()
        .await
        .unwrap()
}

/// The body of an answer, as text.
fn text(r: &giong_http::client::Response) -> &str {
    std::str::from_utf8(r.body()).unwrap_or("not UTF-8")
}

/// Whether the gateway's answer says that another program took an engine's
/// `{port}` before the engine was started. The gateway picks the port when
/// it is built and checks it again just before it starts the engine; a
/// program outside this test that binds the same number in between makes
/// the start fail. That is not what these tests are about, so a test that
/// meets it builds its gateway again, with new ports. Who held the port is
/// printed, to find that program. (Issue #1002, on CI, was no such
/// program: an engine forked by another test of this binary held a copy of
/// the gateway's own probe until its exec, which the gateway now rules
/// out.)
fn port_taken(r: &giong_http::client::Response) -> bool {
    let Some(rest) = text(r).split("another program listens on its port ").nth(1) else {
        return false;
    };
    if r.header("giong-error") != Some("GIONG-E4412") {
        return false;
    }
    let port: u16 = rest
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    eprintln!(
        "port {port} was taken before the engine started ({}); building the gateway again",
        holder(port)
    );
    true
}

/// Tries `attempt` until it is not refused by a taken port ([`port_taken`]),
/// at most five times.
async fn with_free_ports<T, F, Fut>(mut attempt: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    for _ in 0..5 {
        if let Some(t) = attempt().await {
            return t;
        }
    }
    panic!("an engine's port was taken five times in a row");
}

/// The processes with a TCP socket on `port` (Linux: /proc), for the
/// message of [`port_taken`].
fn holder(port: u16) -> String {
    #[cfg(target_os = "linux")]
    {
        let want = format!(":{port:04X}");
        let mut inodes = Vec::new();
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let Ok(text) = std::fs::read_to_string(table) else {
                continue;
            };
            for line in text.lines().skip(1) {
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() > 9 && f[1].ends_with(&want) {
                    inodes.push((format!("socket:[{}]", f[9]), f[3].to_owned()));
                }
            }
        }
        if inodes.is_empty() {
            return "no TCP socket on it any more".into();
        }
        let mut found = Vec::new();
        for pid in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            if !pid
                .file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
            {
                continue;
            }
            let Ok(fds) = std::fs::read_dir(pid.path().join("fd")) else {
                continue;
            };
            for fd in fds.flatten() {
                let Ok(link) = std::fs::read_link(fd.path()) else {
                    continue;
                };
                if let Some((_, state)) =
                    inodes.iter().find(|(i, _)| link.as_os_str() == i.as_str())
                {
                    let cmd = std::fs::read(pid.path().join("cmdline")).unwrap_or_default();
                    let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
                    found.push(format!(
                        "pid {} state {state}: {}",
                        pid.file_name().to_string_lossy(),
                        cmd.trim()
                    ));
                }
            }
        }
        if found.is_empty() {
            format!("sockets {inodes:?}, no process of this user holds them")
        } else {
            found.join("; ")
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = port;
        "holder not known off Linux".into()
    }
}

/// Whether something answers `GET {engine}/health`.
async fn up(engine: &str) -> bool {
    Client::new()
        .get(&format!("{engine}/health"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .is_ok()
}

/// The resolved URL of a model's first backend (its `{port}` filled in).
fn engine_url(g: &Gateway, model: usize) -> String {
    g.status().models()[model].backends()[0].url().to_owned()
}

#[test]
fn starts_an_engine_on_the_first_request_and_stops_it_when_idle() {
    run(async {
        // All of it is tried again when a port was taken: the engine lets go
        // of its own when it stops, and the second start finds it free or not.
        with_free_ports(|| async {
            let g = Gateway::builder()
                .model(
                    Model::new("m")
                        .backend(launched(mock_launch().idle_ttl(Duration::from_secs(1)))),
                )
                .build()
                .unwrap();
            let engine = engine_url(&g, 0);
            assert!(!engine.contains("{port}"), "{engine}");
            // Nothing runs before a request.
            assert!(!up(&engine).await);
            let url = front(g);
            let r = chat(&url, "m").await;
            if port_taken(&r) {
                return None;
            }
            assert_eq!(r.status(), 200, "{}", text(&r));
            let port = engine.rsplit(':').next().unwrap();
            assert!(text(&r).contains(&format!("port {port}")));
            assert!(up(&engine).await);
            // A second without requests: stopped.
            let idle = Instant::now();
            while up(&engine).await {
                assert!(idle.elapsed() < Duration::from_secs(15), "never stopped");
                giong::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(idle.elapsed() >= Duration::from_millis(500));
            // The next request starts it again.
            let r = chat(&url, "m").await;
            if port_taken(&r) {
                return None;
            }
            assert_eq!(r.status(), 200, "{}", text(&r));
            assert!(up(&engine).await);
            Some(())
        })
        .await;
    });
}

/// The kernel takes an io_uring down some milliseconds after the process that
/// had it is gone, and until then the listener in it keeps the engine's port.
/// A request that comes while the engine stops starts it again all the same: it
/// was told that another program listens on that port.
#[test]
fn an_engine_starts_again_the_moment_it_has_stopped() {
    run(async {
        with_free_ports(|| async {
            let g = Gateway::builder()
                .model(
                    Model::new("m")
                        .backend(launched(mock_launch().idle_ttl(Duration::from_secs(1)))),
                )
                .build()
                .unwrap();
            let url = front(g.clone());
            let r = chat(&url, "m").await;
            if port_taken(&r) {
                return None;
            }
            assert_eq!(r.status(), 200, "{}", text(&r));
            for _ in 0..3 {
                // Set aside: it stops, or has stopped.
                while g.status().models()[0].backends()[0].healthy() {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
                let asked = Instant::now();
                let r = chat(&url, "m").await;
                // Another program has the port only if it kept it for the
                // whole second that a start waits. Sooner is the fault.
                if asked.elapsed() >= Duration::from_secs(1) && port_taken(&r) {
                    return None;
                }
                assert_eq!(r.status(), 200, "{}", text(&r));
            }
            Some(())
        })
        .await;
    });
}

#[test]
fn a_command_that_is_not_there_is_e4414() {
    run(async {
        let (url, r) = with_free_ports(|| async {
            let g = Gateway::builder()
                .model(
                    Model::new("m")
                        .backend(launched(Launch::command("/nonexistent/giong-test-engine"))),
                )
                .build()
                .unwrap();
            let url = front(g);
            let r = chat(&url, "m").await;
            (!port_taken(&r)).then_some((url, r))
        })
        .await;
        assert_eq!(r.status(), 503);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4414"));
        let text = std::str::from_utf8(r.body()).unwrap();
        assert!(text.contains("/nonexistent/giong-test-engine"), "{text}");
        // Not tried again at once: the same error, without a new start.
        let r = chat(&url, "m").await;
        assert_eq!(r.header("giong-error"), Some("GIONG-E4414"));
    });
}

#[test]
fn an_engine_that_exits_while_starting_is_e4412() {
    run(async {
        let r = with_free_ports(|| async {
            let g = Gateway::builder()
                .model(Model::new("m").backend(launched(mock_launch().env(EXIT_VAR, "3"))))
                .build()
                .unwrap();
            let r = chat(&front(g), "m").await;
            (!port_taken(&r)).then_some(r)
        })
        .await;
        assert_eq!(r.status(), 503);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4412"));
        let text = std::str::from_utf8(r.body()).unwrap();
        assert!(text.contains("exited while starting"), "{text}");
    });
}

#[test]
fn an_engine_whose_port_another_program_holds_is_not_started() {
    run(async {
        // Another program on the port, answering every health check.
        let stranger = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = stranger.local_addr().unwrap().port();
        giong::spawn(async move {
            Server::new()
                .serve(stranger, |_req: Request| async {
                    Response::new(200).body("{}")
                })
                .await;
        });
        let g = Gateway::builder()
            .model(
                Model::new("m").backend(
                    Backend::url(&format!("http://127.0.0.1:{port}"))
                        .engine(Engine::LlamaCpp)
                        .launch(mock_launch()),
                ),
            )
            .build()
            .unwrap();
        let url = front(g);
        let r = chat(&url, "m").await;
        assert_eq!(r.status(), 503);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4412"));
        let text = std::str::from_utf8(r.body()).unwrap();
        assert!(
            text.contains(&format!("another program listens on its port {port}")),
            "{text}"
        );
    });
}

#[test]
fn ports_for_engines_are_below_the_ephemeral_range_and_differ() {
    let g = Gateway::builder()
        .model(Model::new("a").backend(launched(mock_launch())))
        .model(Model::new("b").backend(launched(mock_launch())))
        .build()
        .unwrap();
    let port = |m: usize| -> u16 {
        engine_url(&g, m)
            .rsplit(':')
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    let (a, b) = (port(0), port(1));
    assert!(
        (20_000..32_768).contains(&a) && (20_000..32_768).contains(&b),
        "{a} {b}"
    );
    assert_ne!(a, b);
}

#[test]
fn an_engine_that_is_not_ready_in_time_is_e4413_and_stopped() {
    run(async {
        let (engine, began, r) = with_free_ports(|| async {
            let g = Gateway::builder()
                .model(
                    Model::new("m").backend(launched(
                        mock_launch()
                            .env(DELAY_VAR, "4000")
                            .start_timeout(Duration::from_secs(1)),
                    )),
                )
                .build()
                .unwrap();
            let engine = engine_url(&g, 0);
            let url = front(g);
            let began = Instant::now();
            let r = chat(&url, "m").await;
            (!port_taken(&r)).then_some((engine, began, r))
        })
        .await;
        assert_eq!(r.header("giong-error"), Some("GIONG-E4413"));
        assert!(began.elapsed() >= Duration::from_millis(900));
        // It was stopped: it never gets to listen.
        giong::time::sleep(Duration::from_millis(4500)).await;
        assert!(!up(&engine).await);
    });
}

#[test]
fn an_exclusive_group_runs_one_engine_at_a_time() {
    run(async {
        with_free_ports(|| async {
            let g = Gateway::builder()
                .model(Model::new("a").backend(launched(mock_launch().exclusive_group("gpu"))))
                .model(Model::new("b").backend(launched(mock_launch().exclusive_group("gpu"))))
                .build()
                .unwrap();
            let (a, b) = (engine_url(&g, 0), engine_url(&g, 1));
            assert_ne!(a, b);
            let url = front(g);
            // Each one's request stops the other first; the last starts one
            // that ran before.
            for (model, on, off) in [("a", &a, &b), ("b", &b, &a), ("a", &a, &b)] {
                let r = chat(&url, model).await;
                if port_taken(&r) {
                    return None;
                }
                assert_eq!(r.status(), 200, "{model}: {}", text(&r));
                assert!(up(on).await && !up(off).await, "after {model}'s request");
            }
            Some(())
        })
        .await;
    });
}

#[test]
fn a_port_placeholder_needs_a_launch() {
    let e = Gateway::builder()
        .model(Model::new("m").backend(Backend::url("http://127.0.0.1:{port}")))
        .build()
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Config);
    assert!(e.to_string().contains("{port}"), "{e}");
}
