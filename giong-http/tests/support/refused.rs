//! An address that refuses connections (also for giong-grpc's tests).

use std::net::SocketAddr;

use socket2::{Domain, Socket, Type};

/// An address on 127.0.0.1 where a connect is refused for as long as the
/// returned socket lives. It is bound but does not listen. The port of a
/// listener closed at once is not refused for certain: another test, or
/// another test binary running at the same time, can get it and answer.
pub fn refused_addr() -> (Option<Socket>, SocketAddr) {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    socket
        .bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    let addr = socket.local_addr().unwrap().as_socket().unwrap();
    // macOS drops a SYN to a socket that is bound but not listening (Linux
    // answers with a reset), so there the port is given back: a closed port
    // is refused, and the short race with another bind is accepted.
    ((!cfg!(target_os = "macos")).then_some(socket), addr)
}
