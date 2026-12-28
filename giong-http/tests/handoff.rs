//! Live connections handed to the next process of the service at shutdown
//! (`Server::handoff_path`). The test process is the old
//! generation; the new one is this test binary started again, running
//! `child_generation` with the listening socket passed as systemd does.
#![cfg(all(feature = "unstable-handoff", feature = "tls", target_os = "linux"))]

use std::collections::BTreeMap;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Wake, Waker};
use std::time::{Duration, Instant};

use giong::budget::{Budget, Limits};
use giong_http::{Request, Response, Server};
use giong_tls::{Certificates, TlsAcceptor};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

const PARK: Duration = Duration::from_millis(50);
/// How long `/slow` takes: longer than the default `shutdown_linger`.
const SLOW: Duration = Duration::from_millis(300);
/// Whether `/held` is answered now, in the one test that asks for it.
static LET_GO: AtomicBool = AtomicBool::new(false);

fn server(path: &Path) -> Server {
    Server::new()
        .park_idle_after(PARK)
        .handoff_path(path.to_path_buf())
}

async fn answer(req: Request) -> Response {
    #[cfg(feature = "websocket")]
    if giong_http::websocket::is_upgrade(&req) {
        let config = giong_http::websocket::Config::new();
        return giong_http::websocket::upgrade(&req, &config, |ws| async move {
            while let Ok(Some(msg)) = ws.recv().await {
                if ws.send(msg).await.is_err() {
                    return;
                }
            }
        });
    }
    if req.path() == "/slow" {
        giong::time::sleep(SLOW).await;
    }
    if req.path() == "/held" {
        while !LET_GO.load(Ordering::Relaxed) {
            giong::time::sleep(Duration::from_millis(5)).await;
        }
    }
    if req.path() == "/worker" {
        let (pid, worker) = (std::process::id(), giong::worker_id());
        return Response::new(200).body(format!("pid {pid} worker {worker}"));
    }
    if req.path() == "/budget" {
        let budget = giong::budget::current();
        let name = budget.as_ref().map_or("none", |b| b.name());
        return Response::new(200).body(format!("{} {name}", giong::worker_id()));
    }
    #[cfg(feature = "unstable-grants")]
    if req.path() == "/grant" {
        // The innermost, where there is one: `live` has all others too.
        let grant = giong::companion::active().then(giong::grant::live);
        let grant = grant.and_then(|mut around| around.pop());
        let label = grant.as_ref().map_or("none", |g| g.label());
        return Response::new(200).body(format!("{} {label}", giong::worker_id()));
    }
    Response::new(200).body(format!("pid {}", std::process::id()))
}

fn acceptor(dir: &Path) -> TlsAcceptor {
    let certs = Certificates::from_pem(
        &std::fs::read(dir.join("cert.pem")).unwrap(),
        &std::fs::read(dir.join("key.pem")).unwrap(),
    )
    .unwrap();
    TlsAcceptor::with_certificates(&certs).unwrap()
}

/// The new generation, when started by a test below.
#[test]
#[ignore = "run by the other tests as the new process"]
fn child_generation() {
    let Some(dir) = std::env::var_os("GIONG_HANDOFF_TEST_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let tls = std::env::var_os("GIONG_HANDOFF_TEST_TLS").is_some();
    let sockets = Arc::new(giong::net::activated_sockets().unwrap());
    let workers = std::env::var("GIONG_HANDOFF_TEST_WORKERS").map_or(1, |w| w.parse().unwrap());
    giong::Builder::new()
        .workers(workers)
        .shutdown_on_signals(true)
        .build()
        .unwrap()
        .run(move |worker| {
            let (sockets, dir) = (sockets.clone(), dir.clone());
            async move {
                let listener = sockets[0].tcp_listener().unwrap();
                let max = std::env::var("GIONG_HANDOFF_TEST_MAX").map(|m| m.parse().unwrap());
                let mut server = server(&dir.join("handoff.sock"));
                if let Ok(max) = max {
                    server = server.max_connections(max);
                }
                let serving = dir.join(format!("serving-{}-{worker}", std::process::id()));
                if std::env::var_os("GIONG_HANDOFF_TEST_BUDGETS").is_some() {
                    let budget = Budget::new(budget_of(worker), Limits::new());
                    // Its connections stay in the task they are taken up in:
                    // one that parked is served by its accept loop.
                    let server = server.park_idle_after(Duration::from_secs(30));
                    let serve = budget.enter(server.serve(listener, answer));
                    return tell_once_polled(serve, &serving).await;
                }
                #[cfg(feature = "unstable-grants")]
                if std::env::var_os("GIONG_HANDOFF_TEST_GRANTS").is_some() {
                    let grant = giong::grant::Grant::builder(grant_of(worker))
                        .files(dir.canonicalize().unwrap(), giong::grant::Access::ReadWrite)
                        .build()
                        .unwrap();
                    // From the directory this process runs in, which is `dir`.
                    // Its connections stay in the task they are taken up in:
                    // one that parked is served by its accept loop.
                    let server = server
                        .handoff_path("handoff.sock")
                        .park_idle_after(Duration::from_secs(30));
                    let serve = grant.scope(|| server.serve(listener, answer));
                    return tell_once_polled(serve, &serving).await;
                }
                if tls {
                    let serve = server.serve_tls(listener, acceptor(&dir), answer);
                    tell_once_polled(serve, &serving).await;
                } else {
                    tell_once_polled(server.serve(listener, answer), &serving).await;
                }
            }
        })
        .unwrap();
}

/// The budget a worker of the new generation serves in.
fn budget_of(worker: usize) -> String {
    format!("the budget of worker {worker}")
}

/// The label of the grant a worker of the new generation serves under.
#[cfg(feature = "unstable-grants")]
fn grant_of(worker: usize) -> String {
    format!("the grant of worker {worker}")
}

/// Runs `serve`, and makes the file `serving` once it has been polled: this
/// worker's accept loop runs, and takes connections over.
async fn tell_once_polled(serve: impl Future<Output = ()>, serving: &Path) {
    let mut serve = std::pin::pin!(serve);
    let mut told = false;
    std::future::poll_fn(|cx| {
        let polled = serve.as_mut().poll(cx);
        if !told {
            told = true;
            std::fs::write(serving, "").unwrap();
        }
        polled
    })
    .await
}

struct Setup {
    dir: PathBuf,
    listener: std::net::TcpListener,
    roots: RootCertStore,
}

fn setup(name: &str) -> Setup {
    let dir =
        std::env::temp_dir().join(format!("giong-handoff-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(dir.join("cert.pem"), key.cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), key.key_pair.serialize_pem()).unwrap();
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(key.cert.der().to_vec()))
        .unwrap();
    Setup {
        dir,
        listener: std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
        roots,
    }
}

fn inode(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.ino())
}

/// Starts the new generation, of one worker, with the listening socket, and
/// waits until it has bound the hand-over path.
fn start_child(s: &Setup, tls: bool) -> Child {
    start_child_with(s, tls, 1)
}

/// As [`start_child`], with this many workers, all of them serving.
fn start_child_with(s: &Setup, tls: bool, workers: usize) -> Child {
    start_child_for(s, tls, workers, None)
}

/// As [`start_child_with`], with this variable set too.
fn start_child_for(s: &Setup, tls: bool, workers: usize, set: Option<(&str, &str)>) -> Child {
    let sock = s.dir.join("handoff.sock");
    let before = inode(&sock);
    // SAFETY: plain system call on a descriptor this process owns.
    let fd = unsafe { libc::fcntl(s.listener.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 100) };
    assert!(fd >= 100);
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg("LISTEN_PID=$$ exec \"$0\" --exact child_generation --ignored --nocapture")
        .arg(std::env::current_exe().unwrap())
        .env("LISTEN_FDS", "1")
        .env("GIONG_HANDOFF_TEST_WORKERS", workers.to_string())
        .env("GIONG_HANDOFF_TEST_DIR", &s.dir)
        .current_dir(&s.dir);
    if tls {
        cmd.env("GIONG_HANDOFF_TEST_TLS", "1");
    }
    cmd.envs(set);
    // SAFETY: dup2 is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if libc::dup2(fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().unwrap();
    // SAFETY: closes this process's duplicate.
    unsafe { libc::close(fd) };
    let deadline = Instant::now() + Duration::from_secs(30);
    let serving = |worker| {
        let name = format!("serving-{}-{worker}", child.id());
        s.dir.join(name).exists()
    };
    while inode(&sock) == before || !(0..workers).all(serving) {
        assert!(
            Instant::now() < deadline,
            "the new generation did not start"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    child
}

/// A generation that a failed test does not leave behind.
struct Generation(Child);

impl Drop for Generation {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Generation {
    /// Shuts it down and waits until it has handed its connections over.
    fn stop(mut self) {
        // SAFETY: plain system call.
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        assert!(self.0.wait().unwrap().success());
    }
}

fn stop(mut child: Child) {
    // SAFETY: plain system call.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let _ = child.wait();
}

/// The old generation: this process, until `handle.shutdown()`.
fn start_old(s: &Setup, tls: bool) -> (giong::Handle, std::thread::JoinHandle<()>) {
    start_old_with(s, tls, |server| server, None)
}

fn start_old_allowing(
    s: &Setup,
    tls: bool,
    allow_exe: PathBuf,
) -> (giong::Handle, std::thread::JoinHandle<()>) {
    start_old_with(
        s,
        tls,
        move |server| server.handoff_allow_exe(allow_exe.clone()),
        None,
    )
}

/// With `pause`, the old generation's worker stops for that long as soon as
/// the shutdown reaches it, as when the machine is too busy to run it.
fn start_old_with(
    s: &Setup,
    tls: bool,
    tweak: impl Fn(Server) -> Server + Send + Sync + Clone + 'static,
    pause: Option<Duration>,
) -> (giong::Handle, std::thread::JoinHandle<()>) {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let listener = s.listener.try_clone().unwrap();
    let dir = s.dir.clone();
    let thread = std::thread::spawn(move || {
        let listener = Arc::new(listener);
        rt.run(move |_| {
            let (listener, dir, tweak) = (listener.clone(), dir.clone(), tweak.clone());
            async move {
                let listener = giong::net::TcpListener::from_std(listener.try_clone().unwrap());
                let server = tweak(server(&dir.join("handoff.sock")));
                if let Some(pause) = pause {
                    drop(giong::spawn(async move {
                        giong::until_shutdown(std::future::pending::<()>()).await;
                        std::thread::sleep(pause);
                    }));
                }
                if tls {
                    server.serve_tls(listener, acceptor(&dir), answer).await;
                } else {
                    server.serve(listener, answer).await;
                }
            }
        })
        .unwrap();
    });
    (handle, thread)
}

/// One response: its body.
fn read_response(r: &mut impl Read) -> std::io::Result<String> {
    let mut got = Vec::new();
    let mut byte = [0u8; 1];
    while !got.ends_with(b"\r\n\r\n") {
        if r.read(&mut byte)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        got.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&got).to_ascii_lowercase();
    assert!(!head.contains("connection: close"), "{head}");
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map(|v| v.trim().parse().unwrap())
        .unwrap();
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    Ok(String::from_utf8(body).unwrap())
}

const GET: &[u8] = b"GET / HTTP/1.1\r\nhost: localhost\r\n\r\n";

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn tls_client(addr: SocketAddr, roots: RootCertStore) -> StreamOwned<ClientConnection, TcpStream> {
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    let tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    StreamOwned::new(ClientConnection::new(Arc::new(config), name).unwrap(), tcp)
}

fn pid_of(body: &str) -> u32 {
    body.strip_prefix("pid ").unwrap().parse().unwrap()
}

#[test]
fn idle_tls_connections_go_on_in_the_next_process_without_a_handshake() {
    let s = setup("tls");
    let addr = s.listener.local_addr().unwrap();
    let (handle, old) = start_old(&s, true);
    let mut clients: Vec<_> = (0..20).map(|_| tls_client(addr, s.roots.clone())).collect();
    for c in &mut clients {
        c.write_all(GET).unwrap();
        assert_eq!(pid_of(&read_response(c).unwrap()), std::process::id());
    }
    let child = start_child(&s, true);
    std::thread::sleep(PARK * 4);
    handle.shutdown();
    old.join().unwrap();
    for c in &mut clients {
        for _ in 0..3 {
            c.write_all(GET).unwrap();
            assert_eq!(pid_of(&read_response(c).unwrap()), child.id());
        }
        // The one handshake the connection ever had.
        assert_eq!(c.conn.handshake_kind(), Some(rustls::HandshakeKind::Full));
    }
    stop(child);
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[test]
fn a_request_that_arrives_during_the_hand_over_is_answered_by_one_process() {
    let s = setup("plain");
    let addr = s.listener.local_addr().unwrap();
    let (handle, old) = start_old(&s, false);
    let mut clients: Vec<_> = (0..20)
        .map(|_| {
            let c = TcpStream::connect(addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            c
        })
        .collect();
    for c in &mut clients {
        c.write_all(GET).unwrap();
        assert_eq!(pid_of(&read_response(c).unwrap()), std::process::id());
    }
    let child = start_child(&s, false);
    std::thread::sleep(PARK * 4);
    // Requests on their way while the old process hands its connections
    // over: each is answered once, by one of the two.
    for c in &mut clients {
        c.write_all(GET).unwrap();
    }
    handle.shutdown();
    for c in &mut clients {
        let pid = pid_of(&read_response(c).unwrap());
        assert!(pid == std::process::id() || pid == child.id(), "{pid}");
    }
    old.join().unwrap();
    for c in &mut clients {
        c.write_all(GET).unwrap();
        assert_eq!(pid_of(&read_response(c).unwrap()), child.id());
    }
    stop(child);
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// The old generation stops for longer than its `shutdown_linger` while it
/// hands its connections over: none is lost. It used to end once the
/// linger was over, whatever the hand-over had left to do, and with the
/// runtime's default `shutdown_grace` of zero, its tasks, the hand-over's
/// included, ended with it (#933).
#[test]
fn idle_connections_go_on_in_the_next_process_after_a_pause_at_shutdown() {
    let s = setup("pause");
    let addr = s.listener.local_addr().unwrap();
    let (handle, old) = start_old_with(&s, false, |server| server, Some(PARK * 6));
    let mut clients: Vec<_> = (0..20)
        .map(|_| {
            let c = TcpStream::connect(addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            c
        })
        .collect();
    for c in &mut clients {
        c.write_all(GET).unwrap();
        assert_eq!(pid_of(&read_response(c).unwrap()), std::process::id());
    }
    let child = start_child(&s, false);
    std::thread::sleep(PARK * 4);
    handle.shutdown();
    old.join().unwrap();
    for c in &mut clients {
        c.write_all(GET).unwrap();
        assert_eq!(pid_of(&read_response(c).unwrap()), child.id());
    }
    stop(child);
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// A request being answered when the shutdown comes, for longer than the
/// `shutdown_linger`, is answered by the old process, and its connection
/// then goes on in the new one.
#[test]
fn a_request_answered_for_longer_than_the_linger_finishes_and_its_connection_moves() {
    let s = setup("slow");
    let addr = s.listener.local_addr().unwrap();
    let (handle, old) = start_old(&s, false);
    let mut c = TcpStream::connect(addr).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    c.write_all(GET).unwrap();
    assert_eq!(pid_of(&read_response(&mut c).unwrap()), std::process::id());
    let child = start_child(&s, false);
    c.write_all(b"GET /slow HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .unwrap();
    // The request has reached its handler.
    std::thread::sleep(PARK);
    handle.shutdown();
    assert_eq!(pid_of(&read_response(&mut c).unwrap()), std::process::id());
    old.join().unwrap();
    c.write_all(GET).unwrap();
    assert_eq!(pid_of(&read_response(&mut c).unwrap()), child.id());
    stop(child);
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// The program polls `Server::serve`, with a waker that may be its own and
/// panic. The hand-over wakes it once it has sent what was parked. It ended
/// with that panic: a connection whose request was still being answered then
/// parked for nobody, and the shutdown waited for the `write_timeout`.
#[test]
fn a_waker_that_panics_does_not_end_the_hand_over() {
    struct Panics(Waker);
    impl Wake for Panics {
        fn wake(self: Arc<Self>) {
            self.0.wake_by_ref();
            panic!("this waker panics");
        }
    }
    let s = setup("waker");
    let addr = s.listener.local_addr().unwrap();
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let listener = Arc::new(s.listener.try_clone().unwrap());
    let path = s.dir.join("handoff.sock");
    let old = std::thread::spawn(move || {
        rt.run(move |_| {
            let listener = giong::net::TcpListener::from_std(listener.try_clone().unwrap());
            let server = server(&path);
            async move {
                let mut serve = std::pin::pin!(server.serve(listener, answer));
                let mut panics = None;
                std::future::poll_fn(|cx| {
                    let panics =
                        panics.get_or_insert_with(|| Arc::new(Panics(cx.waker().clone())).into());
                    serve.as_mut().poll(&mut Context::from_waker(panics))
                })
                .await
            }
        })
        .unwrap();
    });
    let connect = || {
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        c.write_all(GET).unwrap();
        assert_eq!(pid_of(&read_response(&mut c).unwrap()), std::process::id());
        c
    };
    let (mut slow, mut held) = (connect(), connect());
    let new = Generation(start_child(&s, false));
    slow.write_all(b"GET /slow HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .unwrap();
    held.write_all(b"GET /held HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .unwrap();
    // The requests have reached their handlers.
    std::thread::sleep(PARK);
    handle.shutdown();
    // The first is answered after the linger, when the accept loop waits for
    // the hand-over alone. The other one only when that connection has moved.
    for c in [&mut slow, &mut held] {
        assert_eq!(pid_of(&read_response(c).unwrap()), std::process::id());
        c.write_all(GET).unwrap();
        assert_eq!(pid_of(&read_response(c).unwrap()), new.0.id());
        LET_GO.store(true, Ordering::Relaxed);
    }
    old.join().unwrap();
    new.stop();
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[test]
fn without_a_new_process_connections_close_as_at_any_shutdown() {
    let s = setup("alone");
    let addr = s.listener.local_addr().unwrap();
    let (handle, old) = start_old(&s, false);
    let mut c = TcpStream::connect(addr).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    c.write_all(GET).unwrap();
    assert_eq!(pid_of(&read_response(&mut c).unwrap()), std::process::id());
    std::thread::sleep(PARK * 4);
    // The path leads back to this process: nothing is handed over.
    handle.shutdown();
    old.join().unwrap();
    let mut rest = Vec::new();
    assert_eq!(c.read_to_end(&mut rest).unwrap(), 0);
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[test]
fn a_new_process_of_another_executable_gets_nothing() {
    let s = setup("exe");
    let addr = s.listener.local_addr().unwrap();
    // Only /bin/sh may take the connections over: the new process (this
    // test binary) is refused, and the old one shuts down as without it.
    let (handle, old) = start_old_allowing(&s, false, PathBuf::from("/bin/sh"));
    let mut c = TcpStream::connect(addr).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    c.write_all(GET).unwrap();
    assert_eq!(pid_of(&read_response(&mut c).unwrap()), std::process::id());
    let child = start_child(&s, false);
    std::thread::sleep(PARK * 4);
    handle.shutdown();
    old.join().unwrap();
    let mut rest = Vec::new();
    assert_eq!(c.read_to_end(&mut rest).unwrap(), 0);
    let stats = giong_http::handoff_stats();
    assert!(stats.failures >= 1, "{stats:?}");
    assert_eq!(
        stats.last_failure,
        Some(giong::error::Code::HandoffRefused),
        "{stats:?}"
    );
    stop(child);
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// A parked HTTP/2 connection is not handed over (its header tables and
/// windows stay in the old process): it gets its GOAWAY at the shutdown and
/// its client connects again, to the new process. The idle HTTP/1.1
/// connection beside it moves.
#[test]
fn a_parked_http2_connection_gets_goaway_at_the_hand_over() {
    /// The next frame of `kind`: its payload.
    fn next(c: &mut TcpStream, kind: u8) -> Vec<u8> {
        loop {
            let mut head = [0; 9];
            c.read_exact(&mut head).unwrap();
            let mut payload = vec![0; usize::from(head[1]) << 8 | usize::from(head[2])];
            c.read_exact(&mut payload).unwrap();
            if head[3] == kind {
                return payload;
            }
        }
    }
    let s = setup("h2");
    let addr = s.listener.local_addr().unwrap();
    let (handle, old) = start_old(&s, false);
    let connect = || {
        let c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        c
    };
    let mut c = connect();
    // The preface, an empty SETTINGS, the acknowledgement of the server's,
    // and a request: GET https "/", authority "t".
    c.write_all(
        b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0\0\0\0\x04\x01\0\0\0\0\
          \0\0\x06\x01\x05\0\0\0\x01\x82\x87\x84\x41\x01t",
    )
    .unwrap();
    let body = String::from_utf8(next(&mut c, 0)).unwrap();
    assert_eq!(pid_of(&body), std::process::id());
    let mut http1 = connect();
    http1.write_all(GET).unwrap();
    read_response(&mut http1).unwrap();
    let child = start_child(&s, false);
    std::thread::sleep(PARK * 4);
    handle.shutdown();
    // The last stream it served, and no error.
    assert_eq!(next(&mut c, 7), [0, 0, 0, 1, 0, 0, 0, 0]);
    assert_eq!(c.read(&mut [0; 1]).unwrap(), 0);
    old.join().unwrap();
    http1.write_all(GET).unwrap();
    assert_eq!(pid_of(&read_response(&mut http1).unwrap()), child.id());
    stop(child);
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// A WebSocket is not an idle HTTP/1.1 connection: it never parks, so it is
/// never offered to the hand-over. At the shutdown it gets `1001` and
/// closes (its client connects again, to the new process), and it does not
/// hold the old process up; the idle connection beside it moves.
#[cfg(feature = "websocket")]
#[test]
fn an_upgraded_websocket_closes_with_going_away_and_is_not_handed_over() {
    let s = setup("websocket");
    let addr = s.listener.local_addr().unwrap();
    let (handle, old) = start_old(&s, false);
    let connect = || {
        let c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        c
    };
    let mut idle = connect();
    idle.write_all(GET).unwrap();
    assert_eq!(
        pid_of(&read_response(&mut idle).unwrap()),
        std::process::id()
    );
    let mut ws = connect();
    ws.write_all(
        b"GET /ws HTTP/1.1\r\nhost: localhost\r\nupgrade: websocket\r\n\
          connection: Upgrade\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
          sec-websocket-version: 13\r\n\r\n",
    )
    .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(ws.read(&mut byte).unwrap(), 1);
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    assert!(head.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="), "{head}");
    // A masked text frame, "hi", echoed unmasked.
    ws.write_all(&[0x81, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2])
        .unwrap();
    let mut echoed = [0u8; 4];
    ws.read_exact(&mut echoed).unwrap();
    assert_eq!(echoed, [0x81, 2, b'h', b'i']);
    let child = start_child(&s, false);
    std::thread::sleep(PARK * 4);
    handle.shutdown();
    old.join().unwrap();
    let mut close = [0u8; 4];
    ws.read_exact(&mut close).unwrap();
    assert_eq!(close[0], 0x88, "{close:?}");
    assert_eq!(u16::from_be_bytes([close[2], close[3]]), 1001);
    let mut rest = vec![0; close[1] as usize - 2];
    ws.read_exact(&mut rest).unwrap();
    let mut after = Vec::new();
    assert_eq!(ws.read_to_end(&mut after).unwrap(), 0, "{after:?}");
    idle.write_all(GET).unwrap();
    assert_eq!(pid_of(&read_response(&mut idle).unwrap()), child.id());
    stop(child);
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// Connections are spread over the workers of the process that takes them,
/// whichever of its workers the old one's reached: over several deploys, to
/// more workers and to fewer. All used to go to one worker, and stay there.
fn handed_connections_spread(name: &str, tls: bool) {
    trait Client: Read + Write {}
    impl<T: Read + Write> Client for T {}
    const CONNECTIONS: usize = 64;
    let s = setup(name);
    let addr = s.listener.local_addr().unwrap();
    let mut old = Generation(start_child_with(&s, tls, 4));
    let mut clients: Vec<Box<dyn Client>> = (0..CONNECTIONS)
        .map(|_| -> Box<dyn Client> {
            if tls {
                return Box::new(tls_client(addr, s.roots.clone()));
            }
            let c = TcpStream::connect(addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            Box::new(c)
        })
        .collect();
    // The process `pid` answers every connection: how many on each worker.
    let mut ask = |pid: u32| {
        let mut on = BTreeMap::<usize, usize>::new();
        for c in &mut clients {
            c.write_all(b"GET /worker HTTP/1.1\r\nhost: localhost\r\n\r\n")
                .unwrap();
            let body = read_response(c).unwrap();
            let (by, worker) = body.split_once(" worker ").unwrap();
            assert_eq!(pid_of(by), pid);
            *on.entry(worker.parse().unwrap()).or_default() += 1;
        }
        on
    };
    ask(old.0.id());
    for workers in [4, 4, 2, 6, 1, 3] {
        let new = Generation(start_child_with(&s, tls, workers));
        old.stop();
        let on = ask(new.0.id());
        let most = CONNECTIONS.div_ceil(workers) * 3 / 2;
        assert!(
            on.len() == workers && on.values().all(|&n| n <= most),
            "{CONNECTIONS} connections on {workers} workers, at most {most} on each: {on:?}"
        );
        old = new;
    }
    old.stop();
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[test]
fn handed_connections_spread_over_the_new_process_workers() {
    handed_connections_spread("spread", false);
}

#[test]
fn handed_tls_connections_spread_over_the_new_process_workers() {
    handed_connections_spread("spread-tls", true);
}

/// Taking connections over uses up no more of `max_connections` than they
/// are: the new process has room for as many others.
#[test]
fn a_hand_over_leaves_room_up_to_the_limit() {
    let s = setup("room");
    let addr = s.listener.local_addr().unwrap();
    let connect = || {
        let c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        c
    };
    let ask = |c: &mut TcpStream| {
        c.write_all(GET).unwrap();
        pid_of(&read_response(c).unwrap())
    };
    let old = Generation(start_child(&s, false));
    let mut kept = connect();
    assert_eq!(ask(&mut kept), old.0.id());
    let new = Generation(start_child_for(
        &s,
        false,
        1,
        Some(("GIONG_HANDOFF_TEST_MAX", "3")),
    ));
    old.stop();
    // Were a place gone, the idle one would be closed to make room.
    let mut others = [connect(), connect()];
    for c in others.iter_mut().chain([&mut kept]) {
        assert_eq!(ask(c), new.0.id());
    }
    new.stop();
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// Each worker of the new process serves in a budget of its own: a connection
/// that was handed over is in the budget of the worker that has it, whichever
/// received it. They were in none until they parked for the first time.
#[test]
fn a_connection_dealt_to_a_worker_is_served_in_its_budget() {
    const WORKERS: usize = 3;
    let s = setup("budgets");
    let addr = s.listener.local_addr().unwrap();
    let old = Generation(start_child(&s, false));
    let mut clients: Vec<_> = (0..4 * WORKERS)
        .map(|_| {
            let mut c = TcpStream::connect(addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            c.write_all(GET).unwrap();
            assert_eq!(pid_of(&read_response(&mut c).unwrap()), old.0.id());
            c
        })
        .collect();
    let set = Some(("GIONG_HANDOFF_TEST_BUDGETS", "1"));
    let new = Generation(start_child_for(&s, false, WORKERS, set));
    old.stop();
    for c in &mut clients {
        c.write_all(b"GET /budget HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .unwrap();
        let body = read_response(c).unwrap();
        let (worker, budget) = body.split_once(' ').unwrap();
        let worker = worker.parse().unwrap();
        assert_eq!(budget, budget_of(worker), "on worker {worker}");
    }
    new.stop();
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// Each worker of the new process serves under a capability grant of its own,
/// and has a relative hand-over path, which a grant makes absolute: the
/// connections are dealt round all the same, and each is served under the
/// grant of the worker that has it, whichever received it.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_connection_dealt_to_a_worker_is_served_under_its_grant() {
    const WORKERS: usize = 3;
    let s = setup("grants");
    let addr = s.listener.local_addr().unwrap();
    let old = Generation(start_child(&s, false));
    let mut clients: Vec<_> = (0..4 * WORKERS)
        .map(|_| {
            let mut c = TcpStream::connect(addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            c.write_all(GET).unwrap();
            assert_eq!(pid_of(&read_response(&mut c).unwrap()), old.0.id());
            c
        })
        .collect();
    let set = Some(("GIONG_HANDOFF_TEST_GRANTS", "1"));
    let new = Generation(start_child_for(&s, false, WORKERS, set));
    old.stop();
    let mut on = BTreeMap::<usize, usize>::new();
    for c in &mut clients {
        c.write_all(b"GET /grant HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .unwrap();
        let body = read_response(c).unwrap();
        let (worker, grant) = body.split_once(' ').unwrap();
        let worker = worker.parse().unwrap();
        assert_eq!(grant, grant_of(worker), "on worker {worker}");
        *on.entry(worker).or_default() += 1;
    }
    assert_eq!(on.len(), WORKERS, "connections on each worker: {on:?}");
    new.stop();
    let _ = std::fs::remove_dir_all(&s.dir);
}
