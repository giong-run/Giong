//! A sealed gateway (`Builder::seal`): it starts its engine through the
//! launch helper, sends the key of a file it read into the key vault, signs
//! and logs receipts through the files it opened before, and can no longer
//! open a file or run a program. A sealed process stays
//! sealed, so each case runs in a copy of this test binary of its own (the
//! `child` test, which does nothing in a normal run); the engine is this
//! binary again (`mock_engine_process`).

#![cfg(target_os = "linux")]

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong::sandbox::{Layer, LayerState, Sandbox};
use giong_gateway::{Backend, Engine, ErrorKind, Gateway, Launch, Model, Receipts};
use giong_http::client::Client;
use giong_http::{Request, Response, Server};

const CASE: &str = "GIONG_GATEWAY_SEAL_CASE";
/// The folder of a case: its receipts' log, which the test reads once the
/// sealed process has exited.
const DIR: &str = "GIONG_GATEWAY_SEAL_DIR";
const PORT_VAR: &str = "GIONG_GATEWAY_TEST_ENGINE_PORT";
const KEY_VAR: &str = "GIONG_GATEWAY_TEST_ENGINE_KEY";
const KEY: &str = "sk-from-a-file-31";
/// How long a case asks for the answer it expects before it fails with the
/// last one it got. A case takes a second or two; with ThreadSanitizer, a
/// few more.
const ANSWER_WITHIN: Duration = Duration::from_secs(120);
/// How long a case's process may run, and how long after it the launch
/// helper and the engine may: past it the test fails with what they wrote.
const CASE_WITHIN: Duration = Duration::from_secs(240);
const HELPER_WITHIN: Duration = Duration::from_secs(60);

/// The folder of `case`, empty.
fn case_dir(case: &str) -> std::path::PathBuf {
    let dir =
        std::env::temp_dir().join(format!("giong-gateway-seal-{case}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Reads `from` on a thread of its own: what it has read so far, and a
/// channel that is told when `from` is at its end.
fn collect(mut from: impl Read + Send + 'static) -> (Arc<Mutex<Vec<u8>>>, mpsc::Receiver<()>) {
    let read = Arc::new(Mutex::new(Vec::new()));
    let (ended, end) = mpsc::channel();
    let to = read.clone();
    std::thread::spawn(move || {
        let mut piece = [0u8; 4096];
        while let Ok(n @ 1..) = from.read(&mut piece) {
            to.lock().unwrap().extend_from_slice(&piece[..n]);
        }
        let _ = ended.send(());
    });
    (read, end)
}

/// Runs `case` in a copy of this binary, with `dir` its folder; returns its
/// stderr.
///
/// The launch helper and the engine have the case's stdout and stderr too,
/// so the two are at their end once the helper has stopped the engine and
/// exited. A case that does not end, or a helper that outlives it, fails
/// the test with what was written until then: nothing here waits without
/// a limit.
fn run_case(case: &str, dir: &std::path::Path) -> String {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(CASE, case)
        .env(DIR, dir)
        .env("ASAN_OPTIONS", "detect_leaks=0")
        .env_remove("GIONG_SANDBOX")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (stdout, stdout_end) = collect(child.stdout.take().unwrap());
    let (stderr, stderr_end) = collect(child.stderr.take().unwrap());
    let began = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if began.elapsed() > CASE_WITHIN {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let ended = Instant::now();
    let closed = [stdout_end, stderr_end].iter().all(|end| {
        end.recv_timeout(HELPER_WITHIN.saturating_sub(ended.elapsed()))
            .is_ok()
    });
    let text = |read: &Mutex<Vec<u8>>| String::from_utf8_lossy(&read.lock().unwrap()).into_owned();
    let (stdout, stderr) = (text(&stdout), text(&stderr));
    let Some(status) = status else {
        panic!("case {case} did not end within {CASE_WITHIN:?}:\n{stdout}\n{stderr}");
    };
    assert!(
        closed,
        "{HELPER_WITHIN:?} after case {case} ended ({status}), its launch helper or its \
         engine still runs:\n{stdout}\n{stderr}"
    );
    assert!(
        status.success() && stdout.contains("1 passed"),
        "case {case} failed:\n{stdout}\n{stderr}"
    );
    stderr
}

#[test]
fn child() {
    let Ok(case) = std::env::var(CASE) else {
        return;
    };
    match case.as_str() {
        "sealed" => case_sealed(),
        "no_sandbox" => case_no_sandbox(),
        "port_taken" => case_port_taken(),
        other => panic!("unknown case {other}"),
    }
}

/// Not a test of its own: the mock engine, when this binary runs with
/// [`PORT_VAR`]. It answers the health check, and a chat with its port
/// when the request carries the key [`KEY_VAR`] names, 401 otherwise.
#[test]
fn mock_engine_process() {
    let Ok(port) = std::env::var(PORT_VAR) else {
        return;
    };
    let key = std::env::var(KEY_VAR).unwrap();
    giong::block_on(async move {
        let listener = TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
        Server::new()
            .serve(listener, move |req: Request| {
                let (port, key) = (port.clone(), key.clone());
                async move {
                    if req.method() == "GET" {
                        return Response::new(200).body(r#"{"status":"ok"}"#);
                    }
                    let bearer = req.header_str("authorization") == Some(&format!("Bearer {key}"));
                    let x_api_key = req.header_str("x-api-key") == Some(key.as_str());
                    if !(bearer && x_api_key) {
                        return Response::new(401).body("wrong key");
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

/// A gateway that seals, with one launched engine whose key is in a file
/// (removed once the gateway is built: it reads the one it has open), and
/// signed receipts logged in the case's folder.
fn sealed_gateway() -> giong_gateway::Gateway {
    let dir = std::path::PathBuf::from(std::env::var(DIR).unwrap());
    let key_file = dir.join("upstream-key");
    std::fs::write(&key_file, format!("{KEY}\n")).unwrap();
    // The ML-DSA-65 key of giong-tls's tests (no file of the repository is
    // read at run time).
    let receipt_key = dir.join("receipt-key.pem");
    std::fs::write(
        &receipt_key,
        include_bytes!("../../giong-tls/tests/data/mldsa/client.key"),
    )
    .unwrap();
    let launch = Launch::command(std::env::current_exe().unwrap().to_str().unwrap())
        .args([
            "mock_engine_process",
            "--exact",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env(PORT_VAR, "{port}")
        .env(KEY_VAR, KEY);
    let gateway = Gateway::builder()
        .seal(true)
        .receipts(Receipts::new(&receipt_key, dir.join("log")))
        .model(
            Model::new("m").backend(
                Backend::url("http://127.0.0.1:{port}")
                    .engine(Engine::LlamaCpp)
                    .api_key_file(&key_file)
                    .launch(launch),
            ),
        )
        .build()
        .unwrap();
    for file in [key_file, receipt_key] {
        std::fs::remove_file(file).unwrap();
    }
    gateway
}

/// A port for the gateway in 10000-19999, tried until one binds: below
/// every ephemeral range, so that no `bind(0)` is handed it, and below the
/// ports the gateway picks for an engine's `{port}` (20000 up). A gateway
/// that listens on its engine's own port refuses every start of it, since
/// a program listens there: one case in 12,768 when this was 20000 up.
fn serve_port(attempt: u16) -> u16 {
    10000
        + ((std::process::id() as u16)
            .wrapping_mul(7)
            .wrapping_add(attempt * 101))
            % 10000
}

async fn chat(port: u16) -> Result<giong_http::client::Response, giong_http::client::Error> {
    Client::new()
        .post(&format!("http://127.0.0.1:{port}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(r#"{"model":"m"}"#)
        .send()
        .await
}

/// Serves `gateway` on a free port, and asks for a chat until the answer
/// has `status`; panics with the last answer when none has it within
/// [`ANSWER_WITHIN`].
async fn serve_until(gateway: Gateway, status: u16) -> (u16, giong_http::client::Response) {
    for attempt in 0..5 {
        let port = serve_port(attempt);
        let g = gateway.clone();
        let serving = giong::spawn(async move { g.serve(port_addr(port)).await });
        let began = Instant::now();
        while !serving.is_finished() {
            let last = match chat(port).await {
                Ok(r) if r.status() == status => return (port, r),
                Ok(r) => format!(
                    "{} {}: {}",
                    r.status(),
                    r.header("giong-error").unwrap_or("(no giong-error)"),
                    String::from_utf8_lossy(r.body())
                ),
                Err(e) => format!("no answer: {e}"),
            };
            assert!(
                began.elapsed() < ANSWER_WITHIN,
                "no answer with status {status} within {ANSWER_WITHIN:?} of serving on port \
                 {port}; the last: {last}"
            );
            giong::time::sleep(Duration::from_millis(50)).await;
        }
        // The port was taken: the next one.
        let e = serving.await.unwrap().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Config, "{e}");
    }
    panic!("no port could be served");
}

/// Sealed too, an engine is not started on a port another program has:
/// the gateway looks, and so does the launch helper before it starts it.
fn case_port_taken() {
    let stranger = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = stranger.local_addr().unwrap().port();
    let launch = Launch::command(std::env::current_exe().unwrap().to_str().unwrap())
        .args(["mock_engine_process", "--exact"])
        .env(PORT_VAR, &port.to_string())
        .env(KEY_VAR, KEY);
    let gateway = Gateway::builder()
        .seal(true)
        .model(
            Model::new("m").backend(
                Backend::url(&format!("http://127.0.0.1:{port}"))
                    .engine(Engine::LlamaCpp)
                    .launch(launch),
            ),
        )
        .build()
        .unwrap();
    giong::Builder::new()
        .sandbox(Sandbox::best_effort())
        .block_on(async move {
            let (_, r) = serve_until(gateway, 503).await;
            assert_eq!(r.header("giong-error"), Some("GIONG-E4412"));
            let text = String::from_utf8_lossy(r.body()).into_owned();
            assert!(
                text.contains(&format!("another program listens on its port {port}")),
                "{text}"
            );
        })
        .unwrap();
    drop(stranger);
}

fn case_sealed() {
    let gateway = sealed_gateway();
    // A file that is there, also in the guests of scripts/kernels.sh: where
    // Landlock is the one that decides, another is "not found".
    let exe = std::env::current_exe().unwrap();
    giong::Builder::new()
        .sandbox(Sandbox::best_effort())
        .block_on(async move {
            // The first answer comes once the engine has started.
            let (port, r) = serve_until(gateway, 200).await;
            let text = String::from_utf8_lossy(r.body()).into_owned();
            assert!(text.contains("port "), "{text}");
            let report = giong::sandbox::report().unwrap();
            let seccomp = report.layer(Layer::Seccomp).map(|l| l.state);
            assert_eq!(seccomp, Some(LayerState::Applied), "{report:?}");
            // Sealed: no file by path, no program.
            let e = std::fs::read(&exe).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
            assert!(Command::new("/bin/true").status().is_err());
            // The engine keeps answering, with the key.
            let again = chat(port).await.unwrap();
            assert_eq!(again.status(), 200);
            // Its receipt is signed, and logged through the file the
            // gateway opened before the seal (the test reads the log).
            let n = again.header("giong-receipt").unwrap().to_owned();
            let mut signed = false;
            for _ in 0..100 {
                let r = Client::new()
                    .get(&format!("http://127.0.0.1:{port}/v1/receipts/{n}"))
                    .send()
                    .await
                    .unwrap();
                if r.status() == 200 {
                    signed = true;
                    break;
                }
                giong::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(signed, "receipt {n} was not signed within 5 s");
            eprintln!("engine answered: {text}");
        })
        .unwrap();
}

fn port_addr(port: u16) -> std::net::SocketAddr {
    std::net::SocketAddr::from(([127, 0, 0, 1], port))
}

fn case_no_sandbox() {
    let gateway = sealed_gateway();
    giong::block_on(async move {
        // Port 0: the bind cannot fail, the seal does.
        let e = gateway.serve(port_addr(0)).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::SealFailed, "{e}");
        assert!(e.to_string().contains("GIONG-E4418"), "{e}");
    });
}

#[test]
fn a_sealed_gateway_starts_its_engine_through_the_helper_with_a_vaulted_key() {
    // The case returns once the helper has stopped the engine and exited:
    // both hold its stderr open until then.
    let dir = case_dir("sealed");
    let stderr = run_case("sealed", &dir);
    assert!(stderr.contains("engine answered: "), "{stderr}");
    // Sealed, the gateway still wrote its receipts: the batch is in the
    // log, and the next batch's number in its file.
    let log = std::fs::read_to_string(dir.join("log").join("receipts.jsonl")).unwrap();
    assert!(log.contains("\"batch\":1,"), "{log}");
    assert!(!stderr.contains("cannot write"), "{stderr}");
    let numbers = std::fs::read_to_string(dir.join("log").join("numbers.json")).unwrap();
    assert!(numbers.contains("\"next_batch\":"), "{numbers}");
    assert!(!numbers.contains("\"next_batch\":1}"), "{numbers}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_sealed_gateway_does_not_start_an_engine_on_a_port_another_program_holds() {
    let dir = case_dir("port_taken");
    run_case("port_taken", &dir);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn sealing_without_a_sandbox_is_a_coded_error() {
    let dir = case_dir("no_sandbox");
    run_case("no_sandbox", &dir);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_sealed_gateway_refuses_engine_urls_it_could_not_reach() {
    for (url, why) in [
        ("http://localhost:8080", "names its host"),
        ("https://10.0.0.2:8443", "uses https://"),
    ] {
        let e = Gateway::builder()
            .seal(true)
            .model(Model::new("m").backend(Backend::url(url)))
            .build()
            .err()
            .unwrap();
        assert_eq!(e.kind(), ErrorKind::Config);
        assert!(e.to_string().contains(why), "{url}: {e}");
    }
    // Unsealed, both are fine.
    for url in [
        "http://localhost:8080",
        "https://10.0.0.2:8443",
        "http://[::1]:8080",
    ] {
        Gateway::builder()
            .model(Model::new("m").backend(Backend::url(url)))
            .build()
            .unwrap();
    }
    Gateway::builder()
        .seal(true)
        .model(Model::new("m").backend(Backend::url("http://[::1]:8080")))
        .build()
        .unwrap();
}
