//! The engine behind the public API: quinn-proto (`proto`), or, with the
//! `unstable-native-quic` feature and `GIONG_QUIC_ENGINE=native` in the
//! environment, giong's own (`drive`). A value this build has no engine for
//! is refused, so that nobody measures or tests the other one without
//! knowing. Both keep one endpoint per worker
//! and the same handle model: a connection is a slot `h` in its
//! endpoint, a stream a [`Sid`] in its connection.

use std::ffi::OsStr;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;

use bytes::Bytes;

use crate::config::{ClientConfig, ServerConfig};
#[cfg(feature = "unstable-native-quic")]
use crate::drive;
use crate::proto;

/// A stream as a handle knows it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Sid {
    /// Its number (RFC 9000, section 2.1).
    pub(crate) id: u64,
    /// The connection's epoch when the stream was opened: the server
    /// refusing the client's early data starts a new one, and the
    /// handles of the streams opened in it no longer touch anything.
    pub(crate) epoch: u32,
    /// Its first bytes may have come in 0-RTT data (server), or went out
    /// in it (client).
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
    pub(crate) fn server(addr: SocketAddr, config: &ServerConfig) -> io::Result<Self> {
        if native()? {
            #[cfg(feature = "unstable-native-quic")]
            return Ok(Engine::Native(drive::bind(addr, Some(config))?));
        }
        Ok(Engine::Quinn(proto::bind(addr, Some(config))?))
    }

    pub(crate) fn client(addr: SocketAddr) -> io::Result<Self> {
        if native()? {
            #[cfg(feature = "unstable-native-quic")]
            return Ok(Engine::Native(drive::bind(addr, None)?));
        }
        Ok(Engine::Quinn(proto::bind(addr, None)?))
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

    pub(crate) fn unpark(&self, h: usize, streams: impl Iterator<Item = u64>) -> u32 {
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
    use super::*;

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
}
