//! `middleware::Otlp` with an `https` collector in a process whose sandbox
//! was sealed (`giong::sandbox::seal`): the seal reads the machine's
//! certificate authorities, which each worker's client needs with its first
//! span. A sealed process stays sealed, so each test runs itself again in a
//! child.

#![cfg(target_os = "linux")]

use std::process::Command;

use giong::sandbox::{Layer, LayerState, Sandbox};
use giong_http::client::Client;
use giong_web::middleware::Otlp;

const CHILD: &str = "GIONG_WEB_TEST_SEALED_CHILD";

/// Runs the test `name` again in a child, and `before` there, before it
/// is sealed.
fn in_child(name: &str, before: fn()) {
    if std::env::var_os(CHILD).is_some() {
        return giong::Builder::new()
            .sandbox(Sandbox::best_effort())
            .block_on(async {
                before();
                seal().await;
                looked_for().await;
            })
            .unwrap();
    }
    // LeakSanitizer attaches to the process with ptrace, which a sealed
    // process refuses (scripts/check.sh asan).
    let asan = std::env::var("ASAN_OPTIONS").unwrap_or_default();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, "1")
        // No authorities: what the seal finds is that there are none.
        .env("SSL_CERT_FILE", "/dev/null")
        .env_remove("SSL_CERT_DIR")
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
    std::fs::read("/dev/null").expect_err("the seal refuses new opens");
}

/// The seal looked for the authorities, for what a client needs later.
async fn looked_for() {
    let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}/", listener.local_addr().unwrap());
    let said = Client::new().get(&url).send().await.unwrap_err();
    let said = said.to_string();
    assert!(said.contains("when giong::sandbox::seal looked"), "{said}");
}

#[test]
fn a_collector_given_in_code_has_the_authorities_after_the_seal() {
    in_child(
        "a_collector_given_in_code_has_the_authorities_after_the_seal",
        || drop(Otlp::new("https://collector.test", "users")),
    );
}

#[test]
fn a_collector_given_by_the_environment_has_them_too() {
    in_child("a_collector_given_by_the_environment_has_them_too", || {
        std::env::set_var("OTEL_EXPORTER_OTLP_ENDPOINT", "https://collector.test");
        Otlp::from_env().unwrap();
    });
}
