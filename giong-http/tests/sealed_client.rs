//! A client in a process whose sandbox was sealed (`giong::sandbox::seal`)
//! still checks HTTPS servers against the machine's certificate authorities,
//! which it reads only when the first `https` request is made. A sealed
//! process stays sealed, so each test runs itself again in a child.

#![cfg(target_os = "linux")]

use std::future::Future;
use std::path::PathBuf;
use std::process::Command;

use giong::net::TcpListener;
use giong::sandbox::{Layer, LayerState, Sandbox};
use giong_http::client::Client;
use giong_http::{Request, Response, Server};
use giong_tls::{Certificates, TlsAcceptor};

/// The folder of a child: its server's certificate, the only authority the
/// child trusts (`SSL_CERT_FILE`), and its key.
const CHILD: &str = "GIONG_HTTP_TEST_SEALED_CLIENT_CHILD";

/// Runs the test `name` again in a child, unless this is the child: then
/// returns its folder.
fn child(name: &str) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(CHILD) {
        return Some(dir.into());
    }
    let dir = std::env::temp_dir().join(format!("giong-http-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(dir.join("cert.pem"), key.cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), key.key_pair.serialize_pem()).unwrap();
    // LeakSanitizer attaches to the process with ptrace, which a sealed
    // process refuses (scripts/check.sh asan).
    let asan = std::env::var("ASAN_OPTIONS").unwrap_or_default();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, &dir)
        .env("SSL_CERT_FILE", dir.join("cert.pem"))
        .env_remove("SSL_CERT_DIR")
        .env("ASAN_OPTIONS", format!("{asan} detect_leaks=0"))
        .env_remove("GIONG_SANDBOX")
        .output()
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    let passed = out.status.success() && text.contains("1 passed");
    assert!(passed, "{text}\n{err}");
    None
}

/// Runs `test` on the first of two workers, with the URL of an HTTPS server
/// that has the certificate in `dir`.
fn with_server<F: Future<Output = ()> + 'static>(dir: PathBuf, test: fn(String) -> F) {
    giong::Builder::new()
        .workers(2)
        .sandbox(Sandbox::best_effort())
        .build()
        .unwrap()
        .run(move |worker| {
            let dir = dir.clone();
            async move {
                if worker != 0 {
                    return giong::shutdown_signal().await;
                }
                let read = |name| std::fs::read(dir.join(name)).unwrap();
                let certs = Certificates::from_pem(&read("cert.pem"), &read("key.pem")).unwrap();
                let acceptor = TlsAcceptor::with_certificates(&certs).unwrap();
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                giong::spawn(async move {
                    let answer = |_: Request| async { Response::text("ok") };
                    Server::new().serve_tls(listener, acceptor, answer).await
                });
                test(format!("https://localhost:{port}/")).await;
                giong::handle().shutdown();
            }
        })
        .unwrap();
}

/// Seals the process and checks that it can no longer open files.
async fn seal() {
    let report = giong::sandbox::seal().await.unwrap();
    let seccomp = report.layer(Layer::Seccomp).unwrap();
    assert_eq!(seccomp.state, LayerState::Applied, "{report:?}");
    let bundle = std::env::var_os("SSL_CERT_FILE").unwrap();
    std::fs::read(bundle).expect_err("the seal refuses new opens");
}

#[test]
fn a_client_made_before_the_seal_checks_servers_after_it() {
    let Some(dir) = child("a_client_made_before_the_seal_checks_servers_after_it") else {
        return;
    };
    with_server(dir, |url| async move {
        let client = Client::new();
        seal().await;
        let answer = client.get(&url).send().await.unwrap();
        assert_eq!(answer.status(), 200);
        // And one a worker makes for itself later.
        let status = giong::handle()
            .spawn_on(1, move || async move {
                Client::new().get(&url).send().await.unwrap().status()
            })
            .await
            .unwrap();
        assert_eq!(status, 200);
    });
}

#[test]
fn a_first_client_made_after_the_seal_says_what_is_in_the_way() {
    let Some(dir) = child("a_first_client_made_after_the_seal_says_what_is_in_the_way") else {
        return;
    };
    with_server(dir, |url| async move {
        seal().await;
        let err = Client::new().get(&url).send().await.unwrap_err();
        let said = err.to_string();
        assert!(said.contains("giong::sandbox::seal"), "{said}");
        // The machine has its certificates.
        assert!(!said.contains("ca-certificates"), "{said}");
    });
}
