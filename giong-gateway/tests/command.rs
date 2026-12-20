//! The `giong-gateway` command: its command line, and `serve` from a GGUF
//! file to an answer, with the engine killed when the gateway is stopped.
//! The engine is a `llama-server` script on PATH that runs this test binary
//! again as a mock engine (the `mock_engine_process` test, which does
//! nothing in a normal run).

use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
#[cfg(unix)]
use std::time::Duration;

const GATEWAY: &str = env!("CARGO_BIN_EXE_giong-gateway");
const PORT_VAR: &str = "GIONG_GATEWAY_TEST_ENGINE_PORT";

/// Not a test of its own: the mock engine, when run with [`PORT_VAR`]
/// set. It answers `GET` (the health check) with `200` and a chat with a
/// fixed answer.
#[test]
fn mock_engine_process() {
    let Ok(port) = std::env::var(PORT_VAR) else {
        return;
    };
    giong::block_on(async move {
        let listener = giong::net::TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
        giong_http::Server::new()
            .serve(listener, |req: giong_http::Request| async move {
                if req.method() == "GET" {
                    return giong_http::Response::new(200)
                        .header("content-type", "application/json")
                        .body(r#"{"status":"ok"}"#);
                }
                giong_http::Response::new(200)
                    .header("content-type", "application/json")
                    .body(r#"{"id":"c","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hello from the mock"},"finish_reason":"stop"}]}"#)
            })
            .await;
    });
}

/// Held by a test while it starts a process, and while it has a descriptor
/// open that no other process may hold. The tests of this file run at
/// once, and a child holds a copy of every descriptor of this process from
/// its fork to its exec: of a script still open for writing, which nobody
/// can run until then (`ETXTBSY`), and of the listener [`fixed_port`] tries
/// a port with, which keeps taking that port's connections until the
/// child's exec and resets them then.
static FORKS: Mutex<()> = Mutex::new(());

fn forks() -> MutexGuard<'static, ()> {
    FORKS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts `command`, with [`FORKS`] held until the child has run its exec
/// (`spawn` returns after it).
fn spawn(command: &mut Command) -> Child {
    let _forks = forks();
    command.stdin(Stdio::null()).spawn().unwrap()
}

/// Runs `command` to its end, for what it wrote.
fn output(command: &mut Command) -> Output {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    spawn(command).wait_with_output().unwrap()
}

fn gateway(args: &[&str]) -> Output {
    output(Command::new(GATEWAY).args(args))
}

/// Sends SIGTERM to `child`.
#[cfg(unix)]
fn terminate(child: &Child) {
    let killed = spawn(Command::new("kill").args(["-TERM", &child.id().to_string()]))
        .wait()
        .unwrap();
    assert!(killed.success());
}

#[test]
fn help_version_and_command_lines_that_are_not_valid() {
    let out = gateway(&["--help"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("giong-gateway serve <model>"));
    let out = gateway(&["--version"]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("giong-gateway {}", env!("CARGO_PKG_VERSION"))
    );
    for (args, says) in [
        (&["serve"][..], "serve needs a model"),
        (&["serve", "a.gguf", "b.gguf"], "serve takes one model"),
        (&["serve", "q:8b", "--engine", "lmstudio"], "is not one of"),
        (&["serve", "q:8b", "--port", "x"], "is not a port number"),
        (&["--listen"], "--listen needs a value"),
        (&["--lsiten", "x"], "there is no flag --lsiten"),
        (
            &["--config", "a", "--config", "b"],
            "--config is given twice",
        ),
    ] {
        let out = gateway(args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(
            err.starts_with("GIONG-E4400") && err.contains(says),
            "{args:?}: {err}"
        );
    }
}

#[test]
fn a_configuration_that_cannot_be_read_is_e4400() {
    let out = gateway(&["--config", "/no/such/gateway.json"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(
        err.starts_with("GIONG-E4400") && err.contains("cannot read"),
        "{err}"
    );
}

/// A port for the front that no `bind(0)` hands out (below every
/// ephemeral range) and that the gateway never picks for an engine's
/// `{port}` (20000 up), free now. The port listened on is compared with
/// the one asked for: Linux 6.0.16 to 6.0.19 answer `bind` on a busy
/// address with success and `listen` then takes another port.
#[cfg(unix)]
fn fixed_port() -> u16 {
    // The tests of this file run at once: no port is given out twice.
    static GIVEN: Mutex<Vec<u16>> = Mutex::new(Vec::new());
    let mut given = GIVEN.lock().unwrap();
    // The listener a port is tried with must not be copied into a child.
    let _forks = forks();
    let start = 10000 + (std::process::id() % 5000) as u16;
    let port = (start..start + 5000)
        .find(|p| {
            !given.contains(p)
                && std::net::TcpListener::bind(("127.0.0.1", *p))
                    .and_then(|l| l.local_addr())
                    .is_ok_and(|a| a.port() == *p)
        })
        .expect("no free port in 10000..20000");
    given.push(port);
    port
}

#[cfg(unix)]
fn connects(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(200))
        .is_ok()
}

#[cfg(unix)]
#[test]
fn serve_runs_a_gguf_file_with_llama_server_and_kills_it_on_sigterm() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("giong-gw-command-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let model = dir.join("tiny-q8_0.gguf");
    // The script must not be open for writing in a child when it is run.
    let written = forks();
    std::fs::write(&model, b"GGUF").unwrap();
    // llama-server: the mock engine on the --port it is given, which it
    // also writes down for the test.
    let script = dir.join("llama-server");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = --port ]; then P=$2; fi\n  shift\ndone\n\
             echo $P > '{port_file}'\n\
             {PORT_VAR}=$P exec '{exe}' mock_engine_process --exact --nocapture --test-threads 1\n",
            port_file = dir.join("port").display(),
            exe = std::env::current_exe().unwrap().display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    drop(written);
    let path = format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let port = fixed_port();
    let mut child = spawn(
        Command::new(GATEWAY)
            .args([
                "serve",
                model.to_str().unwrap(),
                "--port",
                &port.to_string(),
            ])
            .env("PATH", path),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !connects(port) {
        assert!(
            std::time::Instant::now() < deadline,
            "the gateway did not listen"
        );
        assert!(child.try_wait().unwrap().is_none(), "the gateway exited");
        std::thread::sleep(Duration::from_millis(50));
    }
    let answer = giong::block_on(async move {
        let r = giong_http::client::Client::new()
            .post(&format!("http://127.0.0.1:{port}/v1/chat/completions"))
            .header("content-type", "application/json")
            .body(r#"{"model":"tiny-q8_0","messages":[{"role":"user","content":"hi"}]}"#)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .unwrap();
        String::from_utf8_lossy(r.body()).into_owned()
    });
    assert!(answer.contains("hello from the mock"), "{answer}");
    let engine: u16 = std::fs::read_to_string(dir.join("port"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(connects(engine));
    terminate(&child);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the gateway did not stop"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while connects(engine) {
        assert!(
            std::time::Instant::now() < deadline,
            "the engine still runs"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn epp_says_what_its_command_line_lacks() {
    let out = gateway(&["epp", "--help"]);
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        help.contains("--pool-name <name>") && help.contains("--kube-api"),
        "{help}"
    );
    for (args, code, says) in [
        (&["epp"][..], "GIONG-E4400", "--pool-name"),
        (&["epp", "qwen"], "GIONG-E4400", "flags only"),
        (
            &["epp", "--pool-name", "qwen", "--port", "1"],
            "GIONG-E4400",
            "no flag --port",
        ),
        // Outside a pod, and not told where the API is.
        (&["epp", "--pool-name", "qwen"], "GIONG-E4421", "--kube-api"),
    ] {
        let out = output(
            Command::new(GATEWAY)
                .args(args)
                .env_remove("KUBERNETES_SERVICE_HOST")
                .env_remove("KUBERNETES_SERVICE_PORT"),
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(
            err.starts_with(code) && err.contains(says),
            "{args:?}: {err}"
        );
    }
}

/// `giong-gateway epp` as a process: it reads its pool and the pool's
/// pods from a Kubernetes API (a small one here), says so to a health
/// probe on both of its ports, and stops on SIGTERM.
#[cfg(unix)]
#[test]
fn epp_reads_its_pool_answers_probes_and_stops_on_sigterm() {
    use giong_grpc::health::{check, ServingStatus};
    use giong_grpc::{CallOptions, Channel};

    // The Kubernetes API: the pool, one page of pods, watches that end.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        giong::block_on(async move {
            let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
            tx.send(listener.local_addr().unwrap().port()).unwrap();
            giong_http::Server::new()
                .serve(listener, |req: giong_http::Request| async move {
                    let json = |body: &'static str| {
                        giong_http::Response::new(200)
                            .header("content-type", "application/json")
                            .body(body)
                    };
                    if req.path().ends_with("/inferencepools/qwen") {
                        return json(
                            r#"{"metadata":{"name":"qwen","namespace":"models"},"spec":{"selector":{"matchLabels":{"app":"vllm"}},"targetPorts":[{"number":8000}]}}"#,
                        );
                    }
                    if req.target().contains("watch=1") {
                        giong::time::sleep(Duration::from_millis(200)).await;
                        return json("");
                    }
                    json(
                        r#"{"kind":"PodList","metadata":{"resourceVersion":"5"},"items":[{"metadata":{"name":"a"},"status":{"podIP":"10.0.0.1","conditions":[{"type":"Ready","status":"True"}]}}]}"#,
                    )
                })
                .await;
        });
    });
    let api = rx.recv().unwrap();
    let (grpc, health) = (fixed_port(), fixed_port());
    let mut child = spawn(Command::new(GATEWAY).args([
        "epp",
        "--pool-name=qwen",
        "--pool-namespace=models",
        "--secure-serving=false",
        &format!("--kube-api=http://127.0.0.1:{api}"),
        &format!("--grpc-port={grpc}"),
        &format!("--grpc-health-port={health}"),
    ]));
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !(connects(grpc) && connects(health)) {
        assert!(
            std::time::Instant::now() < deadline,
            "the picker did not listen"
        );
        assert!(child.try_wait().unwrap().is_none(), "the picker exited");
        std::thread::sleep(Duration::from_millis(50));
    }
    giong::block_on(async move {
        for port in [health, grpc] {
            let channel = Channel::new(&format!("http://127.0.0.1:{port}")).unwrap();
            let alive = check(&channel, "liveness", CallOptions::new()).await;
            assert_eq!(alive.unwrap(), ServingStatus::Serving);
            let started = std::time::Instant::now();
            loop {
                let ready = check(&channel, "readiness", CallOptions::new()).await;
                if ready.unwrap() == ServingStatus::Serving {
                    break;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "the picker did not read its pool"
                );
                giong::time::sleep(Duration::from_millis(20)).await;
            }
        }
    });
    terminate(&child);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the picker did not stop"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
}
