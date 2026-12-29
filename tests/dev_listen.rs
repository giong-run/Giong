//! `giong dev` hands its listening sockets down (`GIONG_DEV_LISTEN`): every
//! worker's `TcpListener::bind` of such an address shares the one socket, a
//! byte goes to `GIONG_DEV_READY` for each, another when its accept is first
//! asked for, and the socket outlives the process. The test starts a copy of itself with an inherited socket.
//!
//! The hand-off is in debug builds and with the `dev` feature; a release
//! build without it refuses to start under giong dev (the last test).

#![cfg(unix)]
// Without the hand-off only the refusal is tested: the helpers of the rest
// go unused.
#![cfg_attr(
    not(any(debug_assertions, feature = "dev")),
    allow(unused_imports, dead_code)
)]

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::Duration;

use giong::error::{self, Code};

/// Every process this binary starts, and every socket it hands down, is
/// made under this lock. A process is started with posix_spawn, never fork:
/// a forked child runs code before its exec, and under TSan on macOS one
/// such child hung there (a lock TSan held at the fork), holding every
/// descriptor of the parent, so the pipes of the other tests' children
/// never closed and three tests waited 90 minutes. Without a hook before
/// exec, the descriptors to hand down lose close-on-exec in the parent for
/// as long as the spawn takes, and no other spawn may happen meanwhile; on
/// macOS a socket also gets close-on-exec only after it is made.
static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn turn() -> std::sync::MutexGuard<'static, ()> {
    // A test that failed while holding it leaves it poisoned.
    SPAWN.lock().unwrap_or_else(|e| e.into_inner())
}

fn listening_socket() -> (socket2::Socket, SocketAddr) {
    let _turn = turn();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    (socket2::Socket::from(l), addr)
}

fn socket_pair() -> (UnixStream, UnixStream) {
    let _turn = turn();
    UnixStream::pair().unwrap()
}

fn set_cloexec(fd: i32, on: bool) {
    // SAFETY: fcntl(2) on a descriptor this test owns.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        assert!(flags >= 0, "{}", std::io::Error::last_os_error());
        let flags = if on {
            flags | libc::FD_CLOEXEC
        } else {
            flags & !libc::FD_CLOEXEC
        };
        assert!(
            libc::fcntl(fd, libc::F_SETFD, flags) == 0,
            "{}",
            std::io::Error::last_os_error()
        );
    }
}

/// Starts `cmd` with `fds` handed down to it and to no other child.
fn spawn(cmd: &mut Command, fds: &[i32]) -> std::process::Child {
    let _turn = turn();
    for &fd in fds {
        set_cloexec(fd, false);
    }
    let child = cmd.spawn();
    for &fd in fds {
        set_cloexec(fd, true);
    }
    child.unwrap()
}

/// [`spawn`], then what `Command::output` gives.
fn output(cmd: &mut Command, fds: &[i32]) -> std::process::Output {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    spawn(cmd, fds).wait_with_output().unwrap()
}

/// Reads what a build says on its ready socket until it has said `binds`
/// times that it bound and `accepting` times that a listener is asked for
/// connections, which come in any order between the workers; what it said
/// when it ends or stops talking before that.
#[cfg(any(debug_assertions, feature = "dev"))]
fn signs(ours: &mut UnixStream, binds: usize, accepting: usize) -> Result<(), String> {
    let mut got = Vec::new();
    let mut byte = [0u8];
    while got.len() < binds + accepting {
        match ours.read(&mut byte) {
            Ok(0) => {
                return Err(format!(
                    "{:?}, then it ended",
                    String::from_utf8_lossy(&got)
                ))
            }
            Ok(_) => got.push(byte[0]),
            // A read with a timeout ends so when the process is stopped and goes
            // on, whatever its signal handlers.
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("{:?}, then {e}", String::from_utf8_lossy(&got))),
        }
    }
    let count = |sign: u8| got.iter().filter(|b| **b == sign).count();
    if (count(b'\n'), count(b'a')) == (binds, accepting) {
        Ok(())
    } else {
        Err(format!("{:?}", String::from_utf8_lossy(&got)))
    }
}

/// The service: two workers bind the inherited address and answer every
/// connection with their worker number until SIGTERM.
#[test]
fn dev_child() {
    let Ok(addr) = std::env::var("GIONG_DEV_TEST_ADDR") else {
        return;
    };
    giong::Builder::new()
        .workers(2)
        .shutdown_on_signals(true)
        .build()
        .unwrap()
        .run(move |worker| {
            let addr = addr.clone();
            async move {
                eprintln!("dev_child: worker {worker} binds {addr}");
                let l = giong::net::TcpListener::bind(addr.as_str()).unwrap();
                eprintln!("dev_child: worker {worker} bound");
                assert_eq!(l.local_addr().unwrap().to_string(), addr);
                // Dropping a duplicate leaves the shared socket listening.
                drop(giong::net::TcpListener::bind(addr.as_str()).unwrap());
                while let Some(s) = giong::until_shutdown(l.accept()).await {
                    let s = s.unwrap();
                    s.write_all(format!("worker {worker}\n").into_bytes())
                        .await
                        .0
                        .unwrap();
                }
            }
        })
        .unwrap();
}

/// Kills the service if the test fails half way, so no copy is left behind.
struct Service(std::process::Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(any(debug_assertions, feature = "dev"))]
#[test]
fn restarts_share_the_socket_and_refuse_nothing() {
    if std::env::var_os("GIONG_DEV_TEST_ADDR").is_some() {
        return;
    }
    let (sock, addr) = listening_socket();
    // Connections made while one build stops and the next starts, answered
    // by the next one.
    let mut waiting: Vec<TcpStream> = Vec::new();
    for round in 0..3 {
        let (mut ours, theirs) = socket_pair();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "dev_child", "--nocapture", "--test-threads=1"])
            .env("GIONG_DEV_TEST_ADDR", addr.to_string())
            .env("GIONG_DEV_PARENT", std::process::id().to_string())
            .env("GIONG_DEV_LISTEN", format!("{}={addr}", sock.as_raw_fd()))
            .env("GIONG_DEV_READY", theirs.as_raw_fd().to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut service = Service(spawn(&mut cmd, &[sock.as_raw_fd(), theirs.as_raw_fd()]));
        drop(theirs);
        ours.set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        // Two workers, each binding twice and accepting on one of the two.
        if let Err(said) = signs(&mut ours, 4, 2) {
            let status = service.0.try_wait();
            let _ = service.0.kill();
            let mut err = String::new();
            let _ = service.0.stderr.take().unwrap().read_to_string(&mut err);
            panic!(
                "round {round}: the build said {said} instead of 4 binds and 2 listeners \
                 accepting; it had {status:?}; its standard error:\n{err}"
            );
        }
        // Every connection is answered: those that waited between the
        // builds, and new ones.
        let mut conns = std::mem::take(&mut waiting);
        while conns.len() < 20 {
            conns.push(TcpStream::connect(addr).unwrap());
        }
        for (i, mut c) in conns.into_iter().enumerate() {
            c.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            let mut line = String::new();
            c.read_to_string(&mut line)
                .unwrap_or_else(|e| panic!("round {round}, connection {i}: {e}"));
            assert!(
                line == "worker 0\n" || line == "worker 1\n",
                "round {round}, connection {i}: {line:?}"
            );
        }
        // Stop accepting: each worker's listener (the dropped duplicates
        // never accepted) answers that it holds nothing. That it accepts,
        // it said once, however many connections it took.
        ours.write_all(b"s").unwrap();
        let mut done = [0u8; 2];
        ours.read_exact(&mut done)
            .unwrap_or_else(|e| panic!("round {round}: no stop reply ({e})"));
        assert_eq!(&done, b"dd", "round {round}");
        // From now on the old build takes nothing: this one waits for the
        // next build, even while the old one still runs.
        waiting.push(TcpStream::connect(addr).unwrap());
        std::thread::sleep(Duration::from_millis(50));
        if cfg!(giong_tsan) {
            // TSan holds a signal back until the receiving thread calls a
            // function it intercepts, and the workers wait in raw kevent and
            // io_uring_enter, so SIGTERM would not stop the build (the
            // runtime's SIGTERM tests are skipped under TSan for this).
            // What this test is about, the shared socket, holds either way.
            service.0.kill().unwrap();
            service.0.wait().unwrap();
        } else {
            // SAFETY: kill(2) on the child we started and have not reaped.
            assert_eq!(
                unsafe { libc::kill(service.0.id() as i32, libc::SIGTERM) },
                0
            );
            assert!(service.0.wait().unwrap().success(), "round {round}");
        }
        // Between two builds nothing accepts, but the socket kept here
        // listens: the connection waits in its queue instead of being refused.
        waiting.push(TcpStream::connect(addr).unwrap());
    }
}

/// A process whose parent is not the one `GIONG_DEV_PARENT` names (a program
/// the service runs) ignores the variables.
#[test]
fn only_the_process_giong_dev_started_takes_the_sockets() {
    if std::env::var_os("GIONG_DEV_TEST_ADDR").is_some() {
        return;
    }
    let (sock, addr) = listening_socket();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "malformed_child", "--nocapture"])
        .env("GIONG_DEV_MALFORMED", "ignored")
        .env("GIONG_DEV_PARENT", "1")
        .env("GIONG_DEV_LISTEN", format!("{}={addr}", sock.as_raw_fd()));
    let out = output(&mut cmd, &[sock.as_raw_fd()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_malformed_variable_is_a_coded_error() {
    if std::env::var_os("GIONG_DEV_TEST_ADDR").is_some() {
        return;
    }
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "malformed_child", "--nocapture"])
        .env("GIONG_DEV_MALFORMED", "1")
        .env("GIONG_DEV_PARENT", std::process::id().to_string())
        .env("GIONG_DEV_LISTEN", "3=localhost:8080");
    let out = output(&mut cmd, &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn malformed_child() {
    let Ok(mode) = std::env::var("GIONG_DEV_MALFORMED") else {
        return;
    };
    if mode == "ignored" {
        // Not giong dev's child: the variable is not looked at, so the bind
        // is a bind of its own, refused because the parent holds the port.
        let listen = std::env::var("GIONG_DEV_LISTEN").unwrap();
        let addr = listen.split_once('=').unwrap().1;
        let err = giong::net::TcpListener::bind(addr).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse, "{err}");
        return;
    }
    let err = giong::net::TcpListener::bind("127.0.0.1:1").unwrap_err();
    assert_eq!(error::code(&err), Some(Code::InvalidConfig));
    assert!(err.to_string().contains("GIONG_DEV_LISTEN"), "{err}");
    // Port 0 never looks at the variable.
    giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
}

#[cfg(any(debug_assertions, feature = "dev"))]
#[test]
fn an_address_it_does_not_name_binds_as_usual() {
    if std::env::var_os("GIONG_DEV_TEST_ADDR").is_some() {
        return;
    }
    let (sock, addr) = listening_socket();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "other_child", "--nocapture"])
        .env("GIONG_DEV_OTHER", "1")
        .env("GIONG_DEV_PARENT", std::process::id().to_string())
        .env("GIONG_DEV_LISTEN", format!("{}={addr}", sock.as_raw_fd()));
    let out = output(&mut cmd, &[sock.as_raw_fd()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn other_child() {
    if std::env::var_os("GIONG_DEV_OTHER").is_none() {
        return;
    }
    giong::block_on(async {
        let l = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        // A fixed port the variable does not name: a socket of its own.
        let l = giong::net::TcpListener::bind(format!("127.0.0.1:{port}").as_str()).unwrap();
        drop(l);
    });
}

/// A build without the hand-off, started by giong dev: the bind of a fixed
/// port is refused with a coded error that names the cause and the fix.
#[cfg(not(any(debug_assertions, feature = "dev")))]
#[test]
fn a_build_without_the_hand_off_refuses_to_run_under_giong_dev() {
    if std::env::var_os("GIONG_DEV_TEST_ADDR").is_some() {
        return;
    }
    let (sock, addr) = listening_socket();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "release_child", "--nocapture"])
        .env("GIONG_DEV_RELEASE", addr.to_string())
        .env("GIONG_DEV_PARENT", std::process::id().to_string())
        .env("GIONG_DEV_LISTEN", format!("{}={addr}", sock.as_raw_fd()));
    let out = output(&mut cmd, &[sock.as_raw_fd()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn release_child() {
    let Ok(addr) = std::env::var("GIONG_DEV_RELEASE") else {
        return;
    };
    let err = giong::net::TcpListener::bind(addr.as_str()).unwrap_err();
    assert_eq!(error::code(&err), Some(Code::InvalidConfig), "{err}");
    assert!(err.to_string().contains("--release"), "{err}");
    // Port 0 is not giong dev's: it binds.
    giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
}

/// A service whose worker 1 binds first, then blocks its thread for
/// `GIONG_DEV_STUCK_MS` (a handler that calls `std::thread::sleep`), while
/// worker 0, bound after it, is free.
#[test]
fn stuck_child() {
    let Ok(addr) = std::env::var("GIONG_DEV_STUCK_ADDR") else {
        return;
    };
    let stuck_ms: u64 = std::env::var("GIONG_DEV_STUCK_MS")
        .unwrap()
        .parse()
        .unwrap();
    giong::Builder::new()
        .workers(2)
        .shutdown_on_signals(true)
        .build()
        .unwrap()
        .run(move |worker| {
            let addr = addr.clone();
            async move {
                if worker == 0 {
                    giong::time::sleep(Duration::from_millis(300)).await;
                }
                let l = giong::net::TcpListener::bind(addr.as_str()).unwrap();
                let accepting = giong::spawn(async move {
                    while let Some(s) = giong::until_shutdown(l.accept()).await {
                        let s = s.unwrap();
                        s.write_all(format!("worker {worker}\n").into_bytes())
                            .await
                            .0
                            .unwrap();
                    }
                });
                if worker == 1 {
                    // Long enough for the accept to be armed.
                    giong::time::sleep(Duration::from_millis(100)).await;
                    eprintln!("stuck_child: worker 1 blocks");
                    std::thread::sleep(Duration::from_millis(stuck_ms));
                    eprintln!("stuck_child: worker 1 runs again");
                }
                drop(accepting.await);
            }
        })
        .unwrap();
}

/// A worker whose thread is blocked takes no connection from the shared
/// socket, and does not keep the others from taking them: worker 0 answers
/// every new connection at once while worker 1 sleeps.
#[cfg(any(debug_assertions, feature = "dev"))]
#[test]
fn a_blocked_worker_leaves_new_connections_to_the_others() {
    if std::env::var_os("GIONG_DEV_STUCK_ADDR").is_some() {
        return;
    }
    let (sock, addr) = listening_socket();
    let (mut ours, theirs) = socket_pair();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "stuck_child", "--nocapture", "--test-threads=1"])
        .env("GIONG_DEV_STUCK_ADDR", addr.to_string())
        .env("GIONG_DEV_STUCK_MS", "8000")
        .env("GIONG_DEV_PARENT", std::process::id().to_string())
        .env("GIONG_DEV_LISTEN", format!("{}={addr}", sock.as_raw_fd()))
        .env("GIONG_DEV_READY", theirs.as_raw_fd().to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut service = Service(spawn(&mut cmd, &[sock.as_raw_fd(), theirs.as_raw_fd()]));
    drop(theirs);
    ours.set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    signs(&mut ours, 2, 2).unwrap();
    // Worker 1 is blocked by now.
    std::thread::sleep(Duration::from_millis(500));
    let started = std::time::Instant::now();
    for i in 0..10 {
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut line = String::new();
        c.read_to_string(&mut line).unwrap_or_else(|e| {
            panic!(
                "connection {i}, {:?} after the first: {e}",
                started.elapsed()
            )
        });
        assert_eq!(line, "worker 0\n", "connection {i}");
    }
    let _ = service.0.kill();
    let _ = service.0.wait();
}

/// After a restart, an old build whose worker is blocked keeps the next
/// build from nothing: once the old one was asked to stop, the new build
/// answers every new connection at once, while the old one still runs.
#[cfg(any(debug_assertions, feature = "dev"))]
#[test]
fn a_blocked_old_build_leaves_new_connections_to_the_next() {
    if std::env::var_os("GIONG_DEV_STUCK_ADDR").is_some()
        || std::env::var_os("GIONG_DEV_TEST_ADDR").is_some()
    {
        return;
    }
    let (sock, addr) = listening_socket();
    let start = |child: &str, var: &str, binds: usize| {
        let (mut ours, theirs) = socket_pair();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", child, "--nocapture", "--test-threads=1"])
            .env(var, addr.to_string())
            .env("GIONG_DEV_STUCK_MS", "8000")
            .env("GIONG_DEV_PARENT", std::process::id().to_string())
            .env("GIONG_DEV_LISTEN", format!("{}={addr}", sock.as_raw_fd()))
            .env("GIONG_DEV_READY", theirs.as_raw_fd().to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let service = Service(spawn(&mut cmd, &[sock.as_raw_fd(), theirs.as_raw_fd()]));
        drop(theirs);
        ours.set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        signs(&mut ours, binds, 2).unwrap();
        (service, ours)
    };
    let (mut old, mut old_ready) = start("stuck_child", "GIONG_DEV_STUCK_ADDR", 2);
    // The old build's worker 1 is blocked by now.
    std::thread::sleep(Duration::from_millis(500));
    let (mut new, _new_ready) = start("dev_child", "GIONG_DEV_TEST_ADDR", 4);
    old_ready.write_all(b"s").unwrap();
    // Worker 0 answers; worker 1, blocked, answers once it runs again.
    let mut d = [0u8; 1];
    old_ready.read_exact(&mut d).unwrap();
    assert_eq!(&d, b"d");
    let started = std::time::Instant::now();
    for i in 0..10 {
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut line = String::new();
        c.read_to_string(&mut line).unwrap_or_else(|e| {
            panic!(
                "connection {i}, {:?} after the first: {e}",
                started.elapsed()
            )
        });
        assert!(
            line == "worker 0\n" || line == "worker 1\n",
            "connection {i}: {line:?}"
        );
    }
    assert!(
        old.0.try_wait().unwrap().is_none(),
        "the old build is still running"
    );
    for s in [&mut old, &mut new] {
        let _ = s.0.kill();
        let _ = s.0.wait();
    }
}
