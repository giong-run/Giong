//! Every descriptor giong opens is close-on-exec, so a program the process
//! starts inherits none of them (#373). The test runs itself again in a
//! child process, where no other test runs at the same time: it notes the
//! descriptors the child inherited without close-on-exec (from the test
//! runner, CI or cargo; not giong's business), uses every kind of resource
//! giong opens on both Linux drivers, and checks that no other descriptor
//! without close-on-exec appeared.

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use giong::net::{TcpListener, TcpStream, UdpSocket, UnixDatagram, UnixListener, UnixStream};
use giong::DriverKind;

const CHILD: &str = "GIONG_TEST_CLOEXEC_CHILD";

/// The process's descriptors without close-on-exec, and what each is.
fn inheritable() -> BTreeMap<i32, String> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir("/proc/self/fd").unwrap() {
        let entry = entry.unwrap();
        let fd: i32 = entry.file_name().to_str().unwrap().parse().unwrap();
        // SAFETY: only reads the flags of a descriptor number.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        // The directory being read was closed since, or never had the flag.
        if flags < 0 || flags & libc::FD_CLOEXEC != 0 {
            continue;
        }
        let target = std::fs::read_link(entry.path())
            .map(|t| t.to_string_lossy().into_owned())
            .unwrap_or_else(|e| format!("({e})"));
        found.insert(fd, target);
    }
    found
}

/// Opens one of everything giong opens, on the current worker, and returns
/// what must stay open while the descriptors are checked.
async fn open_everything(dir: &std::path::Path) -> Vec<Box<dyn std::any::Any>> {
    let mut keep: Vec<Box<dyn std::any::Any>> = Vec::new();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(tcp.local_addr().unwrap()).await.unwrap();
    let server = tcp.accept().await.unwrap();
    client.write_all(&b"ping"[..]).await.0.unwrap();
    assert_eq!(&server.recv().await.unwrap()[..], b"ping");
    let balanced = TcpListener::bind_balanced("127.0.0.1:0").unwrap();
    keep.extend([
        Box::new(tcp) as Box<dyn std::any::Any>,
        Box::new(client),
        Box::new(server),
        Box::new(balanced),
    ]);

    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.send_to(&b"x"[..], udp.local_addr().unwrap())
        .await
        .0
        .unwrap();
    let (got, _) = udp.recv_from().await.unwrap();
    assert_eq!(&got[..], b"x");
    keep.push(Box::new(udp));

    let path = dir.join(format!("s{}", keep.len()));
    let unix = UnixListener::bind(&path).unwrap();
    let a = UnixStream::connect(&path).await.unwrap();
    let b = unix.accept().await.unwrap();
    let (c, d) = UnixStream::pair().unwrap();
    let (e, f) = UnixDatagram::pair().unwrap();
    keep.extend([
        Box::new(unix) as Box<dyn std::any::Any>,
        Box::new(a),
        Box::new(b),
        Box::new(c),
        Box::new(d),
        Box::new(e),
        Box::new(f),
    ]);

    let ipc_path = dir.join(format!("ipc{}", keep.len()));
    let ipc_listener = giong::ipc::IpcListener::bind(&ipc_path, 1 << 16).unwrap();
    let accept = giong::spawn(async move { ipc_listener.accept().await.unwrap() });
    let ipc_client = giong::ipc::connect(&ipc_path, 4096).await.unwrap();
    let ipc_server = accept.await.unwrap();
    keep.extend([
        Box::new(ipc_client) as Box<dyn std::any::Any>,
        Box::new(ipc_server),
    ]);

    let (reader, writer) = giong::process::pipe().unwrap();
    keep.extend([Box::new(reader) as Box<dyn std::any::Any>, Box::new(writer)]);
    // Ends when its standard input closes, with the rest.
    let child = giong::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    keep.push(Box::new(child));
    let out = giong::process::Command::new("true").output().await.unwrap();
    assert!(out.status.success());

    let file = dir.join(format!("f{}", keep.len()));
    let created = giong::fs::File::create(&file).await.unwrap();
    let opened = giong::fs::File::open(&file).await.unwrap();
    keep.extend([
        Box::new(created) as Box<dyn std::any::Any>,
        Box::new(opened),
    ]);

    giong::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(giong::spawn_blocking(|| 7).await.unwrap(), 7);
    let names = giong::net::lookup_host("localhost:80").await.unwrap();
    assert!(!names.is_empty());
    keep
}

/// Whether an io_uring runtime starts here: the check is made when a worker
/// starts, not by `build`. Where CI says it must
/// (`GIONG_TEST_EXPECT_DRIVER=io_uring`), not starting is a failure.
fn io_uring_available() -> bool {
    let res = giong::Builder::new()
        .driver(DriverKind::IoUring)
        .block_on(async {});
    if let Err(e) = &res {
        assert_ne!(
            std::env::var("GIONG_TEST_EXPECT_DRIVER").as_deref(),
            Ok("io_uring"),
            "io_uring must work here, but: {e}"
        );
    }
    res.is_ok()
}

/// Sets its flag when dropped.
struct Done(Arc<AtomicBool>);

impl Drop for Done {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[test]
fn giong_opens_nothing_a_started_program_would_inherit() {
    if std::env::var_os(CHILD).is_none() {
        let name = "giong_opens_nothing_a_started_program_would_inherit";
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    let inherited = inheritable();
    // What the child got from the process that started it: the test runner's
    // and CI's business. Printed so that a run shows what they are.
    eprintln!("inherited without close-on-exec: {inherited:?}");
    let dir = std::env::temp_dir().join(format!("giong-cloexec-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let signals = giong::signal::listen(giong::signal::SignalKind::USER2).unwrap();
    for kind in [DriverKind::Epoll, DriverKind::IoUring] {
        if kind == DriverKind::IoUring && !io_uring_available() {
            // io_uring blocked here (a container, seccomp, an old kernel):
            // the epoll half still ran.
            continue;
        }
        let runtime = giong::Builder::new()
            .workers(2)
            .driver(kind)
            .build()
            .unwrap();
        let dir = dir.join(kind.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let inherited = inherited.clone();
        let done = Arc::new(AtomicBool::new(false));
        runtime
            .run(move |worker| {
                let (dir, inherited, done) = (dir.clone(), inherited.clone(), done.clone());
                async move {
                    if worker != 0 {
                        while !done.load(Ordering::Acquire) {
                            giong::time::sleep(Duration::from_millis(1)).await;
                        }
                        return;
                    }
                    // Lets the other worker end even if this one panics.
                    let _done = Done(done);
                    let keep = open_everything(&dir).await;
                    // A task on the other worker: a wake-up across threads.
                    let other = giong::handle().spawn_on(1, || async { 1 + 1 });
                    assert_eq!(other.await.unwrap(), 2);
                    let new: BTreeMap<_, _> = inheritable()
                        .into_iter()
                        .filter(|(fd, _)| !inherited.contains_key(fd))
                        .collect();
                    assert!(
                        new.is_empty(),
                        "{kind}: opened without close-on-exec: {new:?}"
                    );
                    drop(keep);
                }
            })
            .unwrap();
    }
    drop(signals);
    let _ = std::fs::remove_dir_all(&dir);
}
