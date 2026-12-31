//! Private keys held by a key process (`Certificates::from_pem_isolated`):
//! handshakes signed through it with every key type rcgen makes, TLS 1.2
//! and 1.3, the child sealed and gone with its key, keys that cannot be
//! used, and a killed key process failing handshakes with its code until the
//! certificates are loaded again.

#![cfg(target_os = "linux")]

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use giong::error::{code, Code};
use giong::net::{TcpListener, TcpStream};
use giong_tls::{Certificates, TlsAcceptor, TlsConnector};

/// The tests count this process's key processes: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// A certificate for `localhost` and its key file.
struct Pair {
    cert: String,
    key_file: PathBuf,
}

impl Pair {
    fn new(alg: &'static rcgen::SignatureAlgorithm) -> Self {
        let key = rcgen::KeyPair::generate_for(alg).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let key_file = temp_file(&key.serialize_pem());
        Self {
            cert: cert.pem(),
            key_file,
        }
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.key_file);
    }
}

fn temp_file(contents: &str) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "giong-key-process-{}-{}.pem",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, contents).unwrap();
    path
}

/// The pids of this process's key processes.
fn key_processes() -> Vec<u32> {
    let me = std::process::id().to_string();
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // The fields after the name, which is in parentheses.
        let Some(rest) = stat.rsplit_once(") ").map(|(_, rest)| rest) else {
            continue;
        };
        let ppid = rest.split(' ').nth(1);
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        if ppid == Some(me.as_str()) && cmdline.starts_with(b"giong-tls-key-process\0") {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids
}

fn status_field(pid: u32, field: &str) -> Option<String> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix(field)?.strip_prefix(':'))
        .map(|v| v.trim().to_string())
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Serves `acceptor` on a new port: each connection's handshake outcome is
/// recorded, and a good one answers "ok".
fn serve(acceptor: TlsAcceptor, outcomes: Arc<Mutex<Vec<io::Result<()>>>>) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    giong::spawn(async move {
        while let Ok(tcp) = listener.accept().await {
            let acceptor = acceptor.clone();
            let outcomes = outcomes.clone();
            giong::spawn(async move {
                match acceptor.accept(tcp).await {
                    Ok(tls) => {
                        outcomes.lock().unwrap().push(Ok(()));
                        let _ = tls.write_all(b"ok".to_vec()).await;
                        let _ = tls.shutdown().await;
                    }
                    Err(e) => outcomes.lock().unwrap().push(Err(e)),
                }
            });
        }
    });
    addr
}

/// A full handshake (a connector of its own has no session to resume) and
/// the server's answer.
async fn fetch(addr: std::net::SocketAddr, connector: &TlsConnector) -> io::Result<Vec<u8>> {
    let tcp = TcpStream::connect(addr).await?;
    let tls = connector.connect("localhost", tcp).await?;
    let mut got = Vec::new();
    loop {
        let data = tls.recv().await?;
        if data.is_empty() {
            return Ok(got);
        }
        got.extend_from_slice(&data);
    }
}

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn tls12_connector(root_pem: &str) -> TlsConnector {
    use giong_tls::rustls;
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls::pki_types::CertificateDer::pem_slice_iter(root_pem.as_bytes()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS12])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    TlsConnector::from_rustls(Arc::new(config))
}

#[test]
fn handshakes_are_signed_by_a_sealed_key_process_that_leaves_with_its_key() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for alg in [
        &rcgen::PKCS_ECDSA_P256_SHA256,
        &rcgen::PKCS_ECDSA_P384_SHA384,
        &rcgen::PKCS_ED25519,
    ] {
        let pair = Pair::new(alg);
        // A descriptor the server leaves open across exec (as systemd's
        // listening sockets are): the key process must not keep it.
        let leaked = std::fs::File::open(&pair.key_file).unwrap();
        use std::os::fd::AsRawFd;
        // SAFETY: clears close-on-exec on a descriptor this test owns.
        assert_eq!(
            unsafe { libc::fcntl(leaked.as_raw_fd(), libc::F_SETFD, 0) },
            0
        );
        let before = key_processes();
        let certs = Certificates::from_pem_isolated(pair.cert.as_bytes(), &pair.key_file).unwrap();
        let after = key_processes();
        let child: Vec<u32> = after
            .iter()
            .copied()
            .filter(|p| !before.contains(p))
            .collect();
        assert_eq!(
            child.len(),
            1,
            "one key process for one key: {before:?} -> {after:?}"
        );
        let child = child[0];
        drop(leaked);
        // Its descriptors can be listed only by a user allowed to look into a
        // non-dumpable process (root, CAP_SYS_PTRACE).
        if let Ok(fds) = std::fs::read_dir(format!("/proc/{child}/fd")) {
            for fd in fds.flatten() {
                let target = std::fs::read_link(fd.path()).unwrap_or_default();
                assert_ne!(
                    target, pair.key_file,
                    "the key process kept an inherited descriptor"
                );
            }
        }
        // Sealed before it reported on the key.
        assert_eq!(
            status_field(child, "Seccomp").as_deref(),
            Some("2"),
            "{alg:?}"
        );
        assert_eq!(
            status_field(child, "NoNewPrivs").as_deref(),
            Some("1"),
            "{alg:?}"
        );

        let acceptor = TlsAcceptor::with_certificates(&certs).unwrap();
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let cert = pair.cert.clone();
        giong::block_on({
            let outcomes = outcomes.clone();
            async move {
                let addr = serve(acceptor, outcomes);
                for _ in 0..20 {
                    let connector = TlsConnector::with_root_pem(cert.as_bytes()).unwrap();
                    assert_eq!(fetch(addr, &connector).await.unwrap(), b"ok", "{alg:?}");
                }
                // TLS 1.2 signs the server's key exchange parameters.
                let connector = tls12_connector(&cert);
                assert_eq!(
                    fetch(addr, &connector).await.unwrap(),
                    b"ok",
                    "{alg:?} TLS 1.2"
                );
            }
        });
        let outcomes = outcomes.lock().unwrap();
        assert!(outcomes.iter().all(Result::is_ok), "{alg:?}: {outcomes:?}");
        // The connection tasks were dropped with the runtime; the set is
        // the last holder of the key.
        drop(certs);
        wait_until("the key process exits with its key", || {
            !key_processes().contains(&child)
        });
    }
}

/// An ML-DSA-44 key (OpenSSL 3.5's, PKCS#8 with the seed and the expanded
/// key) signs through a sealed key process: giong-tls' own ML-DSA runs in
/// the child, and draws its signing randomness there after the seal.
#[test]
fn an_ml_dsa_key_signs_through_a_key_process() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let chain = [
        include_str!("data/mldsa/server.pem"),
        include_str!("data/mldsa/intermediate.pem"),
    ]
    .concat();
    let root = include_str!("data/mldsa/root.pem");
    let key_file = temp_file(include_str!("data/mldsa/server.key"));
    let certs = Certificates::from_pem_isolated(chain.as_bytes(), &key_file).unwrap();
    let _ = std::fs::remove_file(&key_file);
    let acceptor = TlsAcceptor::with_certificates(&certs).unwrap();
    let outcomes = Arc::new(Mutex::new(Vec::new()));
    giong::block_on({
        let outcomes = outcomes.clone();
        async move {
            let addr = serve(acceptor, outcomes);
            for _ in 0..10 {
                let connector = TlsConnector::with_root_pem(root.as_bytes()).unwrap();
                assert_eq!(fetch(addr, &connector).await.unwrap(), b"ok");
            }
        }
    });
    let outcomes = outcomes.lock().unwrap();
    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
}

#[test]
fn keys_that_cannot_be_used_fail_with_a_code() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let pair = Pair::new(&rcgen::PKCS_ECDSA_P256_SHA256);
    let other = Pair::new(&rcgen::PKCS_ECDSA_P256_SHA256);
    let not_a_key = temp_file("not a key\n");
    let cases: [(&str, &Path, Code); 3] = [
        (
            "a missing file",
            Path::new("/nonexistent/giong/key.pem"),
            Code::KeyProcessStart,
        ),
        ("a file without a key", &not_a_key, Code::KeyProcessStart),
        (
            "another certificate's key",
            &other.key_file,
            Code::BadCertificateData,
        ),
    ];
    for (what, key_file, expected) in cases {
        let err = Certificates::from_pem_isolated(pair.cert.as_bytes(), key_file).unwrap_err();
        assert_eq!(code(&err), Some(expected), "{what}: {err}");
    }
    let _ = std::fs::remove_file(&not_a_key);
    wait_until("no key process is left", || key_processes().is_empty());
}

#[test]
fn a_killed_key_process_fails_handshakes_with_its_code_until_replaced() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let pair = Pair::new(&rcgen::PKCS_ECDSA_P256_SHA256);
    let certs = Certificates::from_pem_isolated(pair.cert.as_bytes(), &pair.key_file).unwrap();
    let acceptor = TlsAcceptor::with_certificates(&certs).unwrap();
    let outcomes = Arc::new(Mutex::new(Vec::new()));
    let cert = pair.cert.clone();
    let key_file = pair.key_file.clone();
    giong::block_on({
        let outcomes = outcomes.clone();
        async move {
            let addr = serve(acceptor, outcomes.clone());
            let connector = || TlsConnector::with_root_pem(cert.as_bytes()).unwrap();
            assert_eq!(fetch(addr, &connector()).await.unwrap(), b"ok");

            let pids = key_processes();
            assert_eq!(pids.len(), 1);
            // SAFETY: a plain kill of our own child.
            assert_eq!(unsafe { libc::kill(pids[0] as i32, libc::SIGKILL) }, 0);
            assert!(fetch(addr, &connector()).await.is_err());
            let err = outcomes.lock().unwrap().pop().unwrap().unwrap_err();
            assert_eq!(code(&err), Some(Code::KeyProcessLost), "{err}");

            certs
                .replace_pem_isolated(&[(cert.as_bytes(), key_file.as_path())])
                .unwrap();
            assert_eq!(fetch(addr, &connector()).await.unwrap(), b"ok");
        }
    });
}

/// The key file is read by another process, for the code that names it: it
/// needs that code's capability grant, also through a link.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_key_file_needs_a_grant() {
    use giong::grant::{Access, Grant};
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let pair = Pair::new(&rcgen::PKCS_ECDSA_P256_SHA256);
    let cert = pair.cert.as_bytes();
    // A rule names no link, and the directory is behind one on macOS.
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    let dir = tmp.join(format!("giong-key-grant-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let (inside, link) = (dir.join("key.pem"), dir.join("link.pem"));
    std::fs::copy(&pair.key_file, &inside).unwrap();
    std::os::unix::fs::symlink(&pair.key_file, &link).unwrap();
    let grant = Grant::builder("keys")
        .files(&dir, Access::ReadOnly)
        .build()
        .unwrap();
    let work = async {
        let certs = Certificates::from_pem_isolated(cert, &inside).unwrap();
        for file in [&pair.key_file, &link] {
            let denied = |r: io::Result<()>| {
                let e = r.unwrap_err();
                assert_eq!(code(&e), Some(Code::GrantDenied), "{e}");
                assert!(giong::grant::is_refusal(&e), "{e}");
            };
            denied(Certificates::from_pem_isolated(cert, file).map(drop));
            denied(certs.add_pem_isolated(cert, file));
            denied(certs.replace_pem_isolated(&[(cert, file)]));
        }
        assert_eq!(certs.len(), 1);
    };
    giong::block_on(grant.scope(|| work));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The key process gets the file that was checked, open: not what the path
/// leads to when it looks, such as a file of another directory that has taken
/// the granted one's name.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_key_file_is_the_one_of_the_granted_directory() {
    use giong::grant::{Access, Grant};
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let new = || Pair::new(&rcgen::PKCS_ECDSA_P256_SHA256);
    let (pair, other) = (new(), new());
    // A rule names no link, and the directory is behind one on macOS.
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    let base = tmp.join(format!("giong-key-dir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("keys")).unwrap();
    let (dir, file) = (base.join("keys"), base.join("keys/key.pem"));
    std::fs::copy(&pair.key_file, &file).unwrap();
    let grant = Grant::builder("keys")
        .files(&dir, Access::ReadOnly)
        .build()
        .unwrap();
    std::fs::rename(&dir, base.join("moved")).unwrap();
    std::fs::create_dir(&dir).unwrap();
    std::fs::copy(&other.key_file, &file).unwrap();
    let load = async {
        // The key in the granted directory is the one of `pair`, and the
        // other is not.
        Certificates::from_pem_isolated(pair.cert.as_bytes(), &file).unwrap();
        let other = Certificates::from_pem_isolated(other.cert.as_bytes(), &file);
        other.map(drop).map_err(|e| code(&e))
    };
    let other = giong::block_on(grant.scope(|| load));
    assert_eq!(other, Err(Some(Code::BadCertificateData)));
    std::fs::remove_dir_all(&base).unwrap();
}
