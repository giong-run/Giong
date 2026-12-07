//! A loopback port that refuses connections, for tests.

use std::net::SocketAddr;

/// A loopback address whose port stays bound, without listening, while the
/// returned socket lives: connections to it are refused on Linux, macOS and
/// Windows, and no other bind (another test's server running in parallel)
/// can take the port. A port bound and freed at once can be given to such a
/// server, which then answers. The socket sets no `SO_REUSEADDR`.
pub(crate) fn refused_port() -> (socket2::Socket, SocketAddr) {
    use socket2::{Domain, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    s.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    let addr = s.local_addr().unwrap().as_socket().unwrap();
    (s, addr)
}
