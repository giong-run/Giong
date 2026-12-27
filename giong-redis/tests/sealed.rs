//! A `rediss://` URL read in a process whose sandbox was sealed
//! (`giong::sandbox::seal`) still has the machine's certificate authorities,
//! which every such URL reads. A sealed process stays sealed, so each test
//! runs itself again in a child.

#![cfg(all(target_os = "linux", feature = "tls"))]

use std::process::Command;

use giong::sandbox::{Layer, LayerState, Sandbox};
use giong_redis::Config;

const CHILD: &str = "GIONG_REDIS_TEST_SEALED_CHILD";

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
    let authorities = format!("giong-redis-{name}-{}.pem", std::process::id());
    let authorities = std::env::temp_dir().join(authorities);
    let key = rcgen::generate_simple_self_signed(vec!["db".to_string()]).unwrap();
    std::fs::write(&authorities, key.cert.pem()).unwrap();
    // LeakSanitizer attaches to the process with ptrace, which a sealed
    // process refuses (scripts/check.sh asan).
    let asan = std::env::var("ASAN_OPTIONS").unwrap_or_default();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, "1")
        .env("SSL_CERT_FILE", &authorities)
        .env_remove("SSL_CERT_DIR")
        .env("ASAN_OPTIONS", format!("{asan} detect_leaks=0"))
        .env_remove("GIONG_SANDBOX")
        .output()
        .unwrap();
    std::fs::remove_file(authorities).unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    let passed = out.status.success() && text.contains("1 passed");
    assert!(passed, "{text}\n{err}");
}

async fn seal() {
    let report = giong::sandbox::seal().await.unwrap();
    let seccomp = report.layer(Layer::Seccomp).unwrap();
    assert_eq!(seccomp.state, LayerState::Applied, "{report:?}");
    let bundle = std::env::var_os("SSL_CERT_FILE").unwrap();
    std::fs::read(bundle).expect_err("the seal refuses new opens");
}

/// Reads a URL as each worker does for its own pool.
fn url() -> Result<Config, giong_redis::Error> {
    // An address of no machine (RFC 5737).
    "rediss://192.0.2.1/".parse()
}

#[test]
fn a_url_read_before_the_seal_can_be_read_after_it() {
    let name = "a_url_read_before_the_seal_can_be_read_after_it";
    let read = || drop(url().unwrap());
    in_child(name, read, read);
}

#[test]
fn a_first_url_read_after_the_seal_says_what_is_in_the_way() {
    in_child(
        "a_first_url_read_after_the_seal_says_what_is_in_the_way",
        || (),
        || {
            let said = url().unwrap_err().to_string();
            assert!(said.contains("giong::sandbox::seal"), "{said}");
            // Not what would not help.
            assert!(!said.contains("cacert"), "{said}");
        },
    );
}
