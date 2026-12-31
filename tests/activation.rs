//! Socket activation, as systemd does it: the test starts a copy of itself
//! with sockets on descriptors 3 and 4 and `LISTEN_*` set, through a shell
//! that sets `LISTEN_PID` to its own process ID before it `exec`s.
//!
//! Linux only: socket activation is systemd's, Linux only.

#![cfg(target_os = "linux")]

use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use giong::error::{self, Code};

#[test]
fn activated_child() {
    if std::env::var_os("GIONG_ACTIVATION_CHILD").is_none() {
        return;
    }
    giong::block_on(async {
        let sockets = giong::net::activated_sockets().unwrap();
        assert_eq!(sockets.len(), 2);
        assert_eq!(sockets[0].name(), Some("web"));
        assert_eq!(sockets[1].name(), Some("dns"));
        // The wrong kind is refused, with what the socket is.
        let err = sockets[1].tcp_listener().unwrap_err();
        assert_eq!(error::code(&err), Some(Code::ActivatedSocket));
        assert!(err.to_string().contains("IPv4 datagram"), "{err}");
        let err = giong::net::activated_sockets().unwrap_err();
        assert_eq!(error::code(&err), Some(Code::ActivatedSocket));
        let _udp = sockets[1].udp_socket().unwrap();

        // Two listeners on the one inherited socket.
        let a = sockets[0].tcp_listener().unwrap();
        let b = sockets[0].tcp_listener().unwrap();
        drop(b);
        let conn = a.accept().await.unwrap();
        conn.write_all(&b"activated"[..]).await.0.unwrap();
    });
}

/// The same under a capability grant, which has to allow listening on what
/// was inherited.
#[cfg(feature = "unstable-grants")]
#[test]
fn activated_child_under_a_grant() {
    use giong::grant::Grant;
    let Some(tcp) = std::env::var_os("GIONG_ACTIVATION_CHILD") else {
        return;
    };
    let tcp = tcp.into_string().unwrap();
    giong::block_on(async {
        for grant in [
            Grant::builder("nothing"),
            Grant::builder("one of the two").listen(&tcp),
        ] {
            let work = async { giong::net::activated_sockets().map(drop) };
            let refused = grant.build().unwrap().scope(|| work).await;
            let e = refused.expect_err("the grant should have refused them");
            assert_eq!(error::code(&e), Some(Code::GrantDenied), "{e}");
        }
        // A refusal takes nothing: they are still there for who may.
        let udp = std::env::var("GIONG_ACTIVATION_UDP").unwrap();
        let grant = Grant::builder("both").listen(&tcp).listen(&udp);
        let sockets = grant
            .build()
            .unwrap()
            .scope(|| async { giong::net::activated_sockets() })
            .await
            .unwrap();
        assert_eq!(sockets.len(), 2);
        let conn = sockets[0].tcp_listener().unwrap().accept().await.unwrap();
        conn.write_all(&b"activated"[..]).await.0.unwrap();
    });
}

/// What an earlier process bound under a grant and handed on: its address names
/// a descriptor of that one.
#[cfg(feature = "unstable-grants")]
#[test]
fn activated_child_with_a_unix_socket() {
    use giong::grant::{Access, Grant};
    let Some(dir) = std::env::var_os("GIONG_ACTIVATION_UNIX") else {
        return;
    };
    giong::block_on(async {
        let grant = Grant::builder("listens").files(dir, Access::ReadWrite);
        let work = async { giong::net::activated_sockets().map(drop) };
        let refused = grant.build().unwrap().scope(|| work).await;
        let e = refused.expect_err("nothing says where the socket is");
        assert_eq!(error::code(&e), Some(Code::GrantDenied), "{e}");
        assert!(
            e.to_string()
                .contains("it was bound under a grant, in another"),
            "{e}"
        );
        // Outside it is taken as any other.
        let sockets = giong::net::activated_sockets().unwrap();
        sockets[0].unix_listener().unwrap();
    });
}

#[cfg(feature = "unstable-grants")]
#[test]
fn a_socket_bound_under_a_grant_is_taken_outside_one() {
    use giong::grant::{Access, Grant};
    let dir = std::env::temp_dir().join(format!("giong-activation-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let grant = Grant::builder("binds").files(&dir, Access::ReadWrite);
    let grant = grant.build().unwrap();
    let bind = || giong::net::UnixListener::bind(dir.join("app.sock"));
    let listener = giong::block_on(async { grant.scope(|| async { bind() }).await.unwrap() });
    // SAFETY: fcntl on a descriptor we own; the copy closes on exec.
    let fd = unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 100) };
    assert!(fd >= 100);
    let mut cmd = itself("activated_child_with_a_unix_socket");
    cmd.env("GIONG_ACTIVATION_UNIX", &dir)
        .env("LISTEN_FDS", "1");
    // SAFETY: only dup2 between fork and exec, which is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || match libc::dup2(fd, 3) {
            3 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        });
    }
    let out = cmd.output().unwrap();
    // SAFETY: our copy, unused from here on.
    unsafe { libc::close(fd) };
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// This program, to run the test `child` alone, with its own process ID in
/// `LISTEN_PID`.
fn itself(child: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "LISTEN_PID=$$ exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", child, "--quiet", "--test-threads=1"]);
    cmd
}

#[test]
fn listeners_come_from_the_service_manager() {
    serves("activated_child");
}

#[cfg(feature = "unstable-grants")]
#[test]
fn a_grant_covers_the_sockets_of_the_service_manager() {
    serves("activated_child_under_a_grant");
}

/// Starts the test `child` with a listener and a UDP socket, and checks it
/// answers on the listener.
fn serves(child: &str) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp_addr = udp.local_addr().unwrap();
    // Copies far from 3 and 4, so that moving them there cannot clobber one
    // another (and `dup2` onto another number clears close-on-exec).
    // SAFETY: fcntl on descriptors we own; the copies close on exec.
    let (l, u) = unsafe {
        (
            libc::fcntl(listener.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 100),
            libc::fcntl(udp.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 100),
        )
    };
    assert!(l >= 100 && u >= 100);
    let mut cmd = itself(child);
    cmd.env("GIONG_ACTIVATION_CHILD", addr.to_string())
        .env("GIONG_ACTIVATION_UDP", udp_addr.to_string())
        .env("LISTEN_FDS", "2")
        .env("LISTEN_FDNAMES", "web:dns")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: only dup2 between fork and exec, which is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if libc::dup2(l, 3) < 0 || libc::dup2(u, 4) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().unwrap();
    // Only the child accepts from here on: if it fails before accepting,
    // the connect is refused instead of waiting forever.
    drop(listener);
    drop(udp);
    // SAFETY: our copies, unused from here on.
    unsafe {
        libc::close(l);
        libc::close(u);
    }
    let mut got = String::new();
    if let Ok(mut conn) = std::net::TcpStream::connect(addr) {
        let _ = conn.read_to_string(&mut got);
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(got, "activated");
}

#[test]
fn without_a_service_manager_there_are_none() {
    if std::env::var_os("GIONG_ACTIVATION_CHILD").is_some() {
        return;
    }
    // LISTEN_PID is not this process.
    let look = || giong::net::activated_sockets().map(|sockets| sockets.len());
    // Work under a grant that finds none takes none, and the service still
    // gets its answer.
    #[cfg(feature = "unstable-grants")]
    {
        let grant = giong::grant::Grant::builder("nothing").build().unwrap();
        let inside = giong::block_on(grant.scope(|| async { look() }));
        assert_eq!(inside.unwrap(), 0);
    }
    assert_eq!(look().unwrap(), 0);
}
