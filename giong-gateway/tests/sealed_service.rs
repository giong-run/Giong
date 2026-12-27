//! A gateway mounted in a service that seals its process itself
//! (`giong::sandbox::seal`) reaches its `https` engines after that: the seal
//! reads the machine's certificate authorities, which each worker's client
//! needs with its first request. A sealed process stays sealed, so the test
//! runs itself again in a child.

#![cfg(target_os = "linux")]

use std::process::Command;

use giong::sandbox::{Layer, LayerState, Sandbox};
use giong_gateway::{Backend, Gateway, Model};

const CHILD: &str = "GIONG_GATEWAY_TEST_SEALED_CHILD";

/// Runs the test `name` again in a child, and `before` and `after` there,
/// before it is sealed and after.
fn in_child(name: &str, before: fn(), after: fn()) {
    if std::env::var_os(CHILD).is_some() {
        return giong::Builder::new()
            .sandbox(Sandbox::best_effort())
            .block_on(async {
                before();
                seal().await;
                after();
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

#[test]
fn a_gateway_with_an_https_engine_has_the_authorities_after_the_seal() {
    in_child(
        "a_gateway_with_an_https_engine_has_the_authorities_after_the_seal",
        || {
            let model = Model::new("m")
                .backend(Backend::url("http://127.0.0.1:1"))
                .backend(Backend::url("https://engine.test"));
            Gateway::builder().model(model).build().unwrap();
        },
        || {
            let said = giong_tls::system_roots().unwrap_err().to_string();
            assert!(said.contains("when giong::sandbox::seal looked"), "{said}");
        },
    );
}
