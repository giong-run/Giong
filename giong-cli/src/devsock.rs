//! giong dev's listening sockets (Unix): made as the runtime makes them,
//! and handed down to the service it starts.
//!
//! The standard library cannot make a socket that only takes IPv6
//! (`IPV6_V6ONLY` must be set before the bind) nor make a descriptor
//! inheritable, so these are the few system calls for both.
//!
//! With `noinherit`, `winproc`, `inotify`, `fsevents` and `unixproc`, one of the six
//! modules of giong-cli that use `unsafe`; `[lints.rust] unsafe_code = "deny"`
//! keeps it to them.
#![allow(unsafe_code)]

use std::io;
use std::mem;
use std::net::SocketAddr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

/// The result of a call that returns -1 on failure.
fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

fn set_int(fd: BorrowedFd<'_>, level: libc::c_int, name: libc::c_int, on: bool) -> io::Result<()> {
    let value = libc::c_int::from(on);
    // SAFETY: one int, and its length.
    check(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            level,
            name,
            (&value as *const libc::c_int).cast(),
            mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    })
    .map(drop)
}

/// A TCP socket listening on `addr`, closed on exec: `SO_REUSEADDR`,
/// `IPV6_V6ONLY` for an IPv6 address, a backlog of 1024.
pub(crate) fn listen_on(addr: SocketAddr) -> io::Result<OwnedFd> {
    let family = match addr {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    #[cfg(target_os = "linux")]
    let ty = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let ty = libc::SOCK_STREAM;
    // SAFETY: no pointers.
    let fd = check(unsafe { libc::socket(family, ty, libc::IPPROTO_TCP) })?;
    // SAFETY: a new descriptor the call returned, owned from here on.
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };
    #[cfg(not(target_os = "linux"))]
    set_inheritable(sock.as_fd(), false)?;
    set_int(sock.as_fd(), libc::SOL_SOCKET, libc::SO_REUSEADDR, true)?;
    // SAFETY: an all-zero `sockaddr_storage` is a valid value.
    let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
    let len = match addr {
        SocketAddr::V4(a) => {
            // SAFETY: `sockaddr_storage` has room for, and the alignment
            // of, any address.
            let sin = unsafe {
                &mut *(&mut storage as *mut libc::sockaddr_storage).cast::<libc::sockaddr_in>()
            };
            sin.sin_family = libc::AF_INET as libc::sa_family_t;
            sin.sin_port = a.port().to_be();
            sin.sin_addr.s_addr = u32::from_ne_bytes(a.ip().octets());
            #[cfg(target_vendor = "apple")]
            {
                sin.sin_len = mem::size_of::<libc::sockaddr_in>() as u8;
            }
            mem::size_of::<libc::sockaddr_in>()
        }
        SocketAddr::V6(a) => {
            set_int(sock.as_fd(), libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, true)?;
            // SAFETY: as above.
            let sin6 = unsafe {
                &mut *(&mut storage as *mut libc::sockaddr_storage).cast::<libc::sockaddr_in6>()
            };
            sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sin6.sin6_port = a.port().to_be();
            sin6.sin6_flowinfo = a.flowinfo();
            sin6.sin6_addr.s6_addr = a.ip().octets();
            sin6.sin6_scope_id = a.scope_id();
            #[cfg(target_vendor = "apple")]
            {
                sin6.sin6_len = mem::size_of::<libc::sockaddr_in6>() as u8;
            }
            mem::size_of::<libc::sockaddr_in6>()
        }
    };
    // SAFETY: the address and its length.
    check(unsafe {
        libc::bind(
            sock.as_raw_fd(),
            (&storage as *const libc::sockaddr_storage).cast(),
            len as libc::socklen_t,
        )
    })?;
    // SAFETY: no pointers.
    check(unsafe { libc::listen(sock.as_raw_fd(), 1024) })?;
    Ok(sock)
}

/// Closes the port of a listening socket for every process that holds it:
/// connections that wait in its queue are reset, a new one is refused, and
/// the address can be bound again. False where the system cannot do that
/// (only Linux can), and a holder other than this process keeps the port.
pub(crate) fn close_port(sock: BorrowedFd<'_>) -> bool {
    // SAFETY: no pointers; `sock` is open for the borrow.
    cfg!(target_os = "linux")
        && check(unsafe { libc::shutdown(sock.as_raw_fd(), libc::SHUT_RDWR) }).is_ok()
}

/// Lets a child started from now on inherit `fd` (`on`), or not.
pub(crate) fn set_inheritable(fd: BorrowedFd<'_>, on: bool) -> io::Result<()> {
    let flags = if on { 0 } else { libc::FD_CLOEXEC };
    // SAFETY: no pointers; `fd` is open for the borrow.
    check(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, flags) }).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listens_closed_on_exec_and_takes_connections() {
        for addr in ["127.0.0.1:0", "[::1]:0"] {
            let Ok(sock) = listen_on(addr.parse().unwrap()) else {
                // No IPv6 on this machine.
                continue;
            };
            let listener = std::net::TcpListener::from(sock);
            let local = listener.local_addr().unwrap();
            let _client = std::net::TcpStream::connect(local).unwrap();
            listener.accept().unwrap();
            // SAFETY: no pointers.
            let flags = unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_GETFD) };
            assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
            set_inheritable(listener.as_fd(), true).unwrap();
            // SAFETY: as above.
            let flags = unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_GETFD) };
            assert_eq!(flags & libc::FD_CLOEXEC, 0);
        }
    }

    /// On a port that the system gives nobody by itself: these tests bind it
    /// again.
    #[cfg(target_os = "linux")]
    fn listen_alone() -> OwnedFd {
        let port = crate::cmd::bench::free_port().unwrap();
        listen_again(([127, 0, 0, 1], port).into())
    }

    /// Takes a port that is free, but for a program that another test starts at
    /// this moment: it has a copy of each socket until it runs.
    #[cfg(target_os = "linux")]
    fn listen_again(addr: SocketAddr) -> OwnedFd {
        let start = std::time::Instant::now();
        loop {
            match listen_on(addr) {
                Err(e)
                    if e.kind() == io::ErrorKind::AddrInUse && start.elapsed().as_secs() < 10 =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                sock => return sock.unwrap(),
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_closed_port_refuses_although_another_descriptor_holds_the_socket() {
        let sock = listen_alone();
        // As a service that still finishes its requests holds it.
        let held = sock.try_clone().unwrap();
        let addr = std::net::TcpListener::from(sock.try_clone().unwrap())
            .local_addr()
            .unwrap();
        let _waiting = std::net::TcpStream::connect(addr).unwrap();
        assert!(listen_on(addr).is_err(), "the port is taken");
        assert!(close_port(sock.as_fd()));
        drop(sock);
        let refused = std::net::TcpStream::connect(addr).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::ConnectionRefused);
        let again = std::net::TcpListener::from(listen_again(addr));
        let _client = std::net::TcpStream::connect(addr).unwrap();
        again.accept().unwrap();
        drop(held);
    }

    /// Puts `sock` into a message that nobody has read: it stays open, though
    /// no process has it, until the socket given back is closed.
    #[cfg(target_os = "linux")]
    fn in_a_message(sock: OwnedFd) -> std::os::unix::net::UnixStream {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut byte = [0u8];
        let mut data = libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        };
        // Room for the header and one descriptor, aligned as the header is.
        let mut control = [0usize; 8];
        let size = mem::size_of::<libc::c_int>() as libc::c_uint;
        // SAFETY: `msg` points at buffers that live until the call returns,
        // and the control buffer has room for the one header written to it.
        let sent = unsafe {
            let mut msg: libc::msghdr = mem::zeroed();
            msg.msg_iov = &mut data;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(size) as _;
            let header = libc::CMSG_FIRSTHDR(&msg);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(size) as _;
            let slot = libc::CMSG_DATA(header).cast::<libc::c_int>();
            slot.write_unaligned(sock.as_raw_fd());
            libc::sendmsg(ours.as_raw_fd(), &msg, 0)
        };
        assert_eq!(sent, 1, "{}", io::Error::last_os_error());
        theirs
    }

    /// The kernel lets go of an io_uring service's socket a moment after the
    /// process is gone. A `giong dev` started in that moment, right after
    /// Ctrl-C, was refused the port with GIONG-E5014.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_port_that_no_process_holds_is_waited_for() {
        let sock = listen_alone();
        let listener = std::net::TcpListener::from(sock);
        let addr = listener.local_addr().unwrap();
        let held = in_a_message(listener.into());
        assert!(listen_on(addr).is_err(), "the port is taken");
        let (start, held_for) = (
            std::time::Instant::now(),
            std::time::Duration::from_millis(50),
        );
        let let_go = std::thread::spawn(move || {
            std::thread::sleep(held_for);
            drop(held);
        });
        crate::cmd::dev::wait_for_ports(&[addr], std::time::Duration::from_secs(60));
        assert!(start.elapsed() >= held_for, "the port was not free yet");
        listen_again(addr);
        let_go.join().unwrap();
    }
}
