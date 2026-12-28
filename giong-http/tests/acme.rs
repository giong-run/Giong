//! Certificates that get and renew themselves (`giong_http::acme`),
//! against an authority made for the tests that checks names as a real one
//! does (support/acme_ca.rs), and on request misbehaves.

#[path = "support/acme_ca.rs"]
mod acme_ca;

use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use acme_ca::{look, Behaviour, Ca, DAY};
use giong::error::Code;
use giong::net::TcpListener;
use giong_http::acme::{Acme, CertificateStatus, Renewer};
use giong_http::{Request, Response, Server};
use giong_tls::{Certificates, TlsAcceptor, TlsConnector};

const NAMES: &[&str] = &["example.com", "www.example.com"];
/// Never reached unless something is wrong.
const LONG: Duration = Duration::from_secs(60);

/// A directory that is removed at the end.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir();
        // A rule names no link, and the directory is behind one on macOS.
        #[cfg(unix)]
        let tmp = tmp.canonicalize().unwrap();
        let dir = tmp.join(format!("giong-acme-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }

    /// The names of the files whose name starts with `kind`.
    fn files(&self, kind: &str) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(&self.0) else {
            return Vec::new();
        };
        let mut files: Vec<_> = entries
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with(kind))
            .collect();
        files.sort();
        files
    }

    fn certificate(&self) -> Option<PathBuf> {
        let mut files = self.files("cert-").into_iter();
        files.find(|f| f.extension().unwrap() == "pem")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn acme(ca: &Ca, dir: &Dir) -> Acme {
    Acme::new(&ca.directory(), &dir.0)
        .certificate(NAMES)
        .agree_to_terms()
        .tls(ca.connector())
}

/// A server whose certificates come from `acme`.
struct Site {
    renewer: Renewer,
    port: u16,
    handle: giong::Handle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Site {
    fn start(acme: Acme) -> Self {
        Self::start_on(acme, 0)
    }

    /// The server runs on `worker` of three; the main futures of the others
    /// return at once.
    fn start_on(acme: Acme, serves: usize) -> Self {
        Self::start_by(serves, |handle| acme.start(handle).unwrap())
    }

    fn start_by(serves: usize, start: impl FnOnce(&giong::Handle) -> Renewer) -> Self {
        let runtime = giong::Builder::new().workers(3).build().unwrap();
        let handle = runtime.handle();
        let renewer = start(&handle);
        let acceptor = TlsAcceptor::with_certificates(renewer.certificates()).unwrap();
        let (tell, told) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            runtime
                .run(move |worker| {
                    let (acceptor, tell) = (acceptor.clone(), tell.clone());
                    async move {
                        if worker == serves {
                            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                            tell.send(listener.local_addr().unwrap().port()).unwrap();
                            let hello = |_: Request| async { Response::text("hello") };
                            Server::new().serve_tls(listener, acceptor, hello).await;
                        }
                    }
                })
                .unwrap();
        });
        Self {
            renewer,
            port: told.recv().unwrap(),
            handle,
            thread: Some(thread),
        }
    }

    /// One whose names `ca` finds on its port.
    fn known_to(ca: &Ca, acme: Acme) -> Self {
        let site = Self::start(acme);
        ca.change(|b| b.ports = vec![site.port]);
        site
    }

    fn ready(&self) {
        let renewer = self.renewer.clone();
        giong::block_on(giong::time::timeout(
            LONG,
            async move { renewer.ready().await },
        ))
        .unwrap_or_else(|_| panic!("not ready: {:?}", self.renewer));
    }

    fn status(&self) -> CertificateStatus {
        self.renewer.status().remove(0)
    }

    fn shown(&self) -> Vec<u8> {
        look(self.port, NAMES[0], &[b"h2"]).unwrap()
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.handle.shutdown();
        let _ = self.thread.take().unwrap().join();
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < LONG, "still waiting: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn in_days(at: SystemTime) -> f64 {
    match at.duration_since(SystemTime::now()) {
        Ok(d) => d.as_secs_f64() / DAY.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64() / DAY.as_secs_f64(),
    }
}

#[test]
fn the_first_certificate_comes_and_lasts_over_a_restart() {
    let ca = Ca::start(Behaviour {
        // Every fourth request is refused for its nonce, as on a busy
        // authority.
        bad_nonce: 4,
        ..Behaviour::default()
    });
    let dir = Dir::new();
    let site = Site::known_to(&ca, acme(&ca, &dir));
    // Nothing to show before: a client is refused, if it comes in time.
    if look(site.port, NAMES[0], &[b"h2"]).is_ok() {
        assert!(!site.renewer.certificates().is_empty());
    }
    site.ready();
    let shown = site.shown();
    let status = site.status();
    assert_eq!(status.names, NAMES);
    assert!((89.9..90.1).contains(&in_days(status.expires.unwrap())));
    // A third of its life before the end.
    assert!((59.9..60.1).contains(&in_days(status.next_attempt)));
    assert_eq!((status.failures, status.last_error), (0, None));
    assert_eq!(ca.issued(), 1);
    // Nobody else reads the keys, and nothing of the order is left.
    #[cfg(unix)]
    for file in dir.files("") {
        use std::os::unix::fs::PermissionsExt;
        let mode = file.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", file.display());
    }
    assert!(dir.files("order-").is_empty() && dir.files("challenge-").is_empty());
    drop(site);

    // The next start has it at once, without the authority.
    let site = Site::start(acme(&ca, &dir));
    assert_eq!(site.shown(), shown);
    site.ready();
    assert_eq!(ca.orders().len(), 1);
}

#[test]
fn a_certificate_is_renewed_when_the_authority_says_while_clients_connect() {
    let soon = (-3600, -1800);
    let later = (20 * 24 * 3600, 21 * 24 * 3600);
    let ca = Ca::start(Behaviour {
        windows: vec![soon, later],
        ..Behaviour::default()
    });
    let dir = Dir::new();
    let site = Site::known_to(&ca, acme(&ca, &dir).profile("classic"));
    site.ready();
    // Every client from the first certificate on is served.
    let first = site.shown();
    let mut last = first.clone();
    let mut changes = 0;
    wait_until("the renewal", || {
        let shown = site.shown();
        changes += usize::from(shown != last);
        last = shown;
        ca.issued() == 2 && (1.0..50.0).contains(&in_days(site.status().next_attempt))
    });
    assert_eq!(ca.issued(), 2);
    assert!(changes <= 1);
    assert_ne!(site.shown(), first);
    let moment = in_days(site.status().next_attempt);
    assert!((19.9..21.1).contains(&moment), "{moment}");
    let orders = ca.orders();
    assert_eq!(orders[0]["profile"], "classic");
    assert!(orders[0]["replaces"].is_null());
    assert!(orders[1]["replaces"].as_str().unwrap().contains('.'));
}

#[test]
fn renewal_goes_on_when_workers_end() {
    let ca = Ca::start(Behaviour::default());
    let dir = Dir::new();
    let site = Site::start_on(acme(&ca, &dir), 2);
    // Long after workers 0 and 1 have ended.
    std::thread::sleep(Duration::from_millis(300));
    ca.change(|b| b.ports = vec![site.port]);
    site.ready();
    assert_eq!(ca.issued(), 1);
}

#[test]
fn an_order_the_authority_will_not_link_is_made_without_the_link() {
    let ca = Ca::start(Behaviour {
        windows: vec![(-3600, -1800), (24 * 3600, 48 * 3600)],
        refuse_replaces: true,
        ..Behaviour::default()
    });
    let dir = Dir::new();
    let site = Site::known_to(&ca, acme(&ca, &dir));
    wait_until("two certificates", || ca.issued() == 2);
    wait_until("its window", || in_days(site.status().next_attempt) > 0.9);
    assert_eq!(site.status().failures, 0);
}

#[test]
fn an_authority_that_always_says_now_is_not_asked_without_end() {
    let ca = Ca::start(Behaviour {
        windows: vec![(-3600, -1800)],
        ..Behaviour::default()
    });
    let dir = Dir::new();
    let site = Site::known_to(&ca, acme(&ca, &dir));
    wait_until("two certificates", || ca.issued() == 2);
    wait_until("the wait", || in_days(site.status().next_attempt) > 0.0);
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(ca.issued(), 2);
    let wait = in_days(site.status().next_attempt) * 24.0 * 60.0;
    assert!((0.8..=1.2).contains(&wait), "{wait}");
}

#[test]
fn without_advice_a_certificate_is_renewed_by_its_dates() {
    // Issued with 70 of its 90 days gone: a third is not left.
    let ca = Ca::start(Behaviour {
        life: 90 * DAY,
        age: 70 * DAY,
        ..Behaviour::default()
    });
    let dir = Dir::new();
    let site = Site::known_to(&ca, acme(&ca, &dir));
    site.ready();
    ca.change(|b| b.age = Duration::ZERO);
    wait_until("the renewal", || {
        in_days(site.status().expires.unwrap()) > 80.0
    });
}

#[test]
fn a_dead_or_broken_authority_leaves_the_certificate_in_use() {
    for (what, status, body, code) in [
        ("an outage", 503, "", "GIONG-E2041"),
        ("not JSON", 200, "<html>welcome</html>", "GIONG-E2042"),
        ("another JSON", 200, "[1, 2]", "GIONG-E2042"),
        (
            "links without TLS",
            200,
            r#"{"newNonce": "http://localhost/", "newAccount": "http://localhost/"}"#,
            "GIONG-E2042",
        ),
    ] {
        // The first is about to expire when it comes, with less than a
        // sixth left; then the trouble starts.
        let ca = Ca::start(Behaviour {
            age: 80 * DAY,
            instead: vec![("/dir", status, body.to_owned())],
            instead_after: 1,
            ..Behaviour::default()
        });
        let dir = Dir::new();
        let site = Site::known_to(&ca, acme(&ca, &dir));
        site.ready();
        let shown = site.shown();
        wait_until(what, || site.status().failures == 1);
        let status = site.status();
        let error = status.last_error.unwrap();
        assert!(error.starts_with("GIONG-E2046"), "{what}: {error}");
        assert!(error.contains(code), "{what}: {error}");
        let wait = in_days(status.next_attempt) * 24.0 * 60.0;
        // One minute, or the two that Retry-After asks for.
        assert!((0.9..=2.3).contains(&wait), "{what}: {wait}");
        assert_eq!(site.shown(), shown);
    }
}

#[test]
fn a_refusal_is_told_with_its_reason_and_kept_over_a_restart() {
    let limited = r#"{"type": "urn:ietf:params:acme:error:rateLimited",
        "detail": "too many\n\u001b[31mcertificates"}"#;
    let ca = Ca::start(Behaviour {
        instead: vec![("/newOrder", 429, limited.into())],
        ..Behaviour::default()
    });
    let dir = Dir::new();
    let site = Site::known_to(&ca, acme(&ca, &dir));
    wait_until("the refusal", || site.status().failures == 1);
    let status = site.status();
    let error = status.last_error.clone().unwrap();
    assert!(error.starts_with("GIONG-E2042"), "{error}");
    // One line, without the terminal's control characters.
    assert!(
        error.contains("rateLimited: too many  [31mcertificates"),
        "{error}"
    );
    let wait = in_days(status.next_attempt) * 24.0 * 60.0;
    assert!((1.9..=2.3).contains(&wait), "Retry-After says 2: {wait}");
    drop(site);
    // A server that is started again and again asks no more often.
    let asked = ca.count("dir");
    let site = Site::start(acme(&ca, &dir));
    assert_eq!(site.status(), status);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(ca.count("dir"), asked);
}

#[test]
fn a_name_that_leads_elsewhere_is_said_to() {
    let ca = Ca::start(Behaviour::default());
    // A server that knows nothing of the check.
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = other.local_addr().unwrap().port();
    std::thread::spawn(move || while other.accept().is_ok() {});
    ca.change(|b| b.ports = vec![port]);
    let dir = Dir::new();
    let site = Site::start(acme(&ca, &dir));
    wait_until("the failed check", || site.status().failures == 1);
    let error = site.status().last_error.unwrap();
    assert!(error.starts_with("GIONG-E2043"), "{error}");
    assert!(error.contains("example.com: connection: port"), "{error}");
    assert!(dir.files("challenge-").is_empty());
}

#[test]
fn a_lost_or_damaged_state_directory() {
    let ca = Ca::start(Behaviour::default());
    let dir = Dir::new();
    let site = Site::known_to(&ca, acme(&ca, &dir));
    site.ready();
    let shown = site.shown();
    let file = dir.certificate().unwrap();
    let whole = std::fs::read(&file).unwrap();
    drop(site);

    // Damaged files count as missing: a new certificate is ordered.
    std::fs::write(&file, &whole[..whole.len() / 2]).unwrap();
    for file in dir.files("") {
        if file.extension().is_some_and(|e| e == "json") {
            std::fs::write(&file, b"{\"failures\": -1, \"window\": 7").unwrap();
        }
    }
    let site = Site::known_to(&ca, acme(&ca, &dir));
    site.ready();
    assert_ne!(site.shown(), shown);
    assert_eq!(ca.issued(), 2);
}

/// A process that died right after it saved the certificate leaves the order,
/// with a copy of the key, and the times of before.
#[test]
fn what_is_left_of_a_finished_order_goes_away() {
    let ca = Ca::start(Behaviour::default());
    let dir = Dir::new();
    let site = Site::known_to(&ca, acme(&ca, &dir));
    site.ready();
    drop(site);
    let times = dir.certificate().unwrap().with_extension("json");
    std::fs::remove_file(&times).unwrap();
    let order = times.file_name().unwrap().to_str().unwrap();
    let order = times.with_file_name(order.replace("cert-", "order-"));
    std::fs::write(
        &order,
        br#"{"url": "gone", "key": "a key", "replaces": ""}"#,
    )
    .unwrap();

    let _site = Site::known_to(&ca, acme(&ca, &dir));
    wait_until("the end of the order", || !order.exists() && times.exists());
    assert_eq!(ca.issued(), 1);
}

#[test]
fn a_new_name_is_added_without_a_gap() {
    let ca = Ca::start(Behaviour::default());
    let dir = Dir::new();
    let site = Site::known_to(&ca, acme(&ca, &dir));
    site.ready();
    let shown = site.shown();
    drop(site);
    // The authority is away when the server starts with another name: the
    // old certificate serves the names it has.
    ca.change(|b| b.instead = vec![("/dir", 503, String::new())]);
    let more = acme(&ca, &dir).certificate(&["example.com", "new.example.com"]);
    let site = Site::start(more);
    assert_eq!(site.shown(), shown);
    assert_eq!(site.renewer.status()[1].expires, None);
    drop(site);
    // Also when the names are other ones and share only some with it.
    let other = Acme::new(&ca.directory(), &dir.0)
        .certificate(&["example.com", "new.example.com"])
        .agree_to_terms()
        .tls(ca.connector());
    let site = Site::start(other);
    assert_eq!(site.shown(), shown);
    assert_eq!(site.status().expires, None);
}

#[test]
fn a_certificate_that_is_not_what_was_asked_for_is_never_served() {
    let expired = Behaviour {
        life: DAY,
        age: 2 * DAY,
        ..Behaviour::default()
    };
    let lacks_a_name = Behaviour {
        forgets_a_name: true,
        ..Behaviour::default()
    };
    for (what, behaviour) in [("expired", expired), ("lacks a name", lacks_a_name)] {
        let ca = Ca::start(behaviour);
        let dir = Dir::new();
        let site = Site::known_to(&ca, acme(&ca, &dir));
        wait_until(what, || {
            site.status().failures == 1 || site.status().expires.is_some()
        });
        assert_eq!(ca.issued(), 1, "{what}");
        assert!(site.renewer.certificates().is_empty(), "{what}");
        let error = site.status().last_error.unwrap();
        assert!(error.contains("cannot be used"), "{what}: {error}");
        // Neither kept, nor taken up again by the next attempt.
        assert_eq!(dir.certificate(), None, "{what}");
        assert!(dir.files("order-").is_empty(), "{what}");
    }
}

/// While the server orders its first certificate, another process puts the
/// second in place: it is taken from the store, not ordered.
#[test]
fn what_another_process_has_done_just_before_is_not_done_again() {
    let ca = Ca::start(Behaviour::default());
    let second: &[&str] = &["second.example.com"];
    let theirs = Dir::new();
    let site = Site::known_to(
        &ca,
        Acme::new(&ca.directory(), &theirs.0)
            .certificate(second)
            .agree_to_terms()
            .tls(ca.connector()),
    );
    site.ready();
    let shown = look(site.port, second[0], &[b"h2"]).unwrap();
    drop(site);

    let dir = Dir::new();
    let mut files = theirs.files("cert-");
    let to = dir.0.clone();
    ca.change(|b| {
        b.before = Some(Box::new(move |_| {
            for file in files.drain(..) {
                std::fs::copy(&file, to.join(file.file_name().unwrap())).unwrap();
            }
        }));
    });
    let site = Site::known_to(&ca, acme(&ca, &dir).certificate(second));
    site.ready();
    assert_eq!(look(site.port, second[0], &[b"h2"]).unwrap(), shown);
    assert_eq!(ca.orders().len(), 2);
}

#[test]
fn what_cannot_work_is_refused_at_the_start() {
    let runtime = giong::Builder::new().workers(1).build().unwrap();
    let dir = Dir::new();
    let good = || Acme::new("https://localhost:1/dir", &dir.0).certificate(NAMES);
    let refused = |acme: Acme, what: &str| {
        let e = acme.start(&runtime.handle()).unwrap_err();
        assert_eq!(giong::error::code(&e), Some(Code::AcmeConfig), "{e}");
        assert!(e.to_string().contains(what), "{e}");
    };
    refused(good(), "agree_to_terms");
    let named = |names: &[&str]| {
        Acme::new("https://localhost:1/dir", &dir.0)
            .agree_to_terms()
            .certificate(names)
    };
    refused(named(&[]), "no name");
    refused(named(&["*.example.com"]), "wildcard");
    refused(named(&["192.0.2.1"]), "public DNS name");
    refused(named(&["https://example.com"]), "public DNS name");
    let many: Vec<String> = (0..101).map(|i| format!("n{i}.example.com")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    refused(named(&many), "101 names");
    refused(
        good()
            .agree_to_terms()
            .external_account("id", "not base64!"),
        "HMAC key",
    );
    let plain = Acme::new("http://localhost:1/dir", &dir.0);
    refused(plain.certificate(NAMES).agree_to_terms(), "https://");
    std::fs::write(&dir.0, b"a file").unwrap_or_else(|_| {
        std::fs::remove_dir_all(&dir.0).unwrap();
        std::fs::write(&dir.0, b"a file").unwrap();
    });
    refused(good().agree_to_terms(), "state directory");
    std::fs::remove_file(&dir.0).unwrap();
}

// ------------------------------------------------------------- processes

/// A server in a process of its own: this test binary again.
struct Process {
    child: Arc<Mutex<Child>>,
    trust: PathBuf,
    port_file: PathBuf,
}

impl Process {
    fn start(ca: &Ca, dir: &Dir) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        std::fs::create_dir_all(&dir.0).unwrap();
        let n = N.fetch_add(1, Ordering::Relaxed);
        // A file of its own: writing one that is there empties it first, under
        // the eyes of a process that was started a moment ago.
        let trust = dir.0.with_extension(format!("trust-{n}"));
        std::fs::write(&trust, &ca.trust).unwrap();
        let port_file = dir.0.with_extension(format!("port-{n}"));
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "a_process_of_its_own", "--nocapture"])
            .env("GIONG_TEST_ACME_DIRECTORY", ca.directory())
            .env("GIONG_TEST_ACME_STATE", &dir.0)
            .env("GIONG_TEST_ACME_TRUST", &trust)
            .env("GIONG_TEST_ACME_PORT", &port_file)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        Self {
            child: Arc::new(Mutex::new(child)),
            trust,
            port_file,
        }
    }

    fn port(&self) -> u16 {
        let mut port = None;
        wait_until("the process's port", || {
            let text = std::fs::read_to_string(&self.port_file).unwrap_or_default();
            port = text.strip_suffix('\n').and_then(|p| p.parse().ok());
            port.is_some()
        });
        port.unwrap()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
        for file in [&self.trust, &self.port_file] {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// Not a test but what [`Process`] runs.
#[test]
fn a_process_of_its_own() {
    let Ok(directory) = std::env::var("GIONG_TEST_ACME_DIRECTORY") else {
        return;
    };
    let var = |name: &str| PathBuf::from(std::env::var_os(name).unwrap());
    let trust = std::fs::read(var("GIONG_TEST_ACME_TRUST")).unwrap();
    let site = Site::start(
        Acme::new(&directory, var("GIONG_TEST_ACME_STATE"))
            .certificate(NAMES)
            .agree_to_terms()
            .tls(TlsConnector::with_root_pem(&trust).unwrap()),
    );
    let port_file = var("GIONG_TEST_ACME_PORT");
    std::fs::write(port_file, format!("{}\n", site.port)).unwrap();
    // Killed by its parent, or gone with it soon after.
    std::thread::sleep(Duration::from_secs(120));
}

#[test]
fn two_processes_make_one_order_and_both_answer() {
    let ca = Ca::start(Behaviour::default());
    let dir = Dir::new();
    let one = Process::start(&ca, &dir);
    let two = Process::start(&ca, &dir);
    // Each name has to answer on both: also in the process that did not
    // order.
    let ports = vec![one.port(), two.port()];
    ca.change(|b| b.ports = ports.clone());
    let shown = |port: u16| look(port, NAMES[0], &[b"h2"]).ok();
    wait_until("both have the certificate", || {
        ports.iter().all(|port| shown(*port).is_some())
    });
    assert_eq!(shown(ports[0]), shown(ports[1]));
    assert_eq!((ca.count("newOrder"), ca.issued()), (1, 1));
}

/// Kills the server when the authority gets its nth request, for every n
/// until the certificate is in place: the next start finishes the work, and
/// a certificate that was issued already is not issued again.
#[test]
fn killed_at_any_step_the_next_start_goes_on() {
    std::thread::scope(|scope| {
        for step in 1..=16 {
            scope.spawn(move || killed_at(step));
        }
    });
}

fn killed_at(step: usize) {
    let ca = Ca::start(Behaviour::default());
    let dir = Dir::new();
    let first = Process::start(&ca, &dir);
    let child = first.child.clone();
    ca.change(|b| {
        b.before = Some(Box::new(move |count| {
            if count == step {
                let _ = child.lock().unwrap().kill();
            }
        }));
    });
    let port = first.port();
    ca.change(|b| b.ports = vec![port]);
    wait_until("its end, or its certificate", || {
        first.child.lock().unwrap().try_wait().unwrap().is_some() || dir.certificate().is_some()
    });
    drop(first);
    let before = ca.issued();

    let second = Process::start(&ca, &dir);
    let port = second.port();
    ca.change(|b| b.ports = vec![port]);
    wait_until("the certificate", || look(port, NAMES[0], &[b"h2"]).is_ok());
    wait_until("the end of the order", || dir.files("order-").is_empty());
    let pem = std::fs::read(dir.certificate().unwrap()).unwrap();
    Certificates::from_pem(&pem, &pem).unwrap();
    assert_eq!(ca.issued(), 1, "killed at {step}, {before} issued then");
}

/// The state directory is made, read and written by the grants of the code
/// that started the client: whoever's connection asks for a certificate, and
/// on whatever thread the files are.
#[cfg(feature = "unstable-grants")]
mod grants {
    use super::*;
    // On Windows no rule for files builds yet.
    #[cfg(unix)]
    use giong::grant::Access;
    use giong::grant::{Grant, GrantBuilder};

    fn start(acme: Acme, grant: GrantBuilder, handle: &giong::Handle) -> std::io::Result<Renewer> {
        let grant = grant.build().unwrap();
        giong::block_on(grant.scope(|| async { acme.start(handle) }))
    }

    #[cfg(unix)]
    #[test]
    fn certificates_come_and_last_where_the_grant_allows_writing() {
        let ca = Ca::start(Behaviour::default());
        let around = Dir::new();
        std::fs::create_dir(&around.0).unwrap();
        // Not there yet, nor is the directory it is in.
        let dir = Dir(around.0.join("made/by it"));
        let grant = || {
            Grant::builder("renews")
                .connect("localhost:*")
                .files(&around.0, Access::ReadWrite)
        };
        let started = |acme| Site::start_by(0, |handle| start(acme, grant(), handle).unwrap());
        let site = started(acme(&ca, &dir));
        ca.change(|b| b.ports = vec![site.port]);
        site.ready();
        let shown = site.shown();
        wait_until("the end of the order", || dir.files("order-").is_empty());
        assert!(dir.files("challenge-").is_empty());
        for path in dir.files("").into_iter().chain([dir.0.clone()]) {
            use std::os::unix::fs::PermissionsExt;
            let mode = path.metadata().unwrap().permissions().mode() & 0o777;
            let own = if path.is_dir() { 0o700 } else { 0o600 };
            assert_eq!(mode, own, "{}", path.display());
        }
        drop(site);

        // The next start has it at once, from the file.
        ca.change(|b| b.instead = vec![("/", 503, String::new())]);
        let site = started(acme(&ca, &dir));
        assert_eq!(site.shown(), shown);
        assert_eq!(ca.issued(), 1);
    }

    #[test]
    fn a_state_directory_that_is_not_granted_is_neither_made_nor_read() {
        let dir = Dir::new();
        std::fs::create_dir(&dir.0).unwrap();
        // What another service keeps there.
        let kept = dir.0.join("kept");
        std::fs::create_dir(&kept).unwrap();
        let cert = rcgen::generate_simple_self_signed([NAMES[0].to_owned()]).unwrap();
        let pem = cert.key_pair.serialize_pem() + &cert.cert.pem();
        let name = format!("cert-{:032}.pem", 7);
        std::fs::write(kept.join(&name), pem).unwrap();

        let runtime = giong::Builder::new().workers(1).build().unwrap();
        let refused = |at: &std::path::Path, grant: GrantBuilder| {
            let acme = Acme::new("https://localhost:1/", at)
                .certificate(NAMES)
                .agree_to_terms();
            let e = start(acme, grant, &runtime.handle()).unwrap_err();
            assert_eq!(giong::error::code(&e), Some(Code::GrantDenied), "{e}");
        };
        let nothing = || Grant::builder("nothing");
        refused(&dir.0.join("made/by/it"), nothing());
        refused(&kept, nothing());
        #[cfg(unix)]
        refused(&kept, nothing().files(&dir.0, Access::ReadOnly));
        let there: Vec<_> = std::fs::read_dir(&kept).unwrap().collect();
        assert_eq!(there.len(), 1, "{there:?}");
        assert_eq!(
            there[0].as_ref().unwrap().file_name().to_str(),
            Some(&*name)
        );
        assert_eq!(dir.files(""), [kept]);
    }
}
