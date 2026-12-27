//! The machine's certificate authorities in a process whose sandbox was
//! sealed (`giong::sandbox::seal`), which can open no file. A sealed process
//! stays sealed, so each test runs itself again in a child.

#![cfg(target_os = "linux")]

use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use giong::error::Code;
use giong::sandbox::{FileAccess, Layer, LayerState, Sandbox};
use giong_tls::{keep_system_roots, system_roots, TlsConnector};

const CHILD: &str = "GIONG_TLS_TEST_SEALED_CHILD";

/// Runs the test `name` again in a child, unless this is the child: then
/// true. The child's `SSL_CERT_DIR` has a certificate in `authorities` files,
/// and there is a directory `one` beside it with one; `file` is its
/// `SSL_CERT_FILE`.
fn child(name: &str, authorities: usize, file: Option<&str>) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let dir = std::env::temp_dir().join(format!("giong-tls-{name}-{}", std::process::id()));
    let certs = dir.join("certs");
    let key = rcgen::generate_simple_self_signed(vec!["ca".to_string()]).unwrap();
    for (dir, files) in [(&certs, authorities), (&dir.join("one"), 1)] {
        std::fs::create_dir_all(dir).unwrap();
        for i in 0..files {
            std::fs::write(dir.join(format!("{i}.pem")), key.cert.pem()).unwrap();
        }
    }
    // LeakSanitizer attaches to the process with ptrace, which a sealed
    // process refuses (scripts/check.sh asan).
    let asan = std::env::var("ASAN_OPTIONS").unwrap_or_default();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, "1")
        .env("SSL_CERT_DIR", &certs)
        .env_remove("SSL_CERT_FILE")
        .env("ASAN_OPTIONS", format!("{asan} detect_leaks=0"))
        .env_remove("GIONG_SANDBOX");
    if let Some(file) = file {
        command.env("SSL_CERT_FILE", file);
    }
    let out = command.output().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    let passed = out.status.success() && text.contains("1 passed");
    assert!(passed, "{text}\n{err}");
    false
}

/// Seals the process, twice: once more changes nothing.
async fn seal() {
    for _ in 0..2 {
        let report = giong::sandbox::seal().await.unwrap();
        let seccomp = report.layer(Layer::Seccomp).unwrap();
        assert_eq!(seccomp.state, LayerState::Applied, "{report:?}");
    }
}

/// Runs `test` in a process that can open no file, sealed after `before`.
fn sealed(before: fn(), test: fn()) {
    giong::Builder::new()
        .sandbox(Sandbox::best_effort())
        .block_on(async move {
            before();
            seal().await;
            let dir = std::env::var_os("SSL_CERT_DIR").unwrap();
            std::fs::read_dir(dir).expect_err("the seal refuses new opens");
            test();
        })
        .unwrap();
}

/// The code, the kind and the text of a client's error that has no
/// authorities.
fn failed() -> (Code, ErrorKind, String) {
    let err = TlsConnector::with_system_roots().err().unwrap();
    let said = err.to_string();
    assert_eq!(said.matches("GIONG-E").count(), 1, "{said}");
    (giong::error::code(&err).unwrap(), err.kind(), said)
}

#[test]
fn authorities_asked_for_before_the_seal_are_there_after_it() {
    let name = "authorities_asked_for_before_the_seal_are_there_after_it";
    if child(name, 3, None) {
        sealed(keep_system_roots, || {
            // For each worker's own client.
            for _ in 0..2 {
                assert_eq!(system_roots().unwrap().len(), 3);
                TlsConnector::with_system_roots().unwrap();
            }
        });
    }
}

#[test]
fn a_connector_made_before_the_seal_lets_others_be_made_after_it() {
    let name = "a_connector_made_before_the_seal_lets_others_be_made_after_it";
    if child(name, 3, None) {
        let connector = || drop(TlsConnector::with_system_roots().unwrap());
        sealed(connector, connector);
    }
}

#[test]
fn authorities_nobody_asked_for_are_missing_because_of_the_seal() {
    let name = "authorities_nobody_asked_for_are_missing_because_of_the_seal";
    if child(name, 3, None) {
        sealed(
            || (),
            || {
                // The second time too, though the first one asked for them.
                for _ in 0..2 {
                    let (code, _, said) = failed();
                    assert_eq!(code, Code::NoTrustedRoots);
                    assert!(said.contains("before the seal"), "{said}");
                    assert!(!said.contains("ca-certificates"), "{said}");
                }
            },
        );
    }
}

#[test]
fn a_machine_that_had_none_before_the_seal_is_told_to_install_some() {
    let name = "a_machine_that_had_none_before_the_seal_is_told_to_install_some";
    if child(name, 0, None) {
        sealed(keep_system_roots, || {
            let (code, kind, said) = failed();
            assert_eq!((code, kind), (Code::NoTrustedRoots, ErrorKind::NotFound));
            assert!(said.contains("install the ca-certificates"), "{said}");
            assert!(!said.contains("before the seal"), "{said}");
        });
    }
}

#[test]
fn a_file_that_was_missing_before_the_seal_is_named_after_it() {
    let name = "a_file_that_was_missing_before_the_seal_is_named_after_it";
    if child(name, 3, Some("/nonexistent/ca.pem")) {
        sealed(keep_system_roots, || {
            let (code, kind, said) = failed();
            assert_eq!(
                (code, kind),
                (Code::BadCertificateData, ErrorKind::NotFound)
            );
            assert!(said.contains("/nonexistent/ca.pem"), "{said}");
        });
    }
}

#[test]
fn a_sealed_process_that_can_read_files_reads_them_anew() {
    let name = "a_sealed_process_that_can_read_files_reads_them_anew";
    if child(name, 3, None) {
        let sandbox = Sandbox::best_effort().files(FileAccess::ReadOnly);
        let test = async {
            let certs = std::env::var_os("SSL_CERT_DIR").unwrap();
            let certs = Path::new(&certs);
            // A file this user may not read (but for root) is left out.
            let secret = certs.join("0.pem");
            std::fs::set_permissions(&secret, PermissionsExt::from_mode(0o000)).unwrap();
            let all = 2 + usize::from(std::fs::read(&secret).is_ok());
            assert_eq!(system_roots().unwrap().len(), all);
            seal().await;
            assert_eq!(system_roots().unwrap().len(), all);
            std::env::set_var("SSL_CERT_DIR", certs.with_file_name("one"));
            assert_eq!(system_roots().unwrap().len(), 1);
            // What fails there is not the seal's doing.
            std::env::set_var("SSL_CERT_DIR", certs.join("none"));
            assert!(failed().2.contains("install the ca-certificates"));
            std::env::set_var("SSL_CERT_FILE", certs.join("none"));
            assert_eq!(failed().0, Code::BadCertificateData);
        };
        giong::Builder::new()
            .sandbox(sandbox)
            .block_on(test)
            .unwrap();
    }
}

#[test]
fn authorities_read_while_the_process_is_sealed_are_all_there() {
    const FILES: usize = 400;
    let name = "authorities_read_while_the_process_is_sealed_are_all_there";
    if child(name, FILES, None) {
        giong::Builder::new()
            .workers(4)
            .sandbox(Sandbox::best_effort())
            .build()
            .unwrap()
            .run(|worker| async move {
                keep_system_roots();
                if worker == 0 {
                    giong::time::sleep(std::time::Duration::from_millis(20)).await;
                    seal().await;
                    return giong::handle().shutdown();
                }
                while !giong::handle().is_shutdown() {
                    assert_eq!(system_roots().unwrap().len(), FILES);
                    giong::yield_now().await;
                }
            })
            .unwrap();
    }
}
