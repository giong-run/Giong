//! Choosing the I/O driver: `Builder::driver`, `GIONG_DRIVER`, and what a
//! worker reports with `giong::driver_kind`.

use std::cell::Cell;
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use giong::error::{self, Code};
use giong::net::{TcpListener, TcpStream, UdpSocket};
#[cfg(unix)]
use giong::net::{UnixListener, UnixStream};
use giong::{ChosenBy, DriverKind, IoUringFeature};

/// The driver of this platform that is not io_uring: epoll on Linux,
/// kqueue on macOS, the completion port on Windows.
#[cfg(target_os = "linux")]
const READINESS: DriverKind = DriverKind::Epoll;
#[cfg(target_os = "macos")]
const READINESS: DriverKind = DriverKind::Kqueue;
#[cfg(windows)]
const READINESS: DriverKind = DriverKind::Iocp;

/// `true` if io_uring works here (it is blocked, for instance, under
/// `scripts/no-io-uring.py` or in a container). Where CI says it must work
/// (`GIONG_TEST_EXPECT_DRIVER=io_uring`), not working is a failure instead
/// of a reason to test epoll only.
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

/// A read that was given up takes nothing that arrives after it. The
/// io_uring driver has two cases. A read the kernel has not seen yet (the
/// future is dropped in the turn it was first polled in) must never reach
/// it: queued with a cancel behind it, it would first take what is in the
/// socket by then. A read the kernel has is cancelled there, and where the
/// kernel runs a receive as soon as its data is there (a ring without
/// deferred task work: Linux 6.0) that cancel cannot wait for the worker's
/// next visit to the kernel. The peer here sends in the very turn the read
/// is dropped in, and for the first case also right before the drop.
#[cfg(unix)]
#[test]
fn a_read_given_up_takes_nothing_that_comes_after_it_on_every_driver() {
    use std::future::Future;
    use std::io::Write;
    use std::task::Poll;

    /// Polls `read` once, lets the kernel have it if `seen`, lets the peer
    /// send `before` the drop if asked to, and drops it.
    async fn give_up<T>(
        read: impl Future<Output = T>,
        seen: bool,
        before: bool,
        mut send: impl FnMut(),
        what: &str,
    ) {
        let mut read = Box::pin(read);
        let waits = std::future::poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx).is_pending()));
        assert!(waits.await, "{what}: nothing was sent yet");
        if seen {
            giong::time::sleep(Duration::from_millis(1)).await;
        }
        if before {
            send();
        }
        drop(read);
        if !before {
            send();
        }
    }

    let mut kinds = vec![READINESS];
    if io_uring_available() {
        kinds.push(DriverKind::IoUring);
    }
    for kind in kinds {
        giong::Builder::new()
            .driver(kind)
            .block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let mut peer =
                    std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                peer.set_nodelay(true).unwrap();
                let stream = listener.accept().await.unwrap();
                let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
                let to = socket.local_addr().unwrap();
                let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let long = Duration::from_secs(5);
                // (the kernel has the read, the peer sends before the drop,
                // a deadline around it: with io_uring's linked deadlines the
                // read is then two SQEs)
                let cases = [
                    (false, false, false),
                    (false, true, false),
                    (true, false, false),
                    (false, false, true),
                    (false, true, true),
                    (true, false, true),
                ];
                for round in 0..48u8 {
                    let (seen, before, scoped) = cases[usize::from(round) % cases.len()];
                    let what = format!("{kind}: round {round}");
                    let rounds = async {
                        let read = stream.read(Vec::with_capacity(64));
                        let send = || peer.write_all(&[round]).unwrap();
                        give_up(read, seen, before, send, &what).await;
                        let read = stream.read(Vec::with_capacity(64));
                        let (res, buf) =
                            giong::time::timeout(long, read).await.unwrap_or_else(|_| {
                                panic!("{what}: the read given up took the stream's byte")
                            });
                        assert_eq!((res.unwrap(), &buf[..]), (1, &[round][..]), "{what}");

                        let read = socket.read_from(Vec::with_capacity(64));
                        let send = || {
                            sender.send_to(&[round], to).unwrap();
                        };
                        give_up(read, seen, before, send, &what).await;
                        let read = socket.read_from(Vec::with_capacity(64));
                        let (res, buf) =
                            giong::time::timeout(long, read).await.unwrap_or_else(|_| {
                                panic!("{what}: the read given up took the datagram")
                            });
                        assert_eq!((res.unwrap().0, &buf[..]), (1, &[round][..]), "{what}");
                    };
                    if scoped {
                        let at = std::time::Instant::now() + Duration::from_secs(60);
                        giong::task::Scope::<giong::task::Cancelled>::typed(Some(at))
                            .run(async {
                                rounds.await;
                                Ok(())
                            })
                            .await
                            .unwrap();
                    } else {
                        rounds.await;
                    }
                }
            })
            .unwrap();
    }
}

#[test]
fn a_named_driver_is_the_one_every_worker_gets() {
    let mut kinds = vec![READINESS];
    if io_uring_available() {
        kinds.push(DriverKind::IoUring);
    }
    for kind in kinds {
        giong::Builder::new()
            .workers(2)
            .driver(kind)
            .build()
            .unwrap()
            .run(move |_| async move {
                assert_eq!(giong::driver_kind(), kind);
            })
            .unwrap();
        let got = giong::Builder::new()
            .driver(kind)
            .block_on(async { giong::driver_kind() })
            .unwrap();
        assert_eq!(got, kind);
    }
}

#[test]
fn driver_names_are_what_giong_driver_accepts() {
    assert_eq!(DriverKind::IoUring.name(), "io_uring");
    assert_eq!(DriverKind::Epoll.to_string(), "epoll");
    assert_eq!(DriverKind::Kqueue.to_string(), "kqueue");
    assert_eq!(DriverKind::Iocp.to_string(), "iocp");
}

const CHILD: &str = "GIONG_TEST_DRIVER_CHILD";

// Children run with `--quiet`: on a machine with one CPU libtest runs tests
// one at a time and writes `test <name> ... ` before the test's own output,
// on the same line, so the lines the parent looks for would not start the
// line.

/// Runs test `name` again in a child process with `GIONG_DRIVER` set, so
/// that the variable does not leak into the tests running alongside.
fn child_with_env(name: &str, value: &str) -> String {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--quiet"])
        .env(CHILD, "1")
        .env("GIONG_DRIVER", value)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

#[test]
fn giong_driver_chooses_when_the_builder_does_not() {
    if std::env::var_os(CHILD).is_some() {
        let got = giong::Builder::new()
            .block_on(async { giong::driver_kind() })
            .unwrap();
        println!("got: {got}");
        // A driver named in code wins over the variable.
        let named = giong::Builder::new()
            .driver(READINESS)
            .block_on(async { giong::driver_kind() })
            .unwrap();
        println!("named: {named}");
        return;
    }
    let r = READINESS.name();
    let out = child_with_env("giong_driver_chooses_when_the_builder_does_not", r);
    assert!(out.contains(&format!("got: {r}")), "{out}");
    assert!(out.contains(&format!("named: {r}")), "{out}");
    if io_uring_available() {
        let out = child_with_env("giong_driver_chooses_when_the_builder_does_not", "io_uring");
        assert!(out.contains("got: io_uring"), "{out}");
        assert!(out.contains(&format!("named: {r}")), "{out}");
    }
}

#[test]
fn an_unknown_giong_driver_is_an_error() {
    if std::env::var_os(CHILD).is_some() {
        let err = giong::Builder::new()
            .build()
            .err()
            .expect("build must fail");
        println!("build: {err}");
        println!("code: {:?}", error::code(&err));
        let err = giong::Builder::new().block_on(async {}).unwrap_err();
        println!("block_on: {err}");
        return;
    }
    let out = child_with_env("an_unknown_giong_driver_is_an_error", "devpoll");
    assert!(out.contains("code: Some(InvalidConfig)"), "{out}");
    for call in ["build", "block_on"] {
        let line = out
            .lines()
            .find(|l| l.starts_with(&format!("{call}: ")))
            .unwrap_or_else(|| panic!("no {call} line in {out}"));
        assert!(line.contains("GIONG-E0004"), "{line}");
        assert!(line.contains("\"devpoll\""), "{line}");
        assert!(line.contains("io_uring or epoll"), "{line}");
        assert!(line.contains("iocp"), "{line}");
    }
    let _ = Code::InvalidConfig;
}

/// A driver this system does not have is refused by `build`, before any
/// worker starts: io_uring with `GIONG-E0001` (not available), the others
/// with `GIONG-E0004` (a wrong setting). Named through `GIONG_DRIVER`, the
/// same.
#[test]
#[cfg_attr(giong_libkqueue, ignore = "the libkqueue build has every driver")]
fn a_driver_this_system_does_not_have_is_refused_by_build() {
    #[cfg(target_os = "linux")]
    let missing = [
        (DriverKind::Kqueue, Code::InvalidConfig, "kqueue"),
        (DriverKind::Iocp, Code::InvalidConfig, "iocp"),
    ];
    #[cfg(target_os = "macos")]
    let missing = [
        (DriverKind::IoUring, Code::IoUringUnavailable, "io_uring"),
        (DriverKind::Epoll, Code::InvalidConfig, "epoll"),
        (DriverKind::Iocp, Code::InvalidConfig, "iocp"),
    ];
    #[cfg(windows)]
    let missing = [
        (DriverKind::IoUring, Code::IoUringUnavailable, "io_uring"),
        (DriverKind::Epoll, Code::InvalidConfig, "epoll"),
        (DriverKind::Kqueue, Code::InvalidConfig, "kqueue"),
    ];
    if std::env::var_os(CHILD).is_some() {
        let err = giong::Builder::new()
            .build()
            .err()
            .expect("build must fail");
        println!("code: {:?}", error::code(&err));
        return;
    }
    for (kind, code, name) in missing {
        let err = giong::Builder::new()
            .driver(kind)
            .build()
            .err()
            .expect("build must fail");
        assert_eq!(error::code(&err), Some(code), "{err}");
        assert!(err.to_string().contains("does not exist"), "{err}");
        let out = child_with_env(
            "a_driver_this_system_does_not_have_is_refused_by_build",
            name,
        );
        assert!(out.contains(&format!("code: Some({code:?})")), "{out}");
    }
}

/// I/O that always finishes at once (on epoll, a UDP send never waits)
/// must still let the other tasks on the worker run.
#[test]
fn a_task_whose_io_never_waits_still_lets_others_run() {
    for kind in [READINESS, DriverKind::IoUring] {
        if kind == DriverKind::IoUring && !io_uring_available() {
            continue;
        }
        giong::Builder::new()
            .driver(kind)
            .block_on(async {
                let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
                let addr = sink.local_addr().unwrap();
                let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
                let ticks = Rc::new(Cell::new(0u32));
                let counter = {
                    let ticks = ticks.clone();
                    giong::spawn(async move {
                        loop {
                            ticks.set(ticks.get() + 1);
                            giong::yield_now().await;
                        }
                    })
                };
                // Let the counter start.
                giong::time::sleep(Duration::from_millis(1)).await;
                let before = ticks.get();
                for _ in 0..2_000 {
                    let (res, _) = sender.send_to(&b"x"[..], addr).await;
                    res.unwrap();
                }
                let ran = ticks.get() - before;
                counter.abort();
                assert!(
                    ran >= 10,
                    "{kind}: the counter ran {ran} times during 2000 sends"
                );
                drop(sink);
            })
            .unwrap();
    }
}

/// CI says which driver giong must choose by itself on each machine
/// (`GIONG_TEST_EXPECT_DRIVER`): `epoll` inside Docker's default seccomp
/// profile and on 5.15, `io_uring` everywhere else, including kernels with
/// bugs giong works around. A job meant to test io_uring then fails loudly
/// instead of quietly testing epoll. The choice is made in a child process
/// without `GIONG_DRIVER`, which the epoll rounds of `scripts/check.sh` set.
#[test]
fn the_default_driver_is_the_expected_one() {
    if std::env::var_os(CHILD).is_some() {
        let choice = giong::Builder::new()
            .block_on(async { giong::driver_choice() })
            .unwrap();
        println!("kind: {}", choice.kind);
        println!("choice: {choice}");
        return;
    }
    let Ok(expected) = std::env::var("GIONG_TEST_EXPECT_DRIVER") else {
        return;
    };
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "the_default_driver_is_the_expected_one",
            "--nocapture",
            "--quiet",
        ])
        .env(CHILD, "1")
        .env_remove("GIONG_DRIVER")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        stdout.contains(&format!("kind: {expected}\n")),
        "expected giong to choose {expected} by itself, but: {stdout}"
    );
}

/// `driver_choice` says who chose the driver, and with nothing named, that
/// giong chose io_uring where it works.
#[test]
fn driver_choice_says_who_chose() {
    if std::env::var_os(CHILD).is_some() {
        let choice = giong::Builder::new()
            .block_on(async { giong::driver_choice() })
            .unwrap();
        println!("chosen by: {:?}", choice.chosen_by);
        println!("kind: {}", choice.kind);
        return;
    }
    let named = giong::Builder::new()
        .driver(READINESS)
        .block_on(async { giong::driver_choice() })
        .unwrap();
    assert_eq!(named.kind, READINESS);
    assert_eq!(named.chosen_by, ChosenBy::Builder);
    assert_eq!(named.io_uring_error, None);
    let r = READINESS.name();
    assert_eq!(named.to_string(), format!("{r} (named by Builder::driver)"));

    let out = child_with_env("driver_choice_says_who_chose", r);
    assert!(out.contains("chosen by: Environment"), "{out}");
    assert!(out.contains(&format!("kind: {r}")), "{out}");

    if io_uring_available() && std::env::var_os("GIONG_DRIVER").is_none() {
        let rt = giong::Builder::new().workers(2).build().unwrap();
        let handle = rt.handle();
        assert_eq!(handle.driver_choice(0), None, "not started yet");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        rt.run(move |w| {
            let sink = sink.clone();
            async move { sink.lock().unwrap().push((w, giong::driver_choice())) }
        })
        .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        for (w, auto) in seen.iter() {
            assert_eq!(auto.kind, DriverKind::IoUring);
            assert_eq!(auto.chosen_by, ChosenBy::Automatic);
            assert_eq!(auto.io_uring_error, None);
            assert_eq!(auto.io_uring_error_code, None);
            // Kept after the runtime has stopped.
            assert_eq!(handle.driver_choice(*w).as_ref(), Some(auto));
            let line = auto.to_string();
            assert!(
                line.starts_with("io_uring (chosen automatically)"),
                "{line}"
            );
            for k in &auto.kernel_workarounds {
                assert!(line.contains(k.description()), "{line}");
            }
        }
    }
}

/// Sends `ping` over `stream` and reads the echo; `true` if that took less
/// than `limit`. A lost wake-up does not show as a hang here: the timeout's
/// own timer wakes the task, which then finds the echo waiting. Hence the
/// clock.
async fn echo_within<S: Echo>(stream: S, limit: Duration) -> bool {
    let start = std::time::Instant::now();
    let echoed = giong::time::timeout(2 * limit, stream.ping())
        .await
        .is_ok_and(|r| r.is_ok_and(|b| b == b"ping"));
    echoed && start.elapsed() < limit
}

trait Echo {
    async fn ping(self) -> std::io::Result<Vec<u8>>;
}

impl Echo for TcpStream {
    async fn ping(self) -> std::io::Result<Vec<u8>> {
        let (r, _) = self.write_all(b"ping".to_vec()).await;
        r?;
        let (r, buf) = self.read(vec![0u8; 16]).await;
        Ok(buf[..r?].to_vec())
    }
}

#[cfg(unix)]
impl Echo for UnixStream {
    async fn ping(self) -> std::io::Result<Vec<u8>> {
        let (r, _) = self.write_all(b"ping".to_vec()).await;
        r?;
        let (r, buf) = self.read(vec![0u8; 16]).await;
        Ok(buf[..r?].to_vec())
    }
}

#[test]
fn a_failed_connect_does_not_stall_the_next_socket() {
    // A connect that fails gives its descriptor number back, and the next
    // socket usually gets the same number. The epoll driver once kept the
    // old registration on record, so the new socket was never woken.
    let mut kinds = vec![READINESS];
    if io_uring_available() {
        kinds.push(DriverKind::IoUring);
    }
    let dir = std::env::temp_dir().join(format!("giong-failed-connect-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for kind in kinds {
        #[cfg(unix)]
        let dir = dir.clone();
        giong::Builder::new()
            .driver(kind)
            .block_on(async move {
                let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
                let tcp_addr = tcp.local_addr().unwrap();
                giong::spawn(async move {
                    loop {
                        let s = tcp.accept().await.unwrap();
                        giong::spawn(async move {
                            let (r, buf) = s.read(vec![0u8; 16]).await;
                            let n = r.unwrap();
                            let _ = s.write_all(buf[..n].to_vec()).await;
                        });
                    }
                });
                #[cfg(unix)]
                let path = dir.join(format!("{kind}.sock"));
                #[cfg(unix)]
                {
                    let unix = UnixListener::bind(&path).unwrap();
                    giong::spawn(async move {
                        loop {
                            let s = unix.accept().await.unwrap();
                            giong::spawn(async move {
                                let (r, buf) = s.read(vec![0u8; 16]).await;
                                let n = r.unwrap();
                                let _ = s.write_all(buf[..n].to_vec()).await;
                            });
                        }
                    });
                }
                // A port nobody listens on, kept bound (without listening) for
                // the whole test. A port that was bound and closed again could
                // be taken by another test meanwhile, or become the source port
                // of the connect itself, and the connect would then succeed.
                let reserved =
                    socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)
                        .unwrap();
                reserved
                    .bind(
                        &"127.0.0.1:0"
                            .parse::<std::net::SocketAddr>()
                            .unwrap()
                            .into(),
                    )
                    .unwrap();
                let refused = reserved.local_addr().unwrap().as_socket().unwrap();
                #[cfg(unix)]
                let missing = dir.join("missing.sock");
                // Generous: a working echo takes microseconds.
                let limit = Duration::from_secs(2);
                for _ in 0..3 {
                    assert!(TcpStream::connect(refused).await.is_err());
                    let s = TcpStream::connect(tcp_addr).await.unwrap();
                    assert!(
                        echo_within(s, limit).await,
                        "{kind}: TCP after a refused connect"
                    );
                    #[cfg(unix)]
                    {
                        assert!(UnixStream::connect(&missing).await.is_err());
                        let s = UnixStream::connect(&path).await.unwrap();
                        assert!(
                            echo_within(s, limit).await,
                            "{kind}: Unix after a failed connect"
                        );
                    }
                }
            })
            .unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `(major, minor)` of the running kernel.
#[cfg(target_os = "linux")]
fn kernel_version() -> (u32, u32) {
    // SAFETY: `utsname` is plain data; `uname` fills it.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::uname(&mut u) }, 0);
    // SAFETY: `release` is NUL-terminated.
    let release = unsafe { std::ffi::CStr::from_ptr(u.release.as_ptr()) }.to_string_lossy();
    let mut parts = release.split(|c: char| !c.is_ascii_digit());
    let major = parts.next().unwrap().parse().unwrap();
    let minor = parts.next().unwrap().parse().unwrap();
    (major, minor)
}

/// The io_uring features a worker reports are those the kernel has, less
/// the ones `GIONG_IO_URING_OFF` turns off; `scripts/kernels.sh` says which
/// to expect of the kernels it boots (`GIONG_TEST_EXPECT_IO_URING_FEATURES`).
#[test]
fn io_uring_features_are_the_ones_the_kernel_has() {
    let features = || {
        giong::Builder::new()
            .driver(DriverKind::IoUring)
            .block_on(async { giong::driver_choice() })
            .unwrap()
    };
    if std::env::var_os(CHILD).is_some() {
        println!("features: {:?}", features().io_uring_features);
        return;
    }
    let epoll = giong::Builder::new()
        .driver(READINESS)
        .block_on(async { giong::driver_choice() })
        .unwrap();
    assert!(epoll.io_uring_features.is_empty());
    if !io_uring_available() {
        return;
    }
    let names =
        |list: &[IoUringFeature]| -> Vec<&'static str> { list.iter().map(|f| f.name()).collect() };
    let choice = features();
    let got = names(&choice.io_uring_features);
    for f in &choice.io_uring_features {
        assert!(choice.to_string().contains(f.name()), "{choice}");
    }
    if std::env::var_os("GIONG_IO_URING_OFF").is_none() {
        if let Ok(expected) = std::env::var("GIONG_TEST_EXPECT_IO_URING_FEATURES") {
            assert_eq!(got.join(","), expected);
        }
        #[cfg(target_os = "linux")]
        if kernel_version() >= (6, 12) {
            assert!(got.contains(&"packed-buffers"), "{got:?}");
        }
        #[cfg(target_os = "linux")]
        if kernel_version() >= (5, 18) {
            assert!(got.contains(&"registered-ring"), "{got:?}");
        }
        #[cfg(target_os = "linux")]
        if kernel_version() >= (6, 2) {
            assert!(got.contains(&"zero-copy-send"), "{got:?}");
        }
        // Not on Linux 6.1, which runs a fired linked timeout after a later
        // wake-up with deferred task work (the driver probes for it); 6.8
        // and later keep the order. Kernels in between are not tested here.
        #[cfg(target_os = "linux")]
        if kernel_version() >= (6, 8) || kernel_version() < (6, 1) {
            assert!(got.contains(&"linked-deadlines"), "{got:?}");
        }
        #[cfg(target_os = "linux")]
        if kernel_version() >= (6, 1) && kernel_version() < (6, 2) {
            assert!(!got.contains(&"linked-deadlines"), "{got:?}");
        }
    }

    // Turned off, one by one and all at once. Each child sets its own
    // GIONG_IO_URING_OFF, so this compares against the full set only when this
    // run has nothing turned off itself.
    if std::env::var_os("GIONG_IO_URING_OFF").is_some() {
        return;
    }
    for off in IoUringFeature::ALL.iter().map(|f| f.name()).chain(["all"]) {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "io_uring_features_are_the_ones_the_kernel_has",
                "--nocapture",
                "--quiet",
            ])
            .env(CHILD, "1")
            .env("GIONG_IO_URING_OFF", off)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{stdout}");
        let line = stdout
            .lines()
            .find(|l| l.starts_with("features: "))
            .unwrap();
        for f in IoUringFeature::ALL {
            let shown = line.contains(&format!("{f:?}"));
            // Receive bundles take packed buffers: turning those off turns
            // bundles off too (on where GIONG_IO_URING_ON asks for them).
            let needs_off = off == "packed-buffers" && *f == IoUringFeature::RecvBundles;
            if off == "all" || off == f.name() || needs_off {
                assert!(!shown, "{off}: {line}");
            } else {
                assert_eq!(shown, got.contains(&f.name()), "{off}: {line}");
            }
        }
    }
}

/// The epoll driver skips a TCP stream's receive while its last one showed
/// the socket empty (#291). A receive stops short at urgent data's mark
/// with data behind it, and no new event comes for that data: the stream
/// must still get it.
#[cfg(target_os = "linux")]
#[test]
fn data_behind_urgent_data_arrives_on_every_driver() {
    use std::io::Write;
    use std::os::fd::AsRawFd;

    let mut kinds = vec![READINESS];
    if io_uring_available() {
        kinds.push(DriverKind::IoUring);
    }
    for kind in kinds {
        giong::Builder::new()
            .driver(kind)
            .block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let peer = std::thread::spawn(move || {
                    let mut s = std::net::TcpStream::connect(addr).unwrap();
                    s.set_nodelay(true).unwrap();
                    s.write_all(b"0").unwrap();
                    std::thread::sleep(Duration::from_millis(200));
                    s.write_all(b"12345").unwrap();
                    // SAFETY: a valid socket and a 1-byte buffer.
                    let sent = unsafe {
                        libc::send(s.as_raw_fd(), b"X".as_ptr().cast(), 1, libc::MSG_OOB)
                    };
                    assert_eq!(sent, 1);
                    s.write_all(b"67890").unwrap();
                    // Nothing more until the reader has it all.
                    std::thread::sleep(Duration::from_secs(10));
                });
                let stream = listener.accept().await.unwrap();
                // The first receive registers the socket and leaves it empty.
                assert_eq!(&stream.recv().await.unwrap()[..], b"0");
                // Then everything arrives before the next receive, so that
                // it stops at the mark.
                giong::time::sleep(Duration::from_millis(400)).await;
                let mut got = Vec::new();
                let read_all = async {
                    while got.len() < 10 {
                        let buf = stream.recv().await.unwrap();
                        assert!(!buf.is_empty(), "end of stream after {got:?}");
                        got.extend_from_slice(&buf);
                    }
                };
                giong::time::timeout(Duration::from_secs(5), read_all)
                    .await
                    .unwrap_or_else(|_| panic!("{kind}: stuck after {got:?}"));
                assert_eq!(got, b"1234567890", "{kind}");
                drop(peer);
            })
            .unwrap();
    }
}

/// As above, for the end of the stream: the receive that takes the last
/// data comes back short without reporting the end, and the end was
/// already reported with that data, so no event comes for it again.
#[cfg(target_os = "linux")]
#[test]
fn the_end_of_a_stream_behind_its_last_data_arrives_on_every_driver() {
    use std::io::Write;

    let mut kinds = vec![READINESS];
    if io_uring_available() {
        kinds.push(DriverKind::IoUring);
    }
    for kind in kinds {
        giong::Builder::new()
            .driver(kind)
            .block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let peer = std::thread::spawn(move || {
                    let mut s = std::net::TcpStream::connect(addr).unwrap();
                    s.write_all(b"0").unwrap();
                    std::thread::sleep(Duration::from_millis(200));
                    s.write_all(b"last").unwrap();
                    s.shutdown(std::net::Shutdown::Write).unwrap();
                    std::thread::sleep(Duration::from_secs(10));
                });
                let stream = listener.accept().await.unwrap();
                assert_eq!(&stream.recv().await.unwrap()[..], b"0");
                // The last data and the end arrive before the next receive.
                giong::time::sleep(Duration::from_millis(400)).await;
                let mut got = Vec::new();
                let read_all = async {
                    loop {
                        let buf = stream.recv().await.unwrap();
                        if buf.is_empty() {
                            return;
                        }
                        got.extend_from_slice(&buf);
                    }
                };
                giong::time::timeout(Duration::from_secs(5), read_all)
                    .await
                    .unwrap_or_else(|_| panic!("{kind}: no end after {got:?}"));
                assert_eq!(got, b"last", "{kind}");
                drop(peer);
            })
            .unwrap();
    }
}

/// The same two for a stream that reads into its own buffer (`read`),
/// which the epoll driver skips in the same way: data behind urgent data,
/// then the end of the stream behind the last data, each with no event of
/// its own.
#[cfg(target_os = "linux")]
#[test]
fn what_a_short_read_into_the_callers_buffer_leaves_behind_arrives_on_every_driver() {
    use std::io::Write;
    use std::os::fd::AsRawFd;

    let mut kinds = vec![READINESS];
    if io_uring_available() {
        kinds.push(DriverKind::IoUring);
    }
    for kind in kinds {
        giong::Builder::new()
            .driver(kind)
            .block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let peer = std::thread::spawn(move || {
                    let mut s = std::net::TcpStream::connect(addr).unwrap();
                    s.set_nodelay(true).unwrap();
                    s.write_all(b"0").unwrap();
                    std::thread::sleep(Duration::from_millis(200));
                    s.write_all(b"12345").unwrap();
                    // SAFETY: a valid socket and a 1-byte buffer.
                    let sent = unsafe {
                        libc::send(s.as_raw_fd(), b"X".as_ptr().cast(), 1, libc::MSG_OOB)
                    };
                    assert_eq!(sent, 1);
                    s.write_all(b"67890").unwrap();
                    s.shutdown(std::net::Shutdown::Write).unwrap();
                    // Nothing more until the reader has it all.
                    std::thread::sleep(Duration::from_secs(10));
                });
                let stream = listener.accept().await.unwrap();
                // The first read registers the socket and leaves it empty.
                let (res, buf) = stream.read(Vec::with_capacity(64)).await;
                assert_eq!((res.unwrap(), &buf[..]), (1, &b"0"[..]));
                // Then everything arrives before the next read, so that it
                // stops at the mark, and the one after it at the end.
                giong::time::sleep(Duration::from_millis(400)).await;
                let mut got = Vec::new();
                let read_all = async {
                    loop {
                        let (res, buf) = stream.read(Vec::with_capacity(64)).await;
                        if res.unwrap() == 0 {
                            return;
                        }
                        got.extend_from_slice(&buf);
                    }
                };
                giong::time::timeout(Duration::from_secs(5), read_all)
                    .await
                    .unwrap_or_else(|_| panic!("{kind}: no end after {got:?}"));
                assert_eq!(got, b"1234567890", "{kind}");
                drop(peer);
            })
            .unwrap();
    }
}

/// A read that came back short left the socket empty, and the epoll driver
/// makes the next one only when the poller reports the socket readable:
/// what comes later is still read, whether it is data or the end of the
/// stream, and whether or not a read was already waiting for it.
#[cfg(target_os = "linux")]
#[test]
fn a_read_after_a_short_read_gets_what_comes_later_on_every_driver() {
    use std::io::Write;

    let mut kinds = vec![READINESS];
    if io_uring_available() {
        kinds.push(DriverKind::IoUring);
    }
    for kind in kinds {
        giong::Builder::new()
            .driver(kind)
            .block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let mut peer = std::net::TcpStream::connect(addr).unwrap();
                peer.set_nodelay(true).unwrap();
                let stream = listener.accept().await.unwrap();
                let read = || async {
                    let read = stream.read(Vec::with_capacity(64));
                    let (res, buf) = giong::time::timeout(Duration::from_secs(5), read)
                        .await
                        .unwrap_or_else(|_| panic!("{kind}: a read got nothing"));
                    res.unwrap();
                    buf
                };
                for round in 0..20 {
                    // A read that waits, given up before anything comes.
                    for _ in 0..3 {
                        let read = stream.read(Vec::with_capacity(64));
                        let nothing = giong::time::timeout(Duration::from_millis(1), read).await;
                        assert!(nothing.is_err(), "{kind}: round {round}");
                    }
                    // `read` is not cancel safe: a read given up is cancelled
                    // when the worker next enters the kernel, and until then
                    // an io_uring without deferred task work (Linux before
                    // 6.1) lets it take what arrives. This test is about the
                    // reads that are awaited, so the cancellations go first.
                    giong::time::sleep(Duration::from_millis(1)).await;
                    if round % 2 == 0 {
                        // The message is there before the read begins.
                        peer.write_all(b"here").unwrap();
                        giong::time::sleep(Duration::from_millis(5)).await;
                        assert_eq!(read().await, b"here", "{kind}: round {round}");
                    } else {
                        // The read waits for it.
                        let mut writer = peer.try_clone().unwrap();
                        let late = giong::spawn(async move {
                            giong::time::sleep(Duration::from_millis(5)).await;
                            writer.write_all(b"later").unwrap();
                        });
                        assert_eq!(read().await, b"later", "{kind}: round {round}");
                        late.await.unwrap();
                    }
                }
                // A message larger than the buffer: only the read that
                // takes its last part comes back short.
                peer.write_all(&[7; 200]).unwrap();
                giong::time::sleep(Duration::from_millis(5)).await;
                let mut parts = Vec::new();
                while parts.iter().sum::<usize>() < 200 {
                    parts.push(read().await.len());
                }
                assert_eq!(parts, [64, 64, 64, 8], "{kind}");
                // The last data and the end, with a read in between.
                peer.write_all(b"last").unwrap();
                assert_eq!(read().await, b"last", "{kind}");
                drop(peer);
                assert_eq!(read().await, b"", "{kind}");

                // The stream shuts its own reading side down after a short
                // read: no data comes for that, and the next read ends.
                let mut peer = std::net::TcpStream::connect(addr).unwrap();
                let stream = listener.accept().await.unwrap();
                peer.write_all(b"once").unwrap();
                let (res, buf) = stream.read(Vec::with_capacity(64)).await;
                assert_eq!((res.unwrap(), &buf[..]), (4, &b"once"[..]), "{kind}");
                stream.shutdown(std::net::Shutdown::Read).unwrap();
                let read = stream.read(Vec::with_capacity(64));
                let (res, _) = giong::time::timeout(Duration::from_secs(5), read)
                    .await
                    .unwrap_or_else(|_| panic!("{kind}: no end after the shutdown"));
                assert_eq!(res.unwrap(), 0, "{kind}");
                drop(peer);
            })
            .unwrap();
    }
}

/// What giong-http's write timeout goes by where the system does not say how
/// much a peer took: a write (or `send_file`) that found the socket full and
/// is polled again counts what it could send then, with no event from the
/// poller in between.
#[test]
#[cfg(unix)]
fn a_write_polled_again_counts_what_it_sends_late() {
    use std::future::Future;
    use std::io::{Read, Write};
    use std::pin::pin;
    use std::task::{Context, Wake};
    use std::time::Instant;

    const LEN: usize = 32 << 20;
    /// Only the polls below run the write, not the poller's events.
    struct Deaf;
    impl Wake for Deaf {
        fn wake(self: Arc<Self>) {}
    }

    /// Polls `write` until it has filled the socket, then takes from `peer`,
    /// polling again, until the count moves.
    async fn moves(stream: &TcpStream, peer: &mut std::net::TcpStream, write: impl Future) {
        let mut write = pin!(write);
        let deaf = Arc::new(Deaf).into();
        let mut cx = Context::from_waker(&deaf);
        // Until two polls running sent nothing: the peer's side may still
        // be making room for the first bytes.
        let mut full = 0;
        while full < 2 {
            let before = stream.sent_late();
            assert!(write.as_mut().poll(&mut cx).is_pending());
            full = if stream.sent_late() == before {
                full + 1
            } else {
                0
            };
            giong::time::sleep(Duration::from_millis(20)).await;
        }
        let before = stream.sent_late().expect("a stream that sent");
        let start = Instant::now();
        let mut buf = vec![0; 256 * 1024];
        while stream.sent_late() == Some(before) {
            assert!(start.elapsed() < Duration::from_secs(30), "no count");
            assert!(peer.read(&mut buf).unwrap() > 0);
            giong::yield_now().await; // a new budget
            assert!(write.as_mut().poll(&mut cx).is_pending());
        }
    }

    let path = std::env::temp_dir().join(format!("giong-sent-late-{}", std::process::id()));
    std::fs::File::create(&path)
        .and_then(|mut f| f.write_all(&vec![7; LEN]))
        .unwrap();
    let file = path.clone();
    let run = giong::Builder::new()
        .driver(READINESS)
        .block_on(async move {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let connect = || async {
                let stream = TcpStream::connect(addr).await.unwrap();
                (stream, listener.accept().unwrap().0)
            };
            let (stream, mut peer) = connect().await;
            // Room at once: nothing late.
            stream.write_all(vec![1; 100]).await.0.unwrap();
            assert_eq!(stream.sent_late(), Some(0));
            moves(&stream, &mut peer, stream.write_all(vec![1; LEN])).await;
            let (stream, mut peer) = connect().await;
            moves(
                &stream,
                &mut peer,
                stream.write_all_vectored(vec![vec![1; 10], vec![2; LEN]]),
            )
            .await;
            let (stream, mut peer) = connect().await;
            let file = giong::fs::File::open(&file).await.unwrap();
            moves(&stream, &mut peer, stream.send_file(&file, 0, LEN as u64)).await;
        });
    let _ = std::fs::remove_file(path);
    run.unwrap();
}
