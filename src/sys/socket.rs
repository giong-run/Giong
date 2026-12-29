//! giong's own sockets: creating them, their options and their addresses,
//! on Linux, macOS and Windows. It replaces the `socket2` crate with the
//! calls giong makes and nothing more, each a thin wrapper of one system
//! call through `libc` (Unix) or `windows-sys` (Windows).
//!
//! Every socket is created closed on exec (`SOCK_CLOEXEC`; `FD_CLOEXEC` on
//! macOS, which also gets `SO_NOSIGPIPE`; not inheritable on Windows), as
//! socket2 made them.

use std::io;
use std::mem::{self, ManuallyDrop};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::ops::Deref;
use std::path::Path;

#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
#[cfg(windows)]
use std::os::windows::io::{
    AsRawSocket, AsSocket, BorrowedSocket, FromRawSocket, IntoRawSocket, OwnedSocket, RawSocket,
};

use super::{SockAddrStorage, SockLen};

#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock as ws;

#[cfg(unix)]
type Int = libc::c_int;
#[cfg(windows)]
type Int = i32;

// ------------------------------------------------------------------ kinds

/// An address family: `AF_INET`, `AF_INET6`, `AF_UNIX`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Domain(Int);

impl Domain {
    #[cfg(unix)]
    pub(crate) const IPV4: Self = Self(libc::AF_INET);
    #[cfg(unix)]
    pub(crate) const IPV6: Self = Self(libc::AF_INET6);
    #[cfg(unix)]
    pub(crate) const UNIX: Self = Self(libc::AF_UNIX);
    #[cfg(windows)]
    pub(crate) const IPV4: Self = Self(ws::AF_INET as Int);
    #[cfg(windows)]
    pub(crate) const IPV6: Self = Self(ws::AF_INET6 as Int);
    #[cfg(windows)]
    pub(crate) const UNIX: Self = Self(ws::AF_UNIX as Int);

    /// The family of `addr`.
    pub(crate) fn for_address(addr: SocketAddr) -> Self {
        match addr {
            SocketAddr::V4(_) => Self::IPV4,
            SocketAddr::V6(_) => Self::IPV6,
        }
    }
}

/// A socket type: `SOCK_STREAM`, `SOCK_DGRAM`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Type(Int);

impl Type {
    #[cfg(unix)]
    pub(crate) const STREAM: Self = Self(libc::SOCK_STREAM);
    #[cfg(unix)]
    pub(crate) const DGRAM: Self = Self(libc::SOCK_DGRAM);
    #[cfg(windows)]
    pub(crate) const STREAM: Self = Self(ws::SOCK_STREAM as Int);
    #[cfg(windows)]
    pub(crate) const DGRAM: Self = Self(ws::SOCK_DGRAM as Int);
}

/// A protocol: `IPPROTO_TCP`, `IPPROTO_UDP`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Protocol(Int);

impl Protocol {
    #[cfg(unix)]
    pub(crate) const TCP: Self = Self(libc::IPPROTO_TCP);
    #[cfg(unix)]
    pub(crate) const UDP: Self = Self(libc::IPPROTO_UDP);
    #[cfg(windows)]
    pub(crate) const TCP: Self = Self(ws::IPPROTO_TCP);
    #[cfg(windows)]
    pub(crate) const UDP: Self = Self(ws::IPPROTO_UDP);
}

// ------------------------------------------------------------------ addresses

/// A socket address in the kernel's form: room for any family and the
/// length the address takes.
#[derive(Clone)]
pub(crate) struct SockAddr {
    storage: SockAddrStorage,
    len: SockLen,
}

impl SockAddr {
    /// An empty address for a call to fill (`getsockname`, `accept`).
    fn empty() -> Self {
        Self {
            // SAFETY: an all-zero `sockaddr_storage` is a valid value.
            storage: unsafe { mem::zeroed() },
            len: mem::size_of::<SockAddrStorage>() as SockLen,
        }
    }

    /// The address for the kernel.
    pub(crate) fn as_ptr(&self) -> *const super::SockAddr {
        (&self.storage as *const SockAddrStorage).cast()
    }

    fn as_mut_ptr(&mut self) -> *mut super::SockAddr {
        (&mut self.storage as *mut SockAddrStorage).cast()
    }

    /// The length the address takes.
    pub(crate) fn len(&self) -> SockLen {
        self.len
    }

    fn family(&self) -> Int {
        Int::from(self.storage.ss_family)
    }

    /// The address as an IP address and port, if it is one.
    pub(crate) fn as_socket(&self) -> Option<SocketAddr> {
        // The storage is always whole and starts zeroed, so reading either
        // kind is sound whatever length the kernel reported.
        if self.family() == Domain::IPV4.0 {
            // SAFETY: the family says the storage holds a `sockaddr_in`.
            let sin = unsafe { &*self.as_ptr().cast::<SockAddrIn>() };
            Some(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::from(in_addr_bits(sin).to_ne_bytes()),
                u16::from_be(sin.sin_port),
            )))
        } else if self.family() == Domain::IPV6.0 {
            // SAFETY: the family says the storage holds a `sockaddr_in6`.
            let sin6 = unsafe { &*self.as_ptr().cast::<super::SockAddrIn6>() };
            Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(in6_addr_bytes(sin6)),
                u16::from_be(sin6.sin6_port),
                // As the standard library keeps it: as the kernel has it.
                sin6.sin6_flowinfo,
                in6_scope_id(sin6),
            )))
        } else {
            None
        }
    }

    /// The address of the Unix socket at `path`. On Linux a path that
    /// starts with a NUL byte names an abstract socket: the rest of it,
    /// without a terminating NUL.
    pub(crate) fn unix(path: impl AsRef<Path>) -> io::Result<Self> {
        #[cfg(unix)]
        let bytes = {
            use std::os::unix::ffi::OsStrExt;
            path.as_ref().as_os_str().as_bytes()
        };
        // Winsock reads and writes UTF-8 paths.
        #[cfg(windows)]
        let owned = path
            .as_ref()
            .to_str()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "the path is not valid UTF-8")
            })?
            .as_bytes()
            .to_vec();
        #[cfg(windows)]
        let bytes = &owned[..];

        let mut addr = Self::empty();
        // SAFETY: `sockaddr_storage` is larger than `sockaddr_un`.
        let un = unsafe { &mut *addr.as_mut_ptr().cast::<SockAddrUn>() };
        un.sun_family = Domain::UNIX.0 as _;
        let abstract_name = bytes.first() == Some(&0);
        // A path needs its terminating NUL; an abstract name has none.
        if bytes.len() + usize::from(!abstract_name) > un.sun_path.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the path is too long for a Unix socket address",
            ));
        }
        for (dst, &b) in un.sun_path.iter_mut().zip(bytes) {
            *dst = b as _;
        }
        let offset = mem::size_of_val(&un.sun_family);
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let offset = offset + mem::size_of_val(&un.sun_len);
        addr.len = (offset + bytes.len() + usize::from(!abstract_name)) as SockLen;
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            un.sun_len = addr.len as u8;
        }
        Ok(addr)
    }
}

impl std::fmt::Debug for SockAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.as_socket() {
            Some(addr) => addr.fmt(f),
            None => f
                .debug_struct("SockAddr")
                .field("family", &self.family())
                .field("len", &self.len)
                .finish(),
        }
    }
}

impl From<SocketAddr> for SockAddr {
    fn from(addr: SocketAddr) -> Self {
        // SAFETY: an all-zero `sockaddr_storage` is a valid value.
        let mut storage: SockAddrStorage = unsafe { mem::zeroed() };
        let len = match addr {
            SocketAddr::V4(a) => {
                // SAFETY: an all-zero `sockaddr_in` is a valid value.
                let mut sin: SockAddrIn = unsafe { mem::zeroed() };
                sin.sin_family = Domain::IPV4.0 as _;
                sin.sin_port = a.port().to_be();
                set_in_addr_bits(&mut sin, u32::from_ne_bytes(a.ip().octets()));
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                {
                    sin.sin_len = mem::size_of::<SockAddrIn>() as u8;
                }
                // SAFETY: `sockaddr_storage` is larger than `sockaddr_in`
                // and aligned for it.
                unsafe { std::ptr::write((&mut storage as *mut SockAddrStorage).cast(), sin) };
                mem::size_of::<SockAddrIn>()
            }
            SocketAddr::V6(a) => {
                // SAFETY: an all-zero `sockaddr_in6` is a valid value.
                let mut sin6: super::SockAddrIn6 = unsafe { mem::zeroed() };
                sin6.sin6_family = Domain::IPV6.0 as _;
                sin6.sin6_port = a.port().to_be();
                sin6.sin6_flowinfo = a.flowinfo();
                set_in6_addr_bytes(&mut sin6, a.ip().octets());
                set_in6_scope_id(&mut sin6, a.scope_id());
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                {
                    sin6.sin6_len = mem::size_of::<super::SockAddrIn6>() as u8;
                }
                // SAFETY: as above, for `sockaddr_in6`.
                unsafe { std::ptr::write((&mut storage as *mut SockAddrStorage).cast(), sin6) };
                mem::size_of::<super::SockAddrIn6>()
            }
        };
        Self {
            storage,
            len: len as SockLen,
        }
    }
}

#[cfg(unix)]
type SockAddrIn = libc::sockaddr_in;
#[cfg(windows)]
type SockAddrIn = ws::SOCKADDR_IN;
#[cfg(unix)]
type SockAddrUn = libc::sockaddr_un;
#[cfg(windows)]
type SockAddrUn = windows_sys::Win32::Networking::WinSock::SOCKADDR_UN;

#[cfg(unix)]
fn in_addr_bits(sin: &SockAddrIn) -> u32 {
    sin.sin_addr.s_addr
}
#[cfg(unix)]
fn set_in_addr_bits(sin: &mut SockAddrIn, bits: u32) {
    sin.sin_addr.s_addr = bits;
}
#[cfg(unix)]
fn in6_addr_bytes(sin6: &super::SockAddrIn6) -> [u8; 16] {
    sin6.sin6_addr.s6_addr
}
#[cfg(unix)]
fn set_in6_addr_bytes(sin6: &mut super::SockAddrIn6, bytes: [u8; 16]) {
    sin6.sin6_addr.s6_addr = bytes;
}
#[cfg(unix)]
fn in6_scope_id(sin6: &super::SockAddrIn6) -> u32 {
    sin6.sin6_scope_id
}
#[cfg(unix)]
fn set_in6_scope_id(sin6: &mut super::SockAddrIn6, id: u32) {
    sin6.sin6_scope_id = id;
}

#[cfg(windows)]
fn in_addr_bits(sin: &SockAddrIn) -> u32 {
    // SAFETY: every member of the union is the same four bytes.
    unsafe { sin.sin_addr.S_un.S_addr }
}
#[cfg(windows)]
fn set_in_addr_bits(sin: &mut SockAddrIn, bits: u32) {
    sin.sin_addr.S_un.S_addr = bits;
}
#[cfg(windows)]
fn in6_addr_bytes(sin6: &super::SockAddrIn6) -> [u8; 16] {
    // SAFETY: every member of the union is the same sixteen bytes.
    unsafe { sin6.sin6_addr.u.Byte }
}
#[cfg(windows)]
fn set_in6_addr_bytes(sin6: &mut super::SockAddrIn6, bytes: [u8; 16]) {
    sin6.sin6_addr.u.Byte = bytes;
}
#[cfg(windows)]
fn in6_scope_id(sin6: &super::SockAddrIn6) -> u32 {
    // SAFETY: every member of the union is the same four bytes.
    unsafe { sin6.Anonymous.sin6_scope_id }
}
#[cfg(windows)]
fn set_in6_scope_id(sin6: &mut super::SockAddrIn6, id: u32) {
    sin6.Anonymous.sin6_scope_id = id;
}

// ------------------------------------------------------------------ errors

/// The result of a Unix call that returns -1 on failure.
#[cfg(unix)]
fn check(ret: Int) -> io::Result<Int> {
    if ret == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// The result of a Winsock call that returns `SOCKET_ERROR` on failure.
#[cfg(windows)]
fn check(ret: Int) -> io::Result<Int> {
    if ret == ws::SOCKET_ERROR {
        // SAFETY: no precondition.
        Err(io::Error::from_raw_os_error(unsafe {
            ws::WSAGetLastError()
        }))
    } else {
        Ok(ret)
    }
}

// ------------------------------------------------------------------ socket

/// An owned socket, closed on drop.
#[derive(Debug)]
pub(crate) struct Socket {
    #[cfg(unix)]
    inner: OwnedFd,
    #[cfg(windows)]
    inner: OwnedSocket,
}

#[cfg(unix)]
type Raw = RawFd;
#[cfg(windows)]
type Raw = ws::SOCKET;

impl Socket {
    #[cfg(unix)]
    fn raw(&self) -> Raw {
        self.inner.as_raw_fd()
    }

    #[cfg(windows)]
    fn raw(&self) -> Raw {
        self.inner.as_raw_socket() as Raw
    }

    /// `socket(2)`: a new socket, closed on exec.
    pub(crate) fn new(domain: Domain, ty: Type, protocol: Option<Protocol>) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        return Self::new_flags(domain, ty, protocol, libc::SOCK_CLOEXEC);
        #[cfg(not(target_os = "linux"))]
        let protocol = protocol.map_or(0, |p| p.0);
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            // SAFETY: no pointers.
            let fd = check(unsafe { libc::socket(domain.0, ty.0, protocol) })?;
            // SAFETY: a new descriptor the call returned.
            let sock = unsafe { Self::from_raw_fd(fd) };
            sock.set_cloexec()?;
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            sock.set_nosigpipe(true)?;
            Ok(sock)
        }
        #[cfg(windows)]
        {
            init_winsock();
            // SAFETY: no protocol info pointer.
            let s = unsafe {
                ws::WSASocketW(
                    domain.0,
                    ty.0,
                    protocol,
                    std::ptr::null(),
                    0,
                    ws::WSA_FLAG_OVERLAPPED | ws::WSA_FLAG_NO_HANDLE_INHERIT,
                )
            };
            if s == ws::INVALID_SOCKET {
                // SAFETY: no precondition.
                return Err(io::Error::from_raw_os_error(unsafe {
                    ws::WSAGetLastError()
                }));
            }
            // SAFETY: a new socket the call returned.
            Ok(unsafe { Self::from_raw_socket(s as RawSocket) })
        }
    }

    /// [`new`](Self::new), non-blocking from the start (`SOCK_NONBLOCK`, in
    /// the same call; a call of its own on macOS): for the epoll driver, which is then told so and sets
    /// no mode of its own (see `Driver::nonblocking_sockets`).
    #[cfg(unix)]
    pub(crate) fn new_nonblocking(
        domain: Domain,
        ty: Type,
        protocol: Option<Protocol>,
    ) -> io::Result<Self> {
        #[cfg(not(target_os = "linux"))]
        {
            let sock = Self::new(domain, ty, protocol)?;
            sock.set_nonblocking(true)?;
            Ok(sock)
        }
        #[cfg(target_os = "linux")]
        Self::new_flags(
            domain,
            ty,
            protocol,
            libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        )
    }

    /// `socket(2)` with `flags` (`SOCK_CLOEXEC`, `SOCK_NONBLOCK`) added to
    /// the type.
    #[cfg(target_os = "linux")]
    fn new_flags(
        domain: Domain,
        ty: Type,
        protocol: Option<Protocol>,
        flags: Int,
    ) -> io::Result<Self> {
        let protocol = protocol.map_or(0, |p| p.0);
        // SAFETY: no pointers.
        let fd = check(unsafe { libc::socket(domain.0, ty.0 | flags, protocol) })?;
        // SAFETY: a new descriptor the call returned.
        Ok(unsafe { Self::from_raw_fd(fd) })
    }

    /// `socketpair(2)`: two connected sockets, closed on exec.
    #[cfg(unix)]
    pub(crate) fn pair(
        domain: Domain,
        ty: Type,
        protocol: Option<Protocol>,
    ) -> io::Result<(Self, Self)> {
        let protocol = protocol.map_or(0, |p| p.0);
        let mut fds = [0; 2];
        #[cfg(target_os = "linux")]
        let ty = Type(ty.0 | libc::SOCK_CLOEXEC);
        // SAFETY: `fds` has room for the two descriptors.
        check(unsafe { libc::socketpair(domain.0, ty.0, protocol, fds.as_mut_ptr()) })?;
        // SAFETY: two new descriptors the call returned.
        let pair = unsafe { (Self::from_raw_fd(fds[0]), Self::from_raw_fd(fds[1])) };
        #[cfg(not(target_os = "linux"))]
        for s in [&pair.0, &pair.1] {
            s.set_cloexec()?;
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            s.set_nosigpipe(true)?;
        }
        Ok(pair)
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn set_cloexec(&self) -> io::Result<()> {
        // SAFETY: no pointers.
        check(unsafe { libc::fcntl(self.raw(), libc::F_SETFD, libc::FD_CLOEXEC) }).map(drop)
    }

    /// `bind(2)`.
    pub(crate) fn bind(&self, addr: &SockAddr) -> io::Result<()> {
        // SAFETY: `addr` is valid for its length.
        check(unsafe { bind(self.raw(), addr.as_ptr(), addr.len()) }).map(drop)
    }

    /// `listen(2)`. Linux 6.0.16 to 6.0.19 return 1 instead of -1 when it is
    /// refused because another socket listens on the port, as they do from
    /// `bind` (see `share::check_bound`).
    pub(crate) fn listen(&self, backlog: i32) -> io::Result<()> {
        // SAFETY: no pointers.
        match check(unsafe { listen(self.raw(), backlog) })? {
            0 => Ok(()),
            _ => Err(io::Error::from_raw_os_error(super::errno::EADDRINUSE)),
        }
    }

    /// `connect(2)`.
    pub(crate) fn connect(&self, addr: &SockAddr) -> io::Result<()> {
        // SAFETY: `addr` is valid for its length.
        check(unsafe { connect(self.raw(), addr.as_ptr(), addr.len()) }).map(drop)
    }

    /// `getsockname(2)`.
    pub(crate) fn local_addr(&self) -> io::Result<SockAddr> {
        let mut addr = SockAddr::empty();
        // SAFETY: `addr` has room for any address and says so in `len`.
        check(unsafe { getsockname(self.raw(), addr.as_mut_ptr(), &mut addr.len) })?;
        Ok(addr)
    }

    /// `getpeername(2)`.
    pub(crate) fn peer_addr(&self) -> io::Result<SockAddr> {
        let mut addr = SockAddr::empty();
        // SAFETY: as in `local_addr`.
        check(unsafe { getpeername(self.raw(), addr.as_mut_ptr(), &mut addr.len) })?;
        Ok(addr)
    }

    /// `shutdown(2)`.
    pub(crate) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        #[cfg(unix)]
        let how = match how {
            Shutdown::Read => libc::SHUT_RD,
            Shutdown::Write => libc::SHUT_WR,
            Shutdown::Both => libc::SHUT_RDWR,
        };
        #[cfg(windows)]
        let how = match how {
            Shutdown::Read => ws::SD_RECEIVE,
            Shutdown::Write => ws::SD_SEND,
            Shutdown::Both => ws::SD_BOTH,
        };
        // SAFETY: no pointers.
        check(unsafe { shutdown(self.raw(), how) }).map(drop)
    }

    /// Non-blocking mode on or off (`FIONBIO`).
    pub(crate) fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        #[cfg(unix)]
        {
            let mut on = Int::from(on);
            // SAFETY: `FIONBIO` reads one int.
            check(unsafe { libc::ioctl(self.raw(), libc::FIONBIO, &mut on) }).map(drop)
        }
        #[cfg(windows)]
        {
            let mut on = u32::from(on);
            // SAFETY: `FIONBIO` reads one u32.
            check(unsafe { ws::ioctlsocket(self.raw(), ws::FIONBIO, &mut on) }).map(drop)
        }
    }

    /// A duplicate, closed on exec (not inheritable on Windows).
    #[cfg_attr(not(any(debug_assertions, feature = "dev", test)), allow(dead_code))]
    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            inner: self.inner.try_clone()?,
        })
    }

    /// `SO_TYPE`.
    #[cfg_attr(not(any(debug_assertions, feature = "dev", test)), allow(dead_code))]
    pub(crate) fn r#type(&self) -> io::Result<Type> {
        self.get_int(SOL_SOCKET, SO_TYPE).map(Type)
    }

    /// Whether this is a UDP socket.
    #[cfg(target_os = "linux")]
    pub(crate) fn is_udp(&self) -> bool {
        self.r#type().is_ok_and(|ty| ty == Type::DGRAM)
            && self
                .get_int(SOL_SOCKET, libc::SO_DOMAIN)
                .is_ok_and(|domain| [libc::AF_INET, libc::AF_INET6].contains(&domain))
    }

    /// `SO_ACCEPTCONN`: whether the socket listens.
    #[cfg_attr(not(any(debug_assertions, feature = "dev", test)), allow(dead_code))]
    #[cfg(target_os = "linux")]
    pub(crate) fn is_listener(&self) -> io::Result<bool> {
        self.get_int(libc::SOL_SOCKET, libc::SO_ACCEPTCONN)
            .map(|v| v != 0)
    }

    /// `accept`: the next connection, blocking or not as the listener is,
    /// closed on exec. Only `UnixStream::pair` on Windows and tests need
    /// it; the runtime accepts through the driver.
    #[cfg(all(unix, test))]
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub(crate) fn accept(&self) -> io::Result<(Self, SockAddr)> {
        let mut addr = SockAddr::empty();
        // SAFETY: room for any address, and its length.
        #[cfg(target_os = "linux")]
        let fd = check(unsafe {
            libc::accept4(
                self.raw(),
                addr.as_mut_ptr(),
                &mut addr.len,
                libc::SOCK_CLOEXEC,
            )
        })?;
        // SAFETY: room for any address, and its length.
        #[cfg(not(target_os = "linux"))]
        let fd = check(unsafe { libc::accept(self.raw(), addr.as_mut_ptr(), &mut addr.len) })?;
        // SAFETY: a new descriptor the call returned.
        let sock = unsafe { Self::from_raw_fd(fd) };
        #[cfg(not(target_os = "linux"))]
        {
            sock.set_cloexec()?;
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            sock.set_nosigpipe(true)?;
        }
        Ok((sock, addr))
    }

    /// `accept`: the next connection, blocking or not as the listener is,
    /// not inheritable. Only `UnixStream::pair` on Windows and tests need
    /// it; the runtime accepts through the driver.
    #[cfg(windows)]
    pub(crate) fn accept(&self) -> io::Result<(Self, SockAddr)> {
        let mut addr = SockAddr::empty();
        // SAFETY: room for any address, and its length.
        let s = unsafe { ws::accept(self.raw(), addr.as_mut_ptr(), &mut addr.len) };
        if s == ws::INVALID_SOCKET {
            // SAFETY: no precondition.
            return Err(io::Error::from_raw_os_error(unsafe {
                ws::WSAGetLastError()
            }));
        }
        super::no_inherit(s as super::RawSock);
        // SAFETY: a new socket the call returned.
        Ok((unsafe { Self::from_raw_socket(s as RawSocket) }, addr))
    }

    /// `SO_RCVTIMEO`: how long a blocking read waits, `None` for ever.
    #[cfg(windows)]
    pub(crate) fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        // Milliseconds, 0 for none; a timeout under 1 ms waits 1 ms.
        let ms = timeout.map_or(0, |d| d.as_millis().clamp(1, u128::from(u32::MAX)) as u32);
        self.set_int(SOL_SOCKET, ws::SO_RCVTIMEO, ms as Int)
    }

    // -------------------------------------------------- options

    fn get_int(&self, level: Int, name: Int) -> io::Result<Int> {
        let mut value: Int = 0;
        let mut len = mem::size_of::<Int>() as SockLen;
        // SAFETY: room for one int, and its length.
        check(unsafe {
            getsockopt(
                self.raw(),
                level,
                name,
                (&mut value as *mut Int).cast(),
                &mut len,
            )
        })?;
        Ok(value)
    }

    fn set_int(&self, level: Int, name: Int, value: Int) -> io::Result<()> {
        // SAFETY: one int, and its length.
        check(unsafe {
            setsockopt(
                self.raw(),
                level,
                name,
                (&value as *const Int).cast(),
                mem::size_of::<Int>() as SockLen,
            )
        })
        .map(drop)
    }

    /// `SO_REUSEADDR`.
    pub(crate) fn set_reuse_address(&self, on: bool) -> io::Result<()> {
        self.set_int(SOL_SOCKET, SO_REUSEADDR, Int::from(on))
    }

    /// `SO_REUSEPORT`.
    #[cfg(unix)]
    pub(crate) fn set_reuse_port(&self, on: bool) -> io::Result<()> {
        self.set_int(libc::SOL_SOCKET, libc::SO_REUSEPORT, Int::from(on))
    }

    /// `SO_REUSEPORT`.
    #[cfg(all(test, unix))]
    pub(crate) fn reuse_port(&self) -> io::Result<bool> {
        self.get_int(libc::SOL_SOCKET, libc::SO_REUSEPORT)
            .map(|v| v != 0)
    }

    /// One `recv` into `buf`, for tests.
    #[cfg(all(test, unix))]
    pub(crate) fn recv(&self, buf: &mut [mem::MaybeUninit<u8>]) -> io::Result<usize> {
        // SAFETY: `buf` is valid for `buf.len()` bytes of writes.
        let n = unsafe { libc::recv(self.raw(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    /// `SO_REUSEADDR`.
    #[cfg(test)]
    pub(crate) fn reuse_address(&self) -> io::Result<bool> {
        self.get_int(SOL_SOCKET, SO_REUSEADDR).map(|v| v != 0)
    }

    /// `SO_KEEPALIVE` off.
    pub(crate) fn set_keepalive_off(&self) -> io::Result<()> {
        self.set_int(SOL_SOCKET, SO_KEEPALIVE, 0)
    }

    /// `SO_KEEPALIVE` on, with the first probe after `idle` seconds of
    /// quiet, then one every `interval` seconds, the connection dropped
    /// after `retries` unanswered ones. The caller checks the ranges.
    pub(crate) fn set_tcp_keepalive(
        &self,
        idle: u32,
        interval: u32,
        retries: u32,
    ) -> io::Result<()> {
        self.set_int(SOL_SOCKET, SO_KEEPALIVE, 1)?;
        #[cfg(unix)]
        {
            #[cfg(target_vendor = "apple")]
            const IDLE: Int = libc::TCP_KEEPALIVE;
            #[cfg(not(target_vendor = "apple"))]
            const IDLE: Int = libc::TCP_KEEPIDLE;
            self.set_int(IPPROTO_TCP, IDLE, idle as Int)?;
            self.set_int(IPPROTO_TCP, libc::TCP_KEEPINTVL, interval as Int)?;
            self.set_int(IPPROTO_TCP, libc::TCP_KEEPCNT, retries as Int)
        }
        #[cfg(windows)]
        {
            // The timings in milliseconds; `TCP_KEEPIDLE` and
            // `TCP_KEEPINTVL` would take seconds but need Windows 10 1709.
            let mut vals = ws::tcp_keepalive {
                onoff: 1,
                keepalivetime: idle.saturating_mul(1000),
                keepaliveinterval: interval.saturating_mul(1000),
            };
            let mut out = 0;
            // SAFETY: the input is one `tcp_keepalive`, with its length;
            // no output, no overlapped call.
            check(unsafe {
                ws::WSAIoctl(
                    self.raw(),
                    ws::SIO_KEEPALIVE_VALS,
                    (&mut vals as *mut ws::tcp_keepalive).cast(),
                    mem::size_of::<ws::tcp_keepalive>() as u32,
                    std::ptr::null_mut(),
                    0,
                    &mut out,
                    std::ptr::null_mut(),
                    None,
                )
            })?;
            self.set_int(IPPROTO_TCP, ws::TCP_KEEPCNT, retries as Int)
        }
    }

    /// `TCP_USER_TIMEOUT` in milliseconds, 0 for the kernel's default.
    #[cfg(target_os = "linux")]
    pub(crate) fn set_tcp_user_timeout(&self, ms: u32) -> io::Result<()> {
        self.set_int(IPPROTO_TCP, libc::TCP_USER_TIMEOUT, ms as Int)
    }

    /// `SO_BROADCAST`.
    pub(crate) fn set_broadcast(&self, on: bool) -> io::Result<()> {
        self.set_int(SOL_SOCKET, SO_BROADCAST, Int::from(on))
    }

    /// `SO_SNDBUF`.
    #[cfg_attr(
        not(any(feature = "unstable-udp-offload", target_os = "macos", test)),
        allow(dead_code)
    )]
    pub(crate) fn set_send_buffer_size(&self, size: usize) -> io::Result<()> {
        self.set_int(SOL_SOCKET, SO_SNDBUF, size.min(Int::MAX as usize) as Int)
    }

    /// `SO_SNDBUF` as the kernel reports it.
    #[cfg_attr(
        not(any(
            feature = "unstable-udp-offload",
            target_os = "linux",
            target_os = "macos",
            test
        )),
        allow(dead_code)
    )]
    pub(crate) fn send_buffer_size(&self) -> io::Result<usize> {
        self.get_int(SOL_SOCKET, SO_SNDBUF).map(|v| v as usize)
    }

    /// Bytes in the send buffer, as `SO_SNDBUF` counts them (`SIOCOUTQ`).
    #[cfg_attr(
        not(any(feature = "unstable-udp-offload", target_os = "linux", test)),
        allow(dead_code)
    )]
    pub(crate) fn send_queued(&self) -> io::Result<usize> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let mut held: Int = 0;
            // SAFETY: a plain ioctl on our own socket; the kernel writes an
            // int, and `held` is one.
            let r = unsafe { libc::ioctl(self.raw(), libc::TIOCOUTQ, &mut held) };
            check(r).map(|_| held as usize)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        Err(io::ErrorKind::Unsupported.into())
    }

    /// `SO_RCVBUF`.
    #[cfg_attr(not(any(feature = "unstable-udp-offload", test)), allow(dead_code))]
    pub(crate) fn set_recv_buffer_size(&self, size: usize) -> io::Result<()> {
        self.set_int(SOL_SOCKET, SO_RCVBUF, size.min(Int::MAX as usize) as Int)
    }

    /// `SO_RCVBUF` as the kernel reports it.
    #[cfg_attr(not(any(feature = "unstable-udp-offload", test)), allow(dead_code))]
    pub(crate) fn recv_buffer_size(&self) -> io::Result<usize> {
        self.get_int(SOL_SOCKET, SO_RCVBUF).map(|v| v as usize)
    }

    /// `TCP_NODELAY`.
    pub(crate) fn set_tcp_nodelay(&self, on: bool) -> io::Result<()> {
        self.set_int(IPPROTO_TCP, TCP_NODELAY, Int::from(on))
    }

    /// `SO_NOSIGPIPE`: writes to a closed connection fail with `EPIPE`
    /// instead of raising `SIGPIPE`.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub(crate) fn set_nosigpipe(&self, on: bool) -> io::Result<()> {
        self.set_int(libc::SOL_SOCKET, libc::SO_NOSIGPIPE, Int::from(on))
    }
}

/// Winsock's start, made once through the standard library, which starts
/// it the first time it makes a socket.
#[cfg(windows)]
fn init_winsock() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = std::net::UdpSocket::bind("127.0.0.1:0");
    });
}

// The calls, under one name on every system.
#[cfg(unix)]
use libc::{bind, connect, getpeername, getsockname, getsockopt, listen, setsockopt, shutdown};
#[cfg(unix)]
use libc::{
    IPPROTO_TCP, SOL_SOCKET, SO_BROADCAST, SO_KEEPALIVE, SO_RCVBUF, SO_REUSEADDR, SO_SNDBUF,
    SO_TYPE, TCP_NODELAY,
};

#[cfg(windows)]
use ws::{bind, connect, getpeername, getsockname, getsockopt, listen, setsockopt, shutdown};
#[cfg(windows)]
const IPPROTO_TCP: Int = ws::IPPROTO_TCP;
#[cfg(windows)]
const SOL_SOCKET: Int = ws::SOL_SOCKET;
#[cfg(windows)]
const SO_BROADCAST: Int = ws::SO_BROADCAST;
#[cfg(windows)]
const SO_KEEPALIVE: Int = ws::SO_KEEPALIVE;
#[cfg(windows)]
const SO_RCVBUF: Int = ws::SO_RCVBUF;
#[cfg(windows)]
const SO_REUSEADDR: Int = ws::SO_REUSEADDR;
#[cfg(windows)]
const SO_SNDBUF: Int = ws::SO_SNDBUF;
#[cfg(windows)]
const SO_TYPE: Int = ws::SO_TYPE;
#[cfg(windows)]
const TCP_NODELAY: Int = ws::TCP_NODELAY;

// -------------------------------------------------- conversions

#[cfg(unix)]
impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

#[cfg(unix)]
impl AsFd for Socket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.inner.as_fd()
    }
}

#[cfg(unix)]
impl FromRawFd for Socket {
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
        Self {
            // SAFETY: the caller hands over an open descriptor it owns.
            inner: unsafe { OwnedFd::from_raw_fd(fd) },
        }
    }
}

#[cfg(unix)]
impl IntoRawFd for Socket {
    fn into_raw_fd(self) -> RawFd {
        self.inner.into_raw_fd()
    }
}

#[cfg(unix)]
impl From<Socket> for OwnedFd {
    fn from(s: Socket) -> Self {
        s.inner
    }
}

#[cfg(unix)]
impl From<OwnedFd> for Socket {
    fn from(fd: OwnedFd) -> Self {
        Self { inner: fd }
    }
}

/// Blocking reads and writes, for `UnixStream::pair` on Windows.
#[cfg(windows)]
impl io::Read for &Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = buf.len().min(i32::MAX as usize) as i32;
        // SAFETY: `buf` is valid for `len` bytes of writes.
        check(unsafe { ws::recv(self.raw(), buf.as_mut_ptr(), len, 0) }).map(|n| n as usize)
    }
}

#[cfg(windows)]
impl io::Write for &Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len().min(i32::MAX as usize) as i32;
        // SAFETY: `buf` is valid for `len` bytes of reads.
        check(unsafe { ws::send(self.raw(), buf.as_ptr(), len, 0) }).map(|n| n as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The standard library's sockets, taken over.
macro_rules! from_std {
    ($($ty:ty),*) => {$(
        #[cfg(unix)]
        impl From<$ty> for Socket {
            fn from(s: $ty) -> Self {
                Self::from(OwnedFd::from(s))
            }
        }
        #[cfg(windows)]
        impl From<$ty> for Socket {
            fn from(s: $ty) -> Self {
                Self::from(OwnedSocket::from(s))
            }
        }
    )*};
}
from_std!(
    std::net::TcpStream,
    std::net::TcpListener,
    std::net::UdpSocket
);

/// Handed to the standard library's sockets.
macro_rules! into_std {
    ($($ty:ty),*) => {$(
        impl From<Socket> for $ty {
            fn from(s: Socket) -> Self {
                Self::from(s.inner)
            }
        }
    )*};
}
into_std!(
    std::net::TcpStream,
    std::net::TcpListener,
    std::net::UdpSocket
);

#[cfg(windows)]
impl AsRawSocket for Socket {
    fn as_raw_socket(&self) -> RawSocket {
        self.inner.as_raw_socket()
    }
}

#[cfg(windows)]
impl AsSocket for Socket {
    fn as_socket(&self) -> BorrowedSocket<'_> {
        self.inner.as_socket()
    }
}

#[cfg(windows)]
impl FromRawSocket for Socket {
    unsafe fn from_raw_socket(s: RawSocket) -> Self {
        Self {
            // SAFETY: the caller hands over an open socket it owns.
            inner: unsafe { OwnedSocket::from_raw_socket(s) },
        }
    }
}

#[cfg(windows)]
impl IntoRawSocket for Socket {
    fn into_raw_socket(self) -> RawSocket {
        self.inner.into_raw_socket()
    }
}

#[cfg(windows)]
impl From<Socket> for OwnedSocket {
    fn from(s: Socket) -> Self {
        s.inner
    }
}

#[cfg(windows)]
impl From<OwnedSocket> for Socket {
    fn from(s: OwnedSocket) -> Self {
        Self { inner: s }
    }
}

// ------------------------------------------------------------------ borrowed

/// A socket borrowed from a descriptor someone else owns: the calls of
/// [`Socket`] without closing it.
#[cfg_attr(not(any(debug_assertions, feature = "dev", test)), allow(dead_code))]
pub(crate) struct SockRef<'a> {
    sock: ManuallyDrop<Socket>,
    _borrow: std::marker::PhantomData<&'a ()>,
}

impl Deref for SockRef<'_> {
    type Target = Socket;

    fn deref(&self) -> &Socket {
        &self.sock
    }
}

#[cfg(unix)]
impl<'a, T: AsFd> From<&'a T> for SockRef<'a> {
    fn from(fd: &'a T) -> Self {
        let raw = fd.as_fd().as_raw_fd();
        Self {
            // SAFETY: never dropped (`ManuallyDrop`), and lives no longer
            // than the borrow of the descriptor.
            sock: ManuallyDrop::new(unsafe { Socket::from_raw_fd(raw) }),
            _borrow: std::marker::PhantomData,
        }
    }
}

#[cfg(windows)]
impl<'a, T: AsSocket> From<&'a T> for SockRef<'a> {
    fn from(s: &'a T) -> Self {
        let raw = s.as_socket().as_raw_socket();
        Self {
            // SAFETY: as for the Unix descriptor.
            sock: ManuallyDrop::new(unsafe { Socket::from_raw_socket(raw) }),
            _borrow: std::marker::PhantomData,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_addresses_round_trip() {
        for addr in [
            "127.0.0.1:8080",
            "0.0.0.0:0",
            "255.255.255.255:65535",
            "[::1]:443",
            "[fe80::1%3]:9",
            "[2001:db8::42]:53",
        ] {
            let addr: SocketAddr = addr.parse().unwrap();
            assert_eq!(SockAddr::from(addr).as_socket(), Some(addr), "{addr}");
        }
    }

    #[test]
    fn ip_addresses_are_the_bytes_socket2_and_std_make() {
        let v6 = SocketAddrV6::new("2001:db8::42".parse().unwrap(), 53, 0x0001_2345, 7);
        for addr in ["127.0.0.1:8080".parse().unwrap(), SocketAddr::V6(v6)] {
            let ours = SockAddr::from(addr);
            let theirs = socket2::SockAddr::from(addr);
            assert_eq!(ours.len(), theirs.len(), "{addr}");
            let len = ours.len() as usize;
            // SAFETY: both hold `len` initialised bytes.
            let (a, b) = unsafe {
                (
                    std::slice::from_raw_parts(ours.as_ptr().cast::<u8>(), len),
                    std::slice::from_raw_parts(theirs.as_ptr().cast::<u8>(), len),
                )
            };
            assert_eq!(a, b, "{addr}");
            assert_eq!(ours.as_socket(), theirs.as_socket(), "{addr}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot read SO_TYPE")]
    fn a_socket_binds_listens_and_reports_its_address() {
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        sock.set_reuse_address(true).unwrap();
        assert!(sock.reuse_address().unwrap());
        sock.bind(&SockAddr::from(
            "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        ))
        .unwrap();
        sock.listen(16).unwrap();
        let addr = sock.local_addr().unwrap().as_socket().unwrap();
        assert_ne!(addr.port(), 0);
        assert_eq!(sock.r#type().unwrap(), Type::STREAM);
        #[cfg(target_os = "linux")]
        assert!(sock.is_listener().unwrap());

        let client = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        client.set_tcp_nodelay(true).unwrap();
        client.connect(&SockAddr::from(addr)).unwrap();
        assert_eq!(client.peer_addr().unwrap().as_socket(), Some(addr));
        client.shutdown(Shutdown::Write).unwrap();

        let borrowed = SockRef::from(&sock);
        assert_eq!(borrowed.local_addr().unwrap().as_socket(), Some(addr));
        let dup = borrowed.try_clone().unwrap();
        assert_eq!(dup.local_addr().unwrap().as_socket(), Some(addr));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot read SO_TYPE")]
    fn a_udp_socket_is_told_from_others() {
        let is_udp = |domain, ty| Socket::new(domain, ty, None).unwrap().is_udp();
        assert!(is_udp(Domain::IPV4, Type::DGRAM));
        assert!(!is_udp(Domain::IPV4, Type::STREAM));
        assert!(!is_udp(Domain::UNIX, Type::DGRAM));
        assert!(!is_udp(Domain::UNIX, Type::STREAM));
    }

    #[test]
    fn new_sockets_close_on_exec() {
        #[cfg(unix)]
        {
            let sock = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
            // SAFETY: no pointers.
            let flags = unsafe { libc::fcntl(sock.as_raw_fd(), libc::F_GETFD) };
            assert_ne!(flags & libc::FD_CLOEXEC, 0);
            let (a, b) = Socket::pair(Domain::UNIX, Type::STREAM, None).unwrap();
            for s in [&a, &b] {
                // SAFETY: no pointers.
                let flags = unsafe { libc::fcntl(s.as_raw_fd(), libc::F_GETFD) };
                assert_ne!(flags & libc::FD_CLOEXEC, 0);
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot set SO_BROADCAST or the buffer sizes")]
    fn buffer_sizes_and_broadcast() {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        sock.set_broadcast(true).unwrap();
        sock.set_send_buffer_size(64 * 1024).unwrap();
        sock.set_recv_buffer_size(64 * 1024).unwrap();
        assert!(sock.send_buffer_size().unwrap() >= 64 * 1024);
        assert!(sock.recv_buffer_size().unwrap() >= 64 * 1024);
        match sock.send_queued() {
            Ok(held) => assert_eq!(held, 0),
            // gVisor does not know it.
            Err(_) if std::env::var_os("GIONG_TEST_GVISOR").is_some() => {}
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::Unsupported),
        }
        sock.set_nonblocking(true).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unix_addresses() {
        let addr = SockAddr::unix("/tmp/x.sock").unwrap();
        let base = mem::size_of::<libc::sa_family_t>();
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let base = base + 1;
        assert_eq!(addr.len() as usize, base + "/tmp/x.sock".len() + 1);
        assert!(SockAddr::unix("x".repeat(200)).is_err());
        #[cfg(target_os = "linux")]
        {
            let abs = SockAddr::unix(std::ffi::OsStr::new("\0name")).unwrap();
            assert_eq!(abs.len() as usize, base + 5);
        }
    }
}
