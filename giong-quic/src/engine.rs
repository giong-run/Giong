//! The engine behind the public API: quinn-proto (`proto`), or, with the
//! `unstable-native-quic` feature and `GIONG_QUIC_ENGINE=native` in the
//! environment, giong's own (`drive`). Both keep one endpoint per worker
//! and the same handle model: a connection is a slot `h` in its
//! endpoint, a stream a [`Sid`] in its connection.

use std::io;
use std::net::SocketAddr;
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
#[cfg(feature = "unstable-native-quic")]
fn native() -> bool {
    std::env::var_os("GIONG_QUIC_ENGINE").is_some_and(|v| v == "native")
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
        #[cfg(feature = "unstable-native-quic")]
        if native() {
            return Ok(Engine::Native(drive::bind(addr, Some(config))?));
        }
        let cfg = std::sync::Arc::new(config.to_proto()?);
        Ok(Engine::Quinn(proto::bind(
            addr,
            Some((cfg, config.reset_key)),
            config.early_data,
        )?))
    }

    pub(crate) fn client(addr: SocketAddr) -> io::Result<Self> {
        #[cfg(feature = "unstable-native-quic")]
        if native() {
            return Ok(Engine::Native(drive::bind(addr, None)?));
        }
        Ok(Engine::Quinn(proto::bind(addr, None, false)?))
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

    pub(crate) async fn stopped(&self, h: usize, s: Sid) -> io::Result<u64> {
        each!(self, sh => sh.stopped(h, s).await)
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
