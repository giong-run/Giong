//! A pool in a process whose sandbox was sealed (`giong::sandbox::seal`)
//! still has the machine's certificate authorities, which it reads only when
//! the first connection to another machine is made. A sealed process stays
//! sealed, so each test runs itself again in a child.

#![cfg(all(target_os = "linux", feature = "tls"))]

use std::process::Command;
use std::time::Duration;

use giong::sandbox::{Layer, LayerState, Sandbox};
use giong_postgres::{Config, Pool};

const CHILD: &str = "GIONG_POSTGRES_TEST_SEALED_CHILD";

/// An address of no machine (RFC 5737): what fails there is the connection,
/// made once the authorities are there.
const ELSEWHERE: &str = "192.0.2.1";

/// Runs the test `name` again in a child that is sealed with a pool for
/// `config`, and checks that this one and one made after the seal find the
/// authorities.
fn in_child(name: &str, config: fn() -> Config) {
    if std::env::var_os(CHILD).is_some() {
        return child(config);
    }
    let authorities = format!("giong-postgres-{name}-{}.pem", std::process::id());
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

/// Why `pool` has no connection.
async fn failed(pool: Pool) -> String {
    let Err(err) = pool.get().await else {
        panic!("nobody answers there");
    };
    err.to_string()
}

fn child(config: fn() -> Config) {
    let config = move || config().connect_timeout(Duration::from_millis(50));
    giong::Builder::new()
        .sandbox(Sandbox::best_effort())
        .block_on(async {
            let pool = Pool::new(config(), 1);
            seal().await;
            // Also in a pool that a worker makes for itself later.
            for pool in [pool, Pool::new(config(), 1)] {
                let said = failed(pool).await;
                assert!(!said.contains("certificate"), "{said}");
            }
        })
        .unwrap();
}

#[test]
fn a_pool_made_before_the_seal_has_the_authorities_after_it() {
    in_child(
        "a_pool_made_before_the_seal_has_the_authorities_after_it",
        || Config::new().host(ELSEWHERE),
    );
}

#[test]
fn a_pool_with_a_fallback_on_another_machine_has_them_too() {
    in_child(
        "a_pool_with_a_fallback_on_another_machine_has_them_too",
        || {
            // Nobody listens on port 1 of this one.
            let config = Config::new().host("127.0.0.1").port(1);
            config.fallback_host(ELSEWHERE, 5432)
        },
    );
}

#[test]
fn a_url_that_asks_for_them_is_read_after_the_seal_too() {
    in_child(
        "a_url_that_asks_for_them_is_read_after_the_seal_too",
        || {
            let url = format!("postgres://u@{ELSEWHERE}/db?sslmode=verify-full");
            url.parse().unwrap()
        },
    );
}

#[test]
fn a_first_pool_made_after_the_seal_says_what_is_in_the_way() {
    let name = "a_first_pool_made_after_the_seal_says_what_is_in_the_way";
    if std::env::var_os(CHILD).is_none() {
        return in_child(name, Config::new);
    }
    giong::Builder::new()
        .sandbox(Sandbox::best_effort())
        .block_on(async {
            seal().await;
            let said = failed(Pool::new(Config::new().host(ELSEWHERE), 1)).await;
            assert!(said.contains("giong::sandbox::seal"), "{said}");
            // Not what would not help, and TLS is not to blame.
            for advice in ["ca.pem", "sslmode", "ssl-mode"] {
                assert!(!said.contains(advice), "{said}");
            }
        })
        .unwrap();
}
