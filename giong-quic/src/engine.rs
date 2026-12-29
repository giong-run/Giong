//! The engine behind the public API: quinn-proto (`proto`), or, with the
//! `unstable-native-quic` feature and `GIONG_QUIC_ENGINE=native` in the
//! environment, giong's own (`drive`). A value this build has no engine for
//! is refused, so that nobody measures or tests the other one without
//! knowing. Both keep one endpoint per worker
//! and the same handle model: a connection is a slot `h` in its
//! endpoint, a stream a [`Sid`] in its connection.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::mem::forget;
use std::net::{IpAddr, SocketAddr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::task::Waker;
use std::time::Duration;

use bytes::Bytes;
use giong::net::UdpSocket;
use giong::JoinError;

use crate::config::{ClientConfig, ServerConfig};
#[cfg(feature = "unstable-native-quic")]
use crate::drive;
use crate::proto;
use crate::route::Route;

/// A stream as a handle knows it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Sid {
    /// Its number (RFC 9000, section 2.1).
    pub(crate) id: u64,
    /// Its first bytes may have come in 0-RTT data (server), or went out
    /// in it (client). When the server refuses that, the engine forgets the
    /// stream and gives its number out again: the handles no longer touch
    /// anything.
    pub(crate) early: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dir {
    Bi,
    Uni,
}

#[derive(Clone)]
pub(crate) enum Engine {
    Quinn(Rc<proto::Shared>),
    #[cfg(feature = "unstable-native-quic")]
    Native(Rc<drive::Shared>),
}

/// Wakes a task of the application from the endpoint's driver, or from a
/// handle. A waker the application wrote itself may panic: that costs what it
/// was to wake, not the endpoint with all of its connections.
pub(crate) fn wake(waker: Waker) {
    quietly(|| waker.wake());
}

/// Runs `f`, which calls code of the application, for a task that others
/// depend on. `None` if it panicked: the panic hook has reported that. What it
/// panicked with is the application's as well, and may panic when it is
/// dropped; the second time it is leaked.
pub(crate) fn quietly<T>(f: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => Some(value),
        Err(payload) => {
            forget(catch_unwind(AssertUnwindSafe(|| drop(payload))));
            None
        }
    }
}

/// The pause before an endpoint whose driver panicked goes on: one that
/// panics whenever it starts leaves the worker to the others.
const AGAIN_AFTER: Duration = Duration::from_millis(50);

/// What an endpoint's handle holds, and the task that drives the endpoint
/// replaces when it panicked.
pub(crate) type Current = Rc<RefCell<Engine>>;

/// An endpoint that nobody drives yet, and what its driver is to have. The
/// socket is the driver's alone: the handles of a lost connection keep its
/// endpoint, and would keep a socket bound where nobody reads what comes.
pub(crate) type Bound<S> = (Rc<S>, Rc<UdpSocket>, Option<Route>);

/// An endpoint of either engine, for [`start`].
pub(crate) trait Driven: Sized + 'static {
    /// Reads and sends for the endpoint until it is closed and its last
    /// connection is gone.
    fn drive(bound: Bound<Self>) -> impl Future<Output = ()>;

    /// The driver has ended with a panic: nobody reads for this endpoint any
    /// more, or sends what its connections have to say. They are over, and
    /// so is the endpoint. The next one gets `sock` as this one did.
    fn give_up(&self, sock: &UdpSocket);

    /// A new endpoint in the place of this one, which is given up: on the
    /// same socket, with the same configuration.
    fn again(&self, sock: Rc<UdpSocket>) -> Bound<Self>;

    fn engine(sh: Rc<Self>) -> Engine;
}

/// Has a task drive an endpoint, for the handle that gets [`Current`].
///
/// When that task panics, nobody knows what state the endpoint and its
/// connections are in: they are given up, and whoever waits on one is told.
/// The handle, unless it is gone, gets a new endpoint on the same socket: a
/// process that has given up its rights could not bind port 443 again.
pub(crate) fn start<S: Driven>(bound: Bound<S>) -> Current {
    let current = Rc::new(RefCell::new(S::engine(bound.0.clone())));
    let handle = Rc::downgrade(&current);
    let mut driven = Rc::downgrade(&bound.0);
    let sock = bound.1.clone();
    let mut driver = giong::spawn(S::drive(bound));
    // The runtime catches a panic of the driver's as it does any task's: a
    // task that waits for it costs nothing while all is well.
    giong::spawn(async move {
        while let Err(JoinError::Panic(panic)) = driver.await {
            quietly(|| drop(panic));
            // Gone if nobody has a handle, of a connection or a stream either.
            let Some(sh) = driven.upgrade() else { return };
            sh.give_up(&sock);
            let Some(handle) = handle.upgrade() else {
                return;
            };
            let next = sh.again(sock.clone());
            handle.replace(S::engine(next.0.clone()));
            driven = Rc::downgrade(&next.0);
            drop((sh, handle));
            giong::time::sleep(AGAIN_AFTER).await;
            driver = giong::spawn(S::drive(next));
        }
    });
    current
}

/// Whether endpoints bound now get the native engine.
pub(crate) fn native() -> io::Result<bool> {
    asks_for_native(std::env::var_os("GIONG_QUIC_ENGINE").as_deref())
}

/// What `GIONG_QUIC_ENGINE` says, refused with `GIONG-E3601` when this
/// build has no such engine.
fn asks_for_native(value: Option<&OsStr>) -> io::Result<bool> {
    match value.map(OsStr::to_str) {
        None | Some(Some("" | "quinn")) => Ok(false),
        Some(Some("native")) if cfg!(feature = "unstable-native-quic") => Ok(true),
        Some(Some("native")) => Err(crate::error::config(
            "GIONG_QUIC_ENGINE=native, and this build has no native engine",
            "enable giong-quic's feature `unstable-native-quic`, or unset GIONG_QUIC_ENGINE",
        )),
        Some(_) => Err(crate::error::config(
            "GIONG_QUIC_ENGINE names no engine",
            "set it to `native` or `quinn`, or unset it",
        )),
    }
}

/// The address `to` as a socket bound to `local` knows it. One bound to
/// IPv6 has the IPv4 peers mapped into IPv6 (`::ffff:192.0.2.1`): macOS and
/// Windows send to no other form, and Linux does, but what the server
/// answers comes from the mapped address on every system, and a client
/// takes nothing from an address it did not connect to. An address the
/// socket cannot send to is refused here: the drivers take a send that
/// fails for a lost packet, so that the handshake's timeout would say it.
fn reach(local: SocketAddr, to: SocketAddr) -> io::Result<SocketAddr> {
    let ip = to.ip().to_canonical();
    if ip.is_unspecified() {
        // Nobody's: the engine refuses it.
        return Ok(SocketAddr::new(ip, to.port()));
    }
    let reaches = match local.ip().to_canonical() {
        IpAddr::V4(_) => ip.is_ipv4(),
        // Bound to all of IPv6 it has IPv4 too, but for Windows, where a
        // socket has to ask for it (IPV6_V6ONLY); bound to one address of
        // IPv6 it has not.
        IpAddr::V6(at) => ip.is_ipv6() || (at.is_unspecified() && !cfg!(windows)),
    };
    if !reaches {
        return Err(crate::error::other_family(local, to));
    }
    Ok(match ip {
        IpAddr::V4(ip) if local.is_ipv6() => SocketAddr::new(ip.to_ipv6_mapped().into(), to.port()),
        IpAddr::V4(_) => SocketAddr::new(ip, to.port()),
        // As it came, with its scope.
        IpAddr::V6(_) => to,
    })
}

/// Runs `$e` with `$sh` bound to whichever engine `$self` is.
macro_rules! each {
    ($self:expr, $sh:ident => $e:expr) => {
        match $self {
            Engine::Quinn($sh) => $e,
            #[cfg(feature = "unstable-native-quic")]
            Engine::Native($sh) => $e,
        }
    };
}

impl Engine {
    /// Binds a server endpoint with `config`, a client's without.
    pub(crate) fn bind(addr: SocketAddr, config: Option<&ServerConfig>) -> io::Result<Current> {
        if native()? {
            #[cfg(feature = "unstable-native-quic")]
            return Ok(start(drive::bind(addr, config)?));
        }
        Ok(start(proto::bind(addr, config)?))
    }

    /// Whether both are the same endpoint.
    pub(crate) fn is(&self, other: &Self) -> bool {
        match (self, other) {
            (Engine::Quinn(a), Engine::Quinn(b)) => Rc::ptr_eq(a, b),
            #[cfg(feature = "unstable-native-quic")]
            (Engine::Native(a), Engine::Native(b)) => Rc::ptr_eq(a, b),
            #[cfg(feature = "unstable-native-quic")]
            _ => false,
        }
    }

    pub(crate) fn local_addr(&self) -> io::Result<SocketAddr> {
        each!(self, sh => sh.local_addr())
    }

    pub(crate) fn close(&self) {
        each!(self, sh => sh.close())
    }

    pub(crate) async fn accept(&self) -> Option<usize> {
        each!(self, sh => sh.accept().await)
    }

    pub(crate) async fn connect(
        &self,
        config: &ClientConfig,
        to: SocketAddr,
        name: &str,
        early: bool,
    ) -> io::Result<usize> {
        let to = reach(self.local_addr()?, to)?;
        match self {
            Engine::Quinn(sh) => sh.connect(config.to_proto()?, to, name, early).await,
            #[cfg(feature = "unstable-native-quic")]
            Engine::Native(sh) => sh.connect(config, to, name, early).await,
        }
    }

    pub(crate) fn connections(&self) -> usize {
        each!(self, sh => sh.connections())
    }

    pub(crate) fn remote_addr(&self, h: usize) -> SocketAddr {
        each!(self, sh => sh.remote_addr(h))
    }

    pub(crate) fn stats(&self, h: usize) -> crate::ConnectionStats {
        each!(self, sh => sh.stats(h))
    }

    pub(crate) async fn handshake(&self, h: usize) -> io::Result<bool> {
        each!(self, sh => sh.handshake(h).await)
    }

    pub(crate) async fn stream(&self, h: usize, open: bool, dir: Dir) -> io::Result<Sid> {
        match self {
            Engine::Quinn(sh) => {
                let dir = match dir {
                    Dir::Bi => quinn_proto::Dir::Bi,
                    Dir::Uni => quinn_proto::Dir::Uni,
                };
                sh.stream(h, open, dir).await
            }
            #[cfg(feature = "unstable-native-quic")]
            Engine::Native(sh) => sh.stream(h, open, dir).await,
        }
    }

    pub(crate) async fn read(&self, h: usize, s: Sid) -> io::Result<Option<Bytes>> {
        each!(self, sh => sh.read(h, s).await)
    }

    pub(crate) async fn write(&self, h: usize, s: Sid, data: &[u8]) -> io::Result<()> {
        each!(self, sh => sh.write(h, s, data).await)
    }

    pub(crate) async fn write_chunk(&self, h: usize, s: Sid, data: Bytes) -> io::Result<()> {
        each!(self, sh => sh.write_chunk(h, s, data).await)
    }

    pub(crate) async fn stopped(&self, h: usize, s: Sid, reset: bool) -> io::Result<u64> {
        match self {
            Engine::Quinn(sh) => sh.stopped(h, s, reset).await,
            #[cfg(feature = "unstable-native-quic")]
            Engine::Native(sh) => sh.stopped(h, s).await,
        }
    }

    pub(crate) async fn acknowledged(&self, h: usize, s: Sid, reset: bool) -> io::Result<()> {
        each!(self, sh => sh.acknowledged(h, s, reset).await)
    }

    pub(crate) fn finish(&self, h: usize, s: Sid) -> io::Result<()> {
        each!(self, sh => sh.finish(h, s))
    }

    pub(crate) fn set_priority(&self, h: usize, s: Sid, priority: i32) {
        each!(self, sh => sh.set_priority(h, s, priority))
    }

    pub(crate) fn set_priority_of(&self, h: usize, id: u64, priority: i32) -> bool {
        each!(self, sh => sh.set_priority_of(h, id, priority))
    }

    pub(crate) fn sent(&self, h: usize, s: Sid) {
        each!(self, sh => sh.sent(h, s))
    }

    pub(crate) async fn flushed(&self, h: usize) {
        each!(self, sh => sh.flushed(h).await)
    }

    pub(crate) fn reset(&self, h: usize, s: Sid, code: u32) {
        each!(self, sh => sh.reset(h, s, code))
    }

    pub(crate) fn stop(&self, h: usize, s: Sid, code: u32) {
        each!(self, sh => sh.stop(h, s, code))
    }

    pub(crate) fn close_conn(&self, h: usize, code: u32, reason: &[u8]) {
        each!(self, sh => sh.close_conn(h, code, reason))
    }

    pub(crate) fn release(&self, h: usize) {
        each!(self, sh => sh.release(h))
    }

    pub(crate) fn forget_stream(&self, h: usize, s: Sid, write: bool) {
        each!(self, sh => sh.forget_stream(h, s, write))
    }
}

/// Connections put away with their handles.
#[cfg_attr(not(feature = "unstable-native-quic"), allow(unused_variables))]
impl Engine {
    /// Whether [`park`](Self::park) can be asked for. Not of quinn-proto: it
    /// keeps nearly all that a silent connection holds, too much for the rest
    /// to be worth the way there and back.
    pub(crate) fn can_park(&self) -> bool {
        !matches!(self, Engine::Quinn(_))
    }

    pub(crate) fn park(&self, h: usize, waker: &std::task::Waker) {
        match self {
            Engine::Quinn(_) => unreachable!("it cannot park"),
            #[cfg(feature = "unstable-native-quic")]
            Engine::Native(sh) => sh.park(h, waker),
        }
    }

    pub(crate) fn unpark(&self, h: usize, streams: impl Iterator<Item = u64>) {
        match self {
            Engine::Quinn(_) => unreachable!("it cannot park"),
            #[cfg(feature = "unstable-native-quic")]
            Engine::Native(sh) => sh.unpark(h, streams),
        }
    }

    pub(crate) fn abandon(&self, h: usize) {
        match self {
            Engine::Quinn(_) => unreachable!("it cannot park"),
            #[cfg(feature = "unstable-native-quic")]
            Engine::Native(sh) => sh.abandon(h),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::{pin, Pin};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::task::Context;

    use giong::error::Code;

    use super::*;
    use crate::common::panics::{Panics, Payload};
    use crate::common::slow;
    use crate::{Endpoint, TransportConfig};

    /// What needs no IPv6 on the machine; `tests/parity.rs` connects.
    #[test]
    fn a_peer_is_known_by_the_address_family_of_the_socket() {
        let at = |s: &str| s.parse::<SocketAddr>().unwrap();
        let reach = |local, to| reach(at(local), at(to));
        let (v4, v6, mapped) = ("0.0.0.0:1", "[::]:1", "[::ffff:192.0.2.9]:1");
        for (local, to, known) in [
            (v4, "192.0.2.1:443", "192.0.2.1:443"),
            (v4, "[::ffff:192.0.2.1]:443", "192.0.2.1:443"),
            (v6, "[fe80::1%7]:443", "[fe80::1%7]:443"),
            ("[2001:db8::1]:1", "[2001:db8::2]:443", "[2001:db8::2]:443"),
            // An IPv4 address, written as IPv6 has it.
            (mapped, "192.0.2.1:443", "[::ffff:192.0.2.1]:443"),
            // Nobody's: refused as such, not for its family.
            (v4, "[::]:443", "[::]:443"),
            (v6, "0.0.0.0:443", "0.0.0.0:443"),
            (v6, "[::ffff:0.0.0.0]:443", "0.0.0.0:443"),
        ] {
            assert_eq!(reach(local, to).unwrap(), at(known), "{to} from {local}");
        }
        for (local, to) in [
            (v4, "[2001:db8::1]:443"),
            (mapped, "[2001:db8::1]:443"),
            // Bound to one IPv6 address, a socket sends to no IPv4 one.
            ("[2001:db8::1]:1", "192.0.2.1:443"),
            ("[2001:db8::1]:1", "[::ffff:192.0.2.1]:443"),
        ] {
            let e = reach(local, to).expect_err(local).to_string();
            assert!(e.contains("GIONG-E3602"), "{e}");
            assert!(e.contains("bind the client endpoint"), "{e}");
        }
        // All of IPv6 has IPv4 in it, but not on Windows.
        let known = (!cfg!(windows)).then(|| at("[::ffff:192.0.2.1]:443"));
        for to in ["192.0.2.1:443", "[::ffff:192.0.2.1]:443"] {
            assert_eq!(reach(v6, to).ok(), known, "{to}");
        }
    }

    #[test]
    fn an_engine_this_build_does_not_have_is_refused() {
        let ask = |v: &str| asks_for_native(Some(OsStr::new(v)));
        assert!(!asks_for_native(None).unwrap());
        assert!(!ask("").unwrap());
        assert!(!ask("quinn").unwrap());
        if cfg!(feature = "unstable-native-quic") {
            assert!(ask("native").unwrap());
        } else {
            let e = ask("native").unwrap_err();
            assert!(e.to_string().contains("unstable-native-quic"), "{e}");
        }
        let e = ask("Native").unwrap_err();
        assert!(e.to_string().contains("GIONG-E3601"), "{e}");
    }

    /// Runs `test` with a server that echoes streams and a client, of each
    /// engine in turn.
    fn on_each_engine<F: Future>(test: impl Fn(Rc<Endpoint>, Endpoint, ClientConfig) -> F) {
        on_each_engine_unserved(|server, client, config| {
            let accepts = server.clone();
            giong::spawn(async move {
                while let Some(conn) = accepts.accept().await {
                    giong::spawn(async move {
                        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                            let data = recv.read_to_end(64).await.unwrap();
                            send.write_all(&data).await.unwrap();
                            send.finish().unwrap();
                        }
                    });
                }
            });
            test(server, client, config)
        });
    }

    /// The same with a server whose connections nobody accepts.
    fn on_each_engine_unserved<F: Future>(
        test: impl Fn(Rc<Endpoint>, Endpoint, ClientConfig) -> F,
    ) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let (pem, key) = (cert.cert.pem(), cert.key_pair.serialize_pem());
        let server = ServerConfig::from_pem(pem.as_bytes(), key.as_bytes()).unwrap();
        let server = server.alpn(&[b"t"]);
        let client = ClientConfig::with_root_pem(pem.as_bytes()).unwrap();
        let client = client.alpn(&[b"t"]);
        let any = "127.0.0.1:0".parse().unwrap();
        type Bind = fn(SocketAddr, Option<&ServerConfig>) -> io::Result<Current>;
        let engines: &[Bind] = &[
            |addr, server| Ok(start(proto::bind(addr, server)?)),
            #[cfg(feature = "unstable-native-quic")]
            |addr, server| Ok(start(drive::bind(addr, server)?)),
        ];
        for bind in engines {
            giong::block_on(async {
                let sh = bind(any, Some(&server)).unwrap();
                let server = Rc::new(Endpoint { sh });
                let sh = bind(any, None).unwrap();
                test(server, Endpoint { sh }, client.clone()).await;
            });
        }
    }

    async fn soon<F: Future>(wait: F) -> F::Output {
        let wait = giong::time::timeout(Duration::from_secs(20), wait);
        wait.await.expect("it waits for good")
    }

    /// Has the server echo `data` on a stream of its own.
    async fn echo(conn: &crate::Connection, data: &[u8]) -> io::Result<()> {
        let (mut send, mut recv) = conn.open_bi().await?;
        send.write_all(data).await?;
        send.finish()?;
        assert_eq!(recv.read_to_end(64).await?, data);
        Ok(())
    }

    #[test]
    fn a_driver_that_panics_leaves_nobody_waiting() {
        on_each_engine(|server, client, config| async move {
            let to = server.local_addr().unwrap();
            let conn = Rc::new(client.connect(to, "localhost", &config).await.unwrap());
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"half").await.unwrap();
            let reads = giong::spawn(async move { recv.read().await });
            let accepts = giong::spawn({
                let conn = conn.clone();
                async move { conn.accept_uni().await.map(drop) }
            });
            giong::yield_now().await;
            // Nobody answers there.
            let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let silent = silent.local_addr().unwrap();
            let mut connects = pin!(client.connect(silent, "localhost", &config));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(connects.as_mut().poll(&mut cx).is_pending());
            each!(&client.engine(), sh => sh.break_driver());
            let lost = [
                soon(reads).await.unwrap().unwrap_err(),
                soon(accepts).await.unwrap().unwrap_err(),
                soon(conn.open_bi()).await.map(drop).unwrap_err(),
                // Nobody sends it, however little it is.
                soon(send.write_all(b"x")).await.unwrap_err(),
            ];
            for e in lost {
                assert_eq!(giong::error::code(&e), Some(Code::QuicConnectionLost));
                assert!(e.to_string().contains("panicked"), "{e}");
                assert!(e.to_string().contains("connect again"), "{e}");
            }
            let refused = soon(connects).await.map(drop).unwrap_err();
            assert_eq!(giong::error::code(&refused), Some(Code::QuicConnect));
            assert!(refused.to_string().contains("connect again"), "{refused}");
        });
    }

    /// A client connects again, and the server's address is served again:
    /// after every panic, on the same sockets, and with nobody's help.
    #[test]
    fn an_endpoint_whose_driver_panics_goes_on() {
        on_each_engine(|server, client, config| async move {
            let to = server.local_addr().unwrap();
            let from = client.local_addr().unwrap();
            let connect = || client.connect(to, "localhost", &config);
            for _ in 0..2 {
                let conn = soon(connect()).await.unwrap();
                soon(echo(&conn, b"before")).await.unwrap();
                each!(&client.engine(), sh => sh.break_driver());
                soon(conn.accept_uni()).await.map(drop).unwrap_err();
                let conn = soon(connect()).await.unwrap();
                soon(echo(&conn, b"the client's")).await.unwrap();
                assert_eq!(client.local_addr().unwrap(), from);
                assert_eq!(client.connections(), 1);

                each!(&server.engine(), sh => sh.break_driver());
                // The server does not know the connection any more, and says
                // so: the client need not wait until it times out.
                let e = async {
                    loop {
                        if let Err(e) = echo(&conn, b"lost").await {
                            break e;
                        }
                    }
                };
                let e = soon(e).await;
                assert_eq!(giong::error::code(&e), Some(Code::QuicConnectionLost));
                let conn = soon(connect()).await.unwrap();
                soon(echo(&conn, b"the server's")).await.unwrap();
                assert_eq!(server.local_addr().unwrap(), to);
                assert_eq!(server.connections(), 1);
            }
        });
    }

    /// quinn-proto writes `tracing` events, and does so as a connection is given
    /// up, too. A subscriber that panics each time, as one does whose lock is
    /// poisoned, keeps nobody from being told, nor the endpoint from going on.
    #[test]
    fn a_subscriber_that_panics_leaves_nobody_waiting() {
        struct Subscriber;
        impl tracing::Subscriber for Subscriber {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, _: &tracing::Event<'_>) {
                panic!("the subscriber panics, as the test asks");
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }
        on_each_engine_unserved(|server, client, config| async move {
            let to = server.local_addr().unwrap();
            let connect = || client.connect(to, "localhost", &config);
            let conns = [
                soon(connect()).await.unwrap(),
                soon(connect()).await.unwrap(),
            ];
            let waits =
                conns.map(|conn| giong::spawn(async move { conn.accept_uni().await.map(drop) }));
            giong::yield_now().await;
            let panics = tracing::subscriber::set_default(Subscriber);
            each!(&client.engine(), sh => sh.break_driver());
            for wait in waits {
                soon(wait).await.unwrap().unwrap_err();
            }
            drop(panics);
            soon(connect()).await.unwrap();
        });
    }

    /// Whoever holds on to a lost connection keeps that one, and not the
    /// others that its endpoint had. (Their places in the endpoint's table stay
    /// until the last handle goes: 6.5 KB each with quinn-proto, under 400
    /// bytes with the native engine.)
    #[test]
    fn a_handle_of_a_lost_connection_keeps_no_other() {
        on_each_engine(|server, client, config| async move {
            let to = server.local_addr().unwrap();
            let mut conns = Vec::new();
            for _ in 0..3 {
                let conn = soon(client.connect(to, "localhost", &config))
                    .await
                    .unwrap();
                soon(echo(&conn, b"open")).await.unwrap();
                conns.push(conn);
            }
            let (send, mut recv) = conns[0].open_bi().await.unwrap();
            let (lost, lost_server) = (client.engine(), server.engine());
            // Without a handle when the panic comes, and the driver has not
            // seen that yet.
            drop(conns.pop());
            each!(&lost, sh => sh.break_driver());
            soon(recv.read()).await.unwrap_err();
            assert_eq!(lost.connections(), 2);
            drop(conns.pop());
            assert_eq!(lost.connections(), 1);
            // The halves of a stream are handles as well.
            drop(conns.pop());
            soon(recv.read()).await.unwrap_err();
            drop(recv);
            assert_eq!(lost.connections(), 1);
            drop(send);
            assert_eq!(lost.connections(), 0);

            // The tasks of the server end with the error, and each lets go
            // of its own.
            each!(&lost_server, sh => sh.break_driver());
            let freed = async {
                while lost_server.connections() > 0 {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
            };
            soon(freed).await;
        });
    }

    /// A connection that nobody had accepted when the driver panicked is lost
    /// like the others, and freed: `accept` gives the next one that comes.
    #[test]
    fn a_connection_nobody_accepted_is_lost_with_its_driver() {
        on_each_engine_unserved(|server, client, config| async move {
            let to = server.local_addr().unwrap();
            let lost = server.engine();
            let there = Panics::wait(pin!(server.accept()));
            let _conn = soon(client.connect(to, "localhost", &config))
                .await
                .unwrap();
            soon(there.called()).await;
            assert_eq!(lost.connections(), 1);
            each!(&lost, sh => sh.break_driver());
            let next = async {
                while server.engine().is(&lost) {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
                let next = client.connect(to, "localhost", &config).await.unwrap();
                next.open_uni()
                    .await
                    .unwrap()
                    .write_all(b"x")
                    .await
                    .unwrap();
                next
            };
            let _next = soon(next).await;
            let accepted = soon(server.accept()).await.unwrap();
            soon(accepted.accept_uni()).await.unwrap();
            assert_eq!(lost.connections(), 0);
        });
    }

    /// A connection put away with its handles is one of the endpoint's all the
    /// same. That the driver panicked is news for whoever put it away, and a
    /// panic of the waker that tells of news costs nobody else.
    #[test]
    fn a_connection_put_away_is_lost_with_its_driver() {
        on_each_engine_unserved(|server, client, config| async move {
            if !server.can_park() {
                return;
            }
            let to = server.local_addr().unwrap();
            let put_away = |conn: crate::Connection, send, mut recv: crate::RecvStream| {
                let panics = Arc::new(Panics::default());
                let waker = Waker::from(panics.clone());
                let cx = &mut Context::from_waker(&waker);
                assert!(pin!(conn.accept_bi()).poll(cx).is_pending());
                assert!(pin!(conn.accept_uni()).poll(cx).is_pending());
                assert!(pin!(recv.read()).poll(cx).is_pending());
                (conn.park(send, [recv], &waker), panics)
            };
            let (mut ours, mut theirs) = (Vec::new(), Vec::new());
            for _ in 0..3 {
                let conn = soon(client.connect(to, "localhost", &config)).await;
                let conn = conn.unwrap();
                let accepted = soon(server.accept()).await.unwrap();
                let (mut up, down) = conn.open_bi().await.unwrap();
                up.write_all(b"one").await.unwrap();
                let (send, mut recv) = soon(accepted.accept_bi()).await.unwrap();
                assert_eq!(soon(recv.read()).await.unwrap().unwrap(), "one");
                let ids = (send.id(), recv.id());
                theirs.push((put_away(accepted, send, recv), ids));
                ours.push((conn, up, down));
            }

            // News for the first alone.
            ours[0].1.write_all(b"two").await.unwrap();
            let ((parked, panics), ids) = theirs.remove(0);
            soon(panics.called()).await;
            let (conn, send, mut recv) = parked.unpark(ids.0, &[ids.1]);
            let mut recv = recv.pop().unwrap();
            assert_eq!(soon(recv.read()).await.unwrap().unwrap(), "two");
            theirs.push((put_away(conn, send, recv), ids));

            let lost = server.engine();
            each!(&lost, sh => sh.break_driver());
            for ((_, panics), _) in &theirs {
                soon(panics.called()).await;
            }
            assert_eq!(lost.connections(), 3);
            let ((parked, _), ids) = theirs.remove(0);
            let (conn, mut send, mut recv) = parked.unpark(ids.0, &[ids.1]);
            for e in [
                soon(conn.accept_bi()).await.map(drop).unwrap_err(),
                soon(recv[0].read()).await.unwrap_err(),
                soon(send.write_all(b"x")).await.unwrap_err(),
            ] {
                assert!(e.to_string().contains("panicked"), "{e}");
            }
            drop((conn, send, recv));
            assert_eq!(lost.connections(), 2);
            // As the others let go of theirs: without taking them up again.
            drop(theirs);
            assert_eq!(lost.connections(), 0);
        });
    }

    /// Has `wait` wait with a waker that panics, and `event` end the wait.
    async fn called<T>(wait: Pin<&mut impl Future>, event: impl Future<Output = T>) -> T {
        let panics = Panics::wait(wait);
        let got = soon(event).await;
        soon(panics.called()).await;
        got
    }

    /// The driver wakes whoever waits. A waker that the application wrote
    /// itself may panic, and so may what it panics with, when that is dropped:
    /// no matter of the endpoint's, whatever it was to tell of.
    #[test]
    fn a_waker_that_panics_costs_no_connection() {
        on_each_engine_unserved(|server, client, config| async move {
            let to = server.local_addr().unwrap();
            // Little of what is written is kept here.
            let little = TransportConfig::default().windows(1 << 16, 1 << 16);
            let config = config.transport(little.max_streams(1, 1));
            let connect = || async { client.connect(to, "localhost", &config).await.unwrap() };
            let mut accept = pin!(server.accept());
            let ours = called(accept.as_mut(), connect()).await;
            let theirs = soon(accept).await.unwrap();
            let mut connects = pin!(connect());
            let other = called(connects.as_mut(), server.accept()).await.unwrap();
            let same = soon(connects).await;

            let mut accept = pin!(theirs.accept_bi());
            let asks = async {
                let (mut asks, answer) = ours.open_bi().await.unwrap();
                asks.write_all(b"a request").await.unwrap();
                (asks, answer)
            };
            let (mut asks, mut answer) = called(accept.as_mut(), asks).await;
            let (mut answers, mut asked) = soon(accept).await.unwrap();
            let mut accept = pin!(theirs.accept_uni());
            let more = async {
                let mut more = ours.open_uni().await.unwrap();
                more.write_all(b"more").await.unwrap();
                more
            };
            let _more = called(accept.as_mut(), more).await;
            soon(accept).await.unwrap();

            {
                let mut read = pin!(answer.read());
                called(read.as_mut(), async {
                    answers.write_all(b"an answer").await.unwrap();
                })
                .await;
                assert_eq!(soon(read).await.unwrap().unwrap(), "an answer");
            }
            let much = vec![0; 1 << 20];
            called(pin!(asks.write_all(&much)), async {
                let mut left = 1 << 16;
                while left > 0 {
                    let some = asked.read().await.unwrap().unwrap();
                    left -= some.len().min(left);
                }
            })
            .await;
            let mut read = pin!(asked.read_to_end(much.len()));
            assert!(read
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending());
            asks.finish().unwrap();
            let mut acknowledged = pin!(asks.acknowledged());
            let mut flushed = pin!(ours.flushed());
            called(acknowledged.as_mut(), async {
                called(flushed.as_mut(), read).await.unwrap();
            })
            .await;
            soon(acknowledged).await.unwrap();

            let mut read = pin!(answer.read());
            called(read.as_mut(), async { answers.reset(7) }).await;
            soon(read).await.unwrap_err();
            let (mut asks, _answer) = soon(ours.open_bi()).await.unwrap();
            asks.write_all(b"x").await.unwrap();
            let (_answers, mut asked) = soon(theirs.accept_bi()).await.unwrap();
            {
                let mut stopped = pin!(asks.stopped());
                called(stopped.as_mut(), async { asked.stop(9) }).await;
                assert_eq!(soon(stopped).await.unwrap(), 9);
            }

            let mut one = soon(theirs.open_uni()).await.unwrap();
            one.write_all(b"one").await.unwrap();
            let mut opens = pin!(theirs.open_uni());
            let takes = async {
                one.finish().unwrap();
                let mut one = ours.accept_uni().await.unwrap();
                one.read_to_end(3).await.unwrap()
            };
            assert_eq!(called(opens.as_mut(), takes).await, b"one");
            let mut two = soon(opens).await.unwrap();
            two.write_all(b"two").await.unwrap();
            two.reset(2);
            let mut acknowledged = pin!(two.acknowledged());
            called(acknowledged.as_mut(), async {}).await;
            soon(acknowledged).await.unwrap();

            let mut stream = soon(same.open_uni()).await.unwrap();
            stream.write_all(b"goes on").await.unwrap();
            let mut stream = soon(other.accept_uni()).await.unwrap();
            assert_eq!(soon(stream.read()).await.unwrap().unwrap(), "goes on");
        });
    }

    /// Nor does it keep others that wait for the same from being told that the
    /// connection is over, the endpoint's driver has panicked, or the endpoint
    /// is closed.
    #[test]
    fn wakers_that_panic_leave_a_lost_connection_lost() {
        on_each_engine_unserved(|server, client, config| async move {
            let to = server.local_addr().unwrap();
            for driver in [false, true] {
                let connect = || client.connect(to, "localhost", &config);
                let theirs = soon(connect()).await.unwrap();
                let ours = soon(server.accept()).await.unwrap();
                let (mut asks, mut answer) = soon(ours.open_bi()).await.unwrap();
                let (mut stops, _) = soon(ours.open_bi()).await.unwrap();
                let mut ends = soon(ours.open_uni()).await.unwrap();
                soon(ends.write_all(b"flushed")).await.unwrap();
                ends.finish().unwrap();
                let much = vec![0; 32 << 20];
                let waits = [
                    Panics::wait(pin!(asks.write_all(&much))),
                    Panics::wait(pin!(answer.read())),
                    Panics::wait(pin!(stops.stopped())),
                    Panics::wait(pin!(ours.flushed())),
                    Panics::wait(pin!(ours.accept_bi())),
                    Panics::wait(pin!(ours.accept_uni())),
                ];
                let mut accept = pin!(server.accept());
                if driver {
                    called(accept.as_mut(), async {
                        each!(&server.engine(), sh => sh.break_driver());
                    })
                    .await;
                } else {
                    theirs.close(1, b"");
                }
                for panics in waits {
                    soon(panics.called()).await;
                }
                soon(asks.write_all(b"x")).await.unwrap_err();
                let next = soon(connect()).await.unwrap();
                let mut sends = soon(next.open_uni()).await.unwrap();
                sends.write_all(b"goes on").await.unwrap();
                let mut reads = soon(accept).await.unwrap().accept_uni().await.unwrap();
                assert_eq!(soon(reads.read()).await.unwrap().unwrap(), "goes on");
            }
            let panics = Panics::wait(pin!(server.accept()));
            let closes = giong::spawn(async move { drop(server) });
            assert!(soon(closes).await.is_ok());
            soon(panics.called()).await;
        });
    }

    /// Bytes that the application owns are dropped once the peer has them,
    /// by the driver. When that panics, so may what it panicked with.
    #[test]
    fn an_endpoint_goes_on_whatever_its_driver_panicked_with() {
        struct Owner;
        impl AsRef<[u8]> for Owner {
            fn as_ref(&self) -> &[u8] {
                b"owned"
            }
        }
        impl Drop for Owner {
            fn drop(&mut self) {
                std::panic::panic_any(Payload);
            }
        }
        on_each_engine(|server, client, config| async move {
            let to = server.local_addr().unwrap();
            let conn = client.connect(to, "localhost", &config).await.unwrap();
            let mut send = conn.open_uni().await.unwrap();
            let owned = bytes::Bytes::from_owner(Owner);
            soon(send.write_chunk(owned)).await.unwrap();
            let e = soon(conn.accept_uni()).await.map(drop).unwrap_err();
            assert!(e.to_string().contains("panicked"), "{e}");
            let conn = soon(client.connect(to, "localhost", &config)).await;
            soon(echo(&conn.unwrap(), b"goes on")).await.unwrap();
        });
    }

    /// What goes with a connection may be the application's, as the last of
    /// its TLS configuration, the waker of a task that has given up or bytes
    /// that the peer does not have yet, and panic when it is dropped.
    #[test]
    fn a_panic_in_a_drop_costs_no_other_connection() {
        #[derive(Debug)]
        struct Drops(Arc<AtomicBool>);
        impl rustls::KeyLog for Drops {
            fn log(&self, _: &str, _: &[u8], _: &[u8]) {}
        }
        impl std::task::Wake for Drops {
            fn wake(self: Arc<Self>) {
                drop(self);
            }
        }
        struct Owner {
            _drops: Arc<Drops>,
        }
        impl AsRef<[u8]> for Owner {
            fn as_ref(&self) -> &[u8] {
                b"owned"
            }
        }
        impl Drop for Drops {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
                panic!("what the application gave panics as it is dropped");
            }
        }
        on_each_engine(|server, client, config| async move {
            let to = server.local_addr().unwrap();
            let stays = client.connect(to, "localhost", &config).await.unwrap();
            for what in ["tls", "waker", "bytes"] {
                let dropped = Arc::new(AtomicBool::new(false));
                let drops = Arc::new(Drops(dropped.clone()));
                let mut config = config.clone();
                if what == "tls" {
                    let mut tls = (*config.tls).clone();
                    tls.key_log = drops.clone();
                    config.tls = Arc::new(tls);
                }
                let goes = client.connect(to, "localhost", &config).await.unwrap();
                if what == "waker" {
                    let waker = Waker::from(drops.clone());
                    let accept = pin!(goes.accept_uni());
                    assert!(accept.poll(&mut Context::from_waker(&waker)).is_pending());
                }
                if what == "bytes" {
                    let mut send = goes.open_uni().await.unwrap();
                    let _drops = drops.clone();
                    let owned = Bytes::from_owner(Owner { _drops });
                    send.write_chunk(owned).await.unwrap();
                    send.finish().unwrap();
                }
                drop((config, drops, goes));
                let gone = async {
                    while !dropped.load(Ordering::Relaxed) || client.connections() > 1 {
                        giong::time::sleep(Duration::from_millis(1)).await;
                    }
                };
                soon(gone).await;
                soon(echo(&stays, b"goes on")).await.unwrap();
            }
        });
    }

    /// The handles of a lost connection keep its endpoint, and not the socket:
    /// it would still get its share of the clients that come to the address,
    /// and nobody would read what they send.
    #[test]
    fn a_lost_connection_keeps_no_socket() {
        async fn lost<S: Driven>(bound: Bound<S>, to: SocketAddr, config: &ClientConfig) {
            let socket = Rc::downgrade(&bound.1);
            let client = Endpoint { sh: start(bound) };
            let conn = soon(client.connect(to, "localhost", config)).await.unwrap();
            each!(&client.engine(), sh => sh.break_driver());
            soon(conn.accept_uni()).await.map(drop).unwrap_err();
            assert!(socket.upgrade().is_some(), "the endpoint goes on with it");
            drop(client);
            let closed = async {
                while socket.upgrade().is_some() {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
            };
            soon(closed).await;
            drop(conn);
        }
        on_each_engine_unserved(|server, client, config| async move {
            let any = "127.0.0.1:0".parse().unwrap();
            let to = server.local_addr().unwrap();
            match client.engine() {
                Engine::Quinn(_) => lost(proto::bind(any, None).unwrap(), to, &config).await,
                #[cfg(feature = "unstable-native-quic")]
                Engine::Native(_) => lost(drive::bind(any, None).unwrap(), to, &config).await,
            }
        });
    }

    /// What was made for a full socket goes with its driver, and whoever waits
    /// for room there is told.
    #[test]
    fn a_driver_that_panics_leaves_nothing_for_a_full_socket() {
        on_each_engine_unserved(|server, client, config| async move {
            let to = server.local_addr().unwrap();
            let connect = || client.connect(to, "localhost", &config);
            let (mut conns, mut sends) = (Vec::new(), Vec::new());
            for _ in 0..4 {
                conns.push(soon(connect()).await.unwrap());
                conns.push(soon(server.accept()).await.unwrap());
                sends.push(conns[conns.len() - 1].open_uni().await.unwrap());
            }
            let engine = server.engine();
            slow::stuck(to.port());
            // More than is kept, on all of them before the driver has a turn:
            // the first datagrams wait for room, the others behind them.
            let much = vec![0; 32 << 20];
            let writes = sends.iter_mut();
            let writes = writes.map(|send| Panics::wait(pin!(send.write_all(&much))));
            let writes: Vec<_> = writes.collect();
            let full = async {
                while each!(&engine, sh => sh.waiting()) == 0 {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
            };
            soon(full).await;
            each!(&engine, sh => sh.break_driver());
            for panics in writes {
                soon(panics.called()).await;
            }
            assert_eq!(each!(&engine, sh => sh.waiting()), 0);
            slow::socket(None);
            soon(connect()).await.unwrap();
        });
    }

    /// While the socket holds less than its own buffer the driver panics: the
    /// next endpoint would take the less for the socket's own, and for good.
    #[test]
    #[cfg(target_os = "linux")]
    fn an_endpoint_that_goes_on_has_the_socket_as_it_was() {
        on_each_engine_unserved(|server, client, config| async move {
            let to = server.local_addr().unwrap();
            let _ours = soon(client.connect(to, "localhost", &config))
                .await
                .unwrap();
            let theirs = soon(server.accept()).await.unwrap();
            let first = server.engine();
            let sock = each!(&first, sh => sh.sock());
            let holds = || sock.send_buffer_size().unwrap();
            let own = holds();
            each!(&first, sh => sh.depth().holds_less(&sock, own / 4));
            assert!(holds() < own);
            each!(&first, sh => sh.break_driver());
            soon(theirs.accept_uni()).await.map(drop).unwrap_err();
            let next = server.engine();
            assert!(!next.is(&first));
            assert_eq!(holds(), own);
            // Nor does the one that is over count for any of the others.
            let sizes = each!(&next, sh => sh.depth().sizes());
            assert_eq!(sizes, (own, own));
            assert_eq!(each!(&first, sh => sh.depth().sizes()), (0, 0));
        });
    }

    /// A task apart sends what waits for a full socket, and the driver waits
    /// for it. When that task panics the endpoint ends as with its driver, and
    /// goes on as then.
    #[test]
    fn a_panic_of_the_task_that_sends_leaves_nobody_waiting() {
        on_each_engine_unserved(|server, client, config| async move {
            let to = server.local_addr().unwrap();
            let connect = || client.connect(to, "localhost", &config);
            let _ours = soon(connect()).await.unwrap();
            let theirs = soon(server.accept()).await.unwrap();
            slow::stuck(to.port());
            slow::breaks();
            let mut sends = soon(theirs.open_uni()).await.unwrap();
            // More than is kept.
            let e = soon(sends.write_all(&vec![0; 32 << 20])).await.unwrap_err();
            assert!(e.to_string().contains("panicked"), "{e}");
            slow::socket(None);
            soon(connect()).await.unwrap();
        });
    }
}
