//! The `giong-gateway` command: its command line, and `serve` from a GGUF
//! file to an answer, with the engine killed when the gateway is stopped.
//! The engine is a `llama-server` script on PATH that runs this test binary
//! again as a mock engine (the `mock_engine_process` test, which does
//! nothing in a normal run).

use std::process::{Command, Stdio};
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

fn gateway(args: &[&str]) -> std::process::Output {
    Command::new(GATEWAY)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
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
    let start = 10000 + (std::process::id() % 5000) as u16;
    (start..start + 5000)
        .find(|p| {
            std::net::TcpListener::bind(("127.0.0.1", *p))
                .and_then(|l| l.local_addr())
                .is_ok_and(|a| a.port() == *p)
        })
        .expect("no free port in 10000..20000")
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
    let path = format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let port = fixed_port();
    let mut child = Command::new(GATEWAY)
        .args([
            "serve",
            model.to_str().unwrap(),
            "--port",
            &port.to_string(),
        ])
        .env("PATH", path)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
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
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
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
