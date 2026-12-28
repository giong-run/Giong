//! QUIC (RFC 9000) for giong: endpoints, connections and streams, the
//! transport under giong-http's HTTP/3 (`Server::serve_h3` and the HTTP/3
//! client, feature `http3`).
//!
//! One [`Endpoint`] per worker: each worker binds its own socket to the same
//! address (giong's `UdpSocket::bind` shares the port), and the kernel
//! spreads clients over the workers by their address. A connection then
//! lives on one worker for its whole life, with no lock anywhere.
//!
//! The engine underneath is giong's own, built for io_uring and
//! thread-per-core: encryption in place in the receive and send buffers,
//! whole flights in one GSO send. quinn-proto, the engine of earlier
//! releases, is still there behind this same API: `GIONG_QUIC_ENGINE=quinn` in the
//! environment of a process runs its endpoints on it. Nothing of either
//! appears in this API.
//!
//! ```no_run
//! # fn main() -> std::io::Result<()> {
//! use giong_quic::{Endpoint, ServerConfig};
//! let config = ServerConfig::from_pem(&std::fs::read("cert.pem")?, &std::fs::read("key.pem")?)?
//!     .alpn(&[b"echo"]);
//! giong::block_on(async {
//!     let ep = Endpoint::server("0.0.0.0:4433".parse().unwrap(), config)?;
//!     while let Some(conn) = ep.accept().await {
//!         giong::spawn(async move {
//!             while let Ok((mut send, mut recv)) = conn.accept_bi().await {
//!                 let req = recv.read_to_end(64 * 1024).await?;
//!                 send.write_all(&req).await?;
//!                 send.finish()?;
//!             }
//!             std::io::Result::Ok(())
//!         });
//!     }
//!     Ok(())
//! })
//! # }
//! ```

// `eprintln!` panics when nobody reads stderr any more.
#![cfg_attr(not(test), warn(clippy::print_stderr))]

use std::io;
use std::net::SocketAddr;

use bytes::Bytes;
use engine::{Current, Dir, Engine, Sid};
use giong::companion::MadeUnder;

mod common;
mod config;
mod crypto;
mod depth;
mod drive;
mod engine;
mod error;
/// giong's own engine. Public only for its tests and fuzz targets: not part
/// of the API, and outside the semver promise.
#[doc(hidden)]
pub mod native;
mod pq;
mod proto;
mod route;
mod sessions;

pub use config::{ClientConfig, ServerConfig, TransportConfig};
pub use rustls_pki_types::{CertificateDer, PrivateKeyDer};

/// The rustls version giong-quic uses, for [`ServerConfig::new`] and
/// [`ClientConfig::new`].
///
/// Needs the `unstable-rustls` feature. Outside the semver promise: a minor
/// release may move to a newer rustls.
#[cfg(feature = "unstable-rustls")]
pub use rustls;

/// A QUIC endpoint on the current giong worker: a UDP socket and the
/// connections on it. Dropping it refuses new connections, or leaves them
/// to another open endpoint on its address if there is one; existing ones
/// carry on until they close.
///
/// One task drives the endpoint and all of its connections. Should it end
/// with a panic, the connections are lost (`GIONG-E3603`), and the endpoint
/// goes on after a pause of 50 ms: `accept` and `connect` work as before, on
/// the same socket. The peers of the lost connections are not told: one that
/// only waits for an answer learns of it when its idle timeout is over.
pub struct Endpoint {
    sh: Current,
    /// The grants that its driver runs under. The one that takes over when it
    /// panics runs under the same.
    grants: MadeUnder,
}

impl Endpoint {
    /// Around an engine that is bound already, for a test that names it.
    #[cfg(test)]
    pub(crate) fn around(sh: Current) -> Self {
        let grants = MadeUnder::new();
        Self { sh, grants }
    }

    /// Binds a server endpoint to `addr` on this worker. Bind one on every
    /// worker (for instance in `Runtime::run`) to use every core.
    ///
    /// Under a capability grant (giong's `unstable-grants`) it needs the rule
    /// to listen on `addr`, for port 0 too, as a `TcpListener` does, and no
    /// other to answer its clients. Without it this fails with `GIONG-E0053`.
    pub fn server(addr: SocketAddr, config: ServerConfig) -> io::Result<Self> {
        // The bind asks for every other port. One on port 0 is for a socket
        // that only sends there, so this asks: without the rule each answer
        // would be refused, and the clients would wait in vain.
        if addr.port() == 0 {
            giong::grant::check(giong::grant::Effect::listen(addr))?;
        }
        Ok(Self {
            sh: Engine::bind(addr, Some(&config))?,
            grants: MadeUnder::new(),
        })
    }

    /// A client endpoint bound to `addr` (`0.0.0.0:0` for any port). One
    /// bound to `[::]` reaches IPv4 servers too, where the system's IPv6
    /// sockets take IPv4 (macOS, and Linux unless `net.ipv6.bindv6only` is
    /// set there; not Windows).
    pub fn client(addr: SocketAddr) -> io::Result<Self> {
        Ok(Self {
            sh: Engine::bind(addr, None)?,
            grants: MadeUnder::new(),
        })
    }

    /// The endpoint that is driven now.
    fn engine(&self) -> Engine {
        self.sh.borrow().clone()
    }

    /// The next connection whose handshake has completed, or, when the
    /// server takes early data ([`ServerConfig::early_data`]), whose first
    /// flight is in. `None` once the endpoint is closed.
    ///
    /// Cancel safe: a connection is handed over only when the future
    /// completes; one that arrives after it was dropped waits for the next
    /// call.
    pub async fn accept(&self) -> Option<Connection> {
        loop {
            let sh = self.engine();
            if let Some(h) = sh.accept().await {
                return Some(Connection { sh, h });
            }
            // The task that drove it panicked: another drives a new one.
            if sh.is(&self.sh.borrow()) {
                return None;
            }
        }
    }

    /// Connects to `to`, checking its certificate against `server_name`.
    /// Fails with `GIONG-E3602`.
    ///
    /// Under a capability grant (giong's `unstable-grants`) the caller needs
    /// a rule for `to`, whoever made the endpoint. So does the grant that the
    /// endpoint was made under, if there was one: it sends under that, for
    /// everybody who uses it. Where one of the two is missing this fails with
    /// `GIONG-E0053` before anything is sent. Make an endpoint that work under
    /// several grants shares outside of them.
    ///
    /// Cancel safe: dropping the future closes the connection it was
    /// making. The peer may have seen the handshake start.
    pub async fn connect(
        &self,
        to: SocketAddr,
        server_name: &str,
        config: &ClientConfig,
    ) -> io::Result<Connection> {
        let sh = self.engine();
        let h = sh
            .connect(config, to, server_name, false, &self.grants)
            .await?;
        Ok(Connection { sh, h })
    }

    /// Connects as [`connect`](Self::connect) does, but returns at once
    /// when `config` allows early data ([`ClientConfig::early_data`]) and
    /// holds a session ticket for this server: streams opened before
    /// [`Connection::handshake`] returns carry their first bytes in 0-RTT
    /// data. Send only what is harmless to do twice in them, since early
    /// data can be replayed. Without a ticket it waits for the handshake,
    /// as `connect` does.
    ///
    /// If the server refuses the early data, those streams fail with
    /// `GIONG-E3605` and nothing of them reached the server; the
    /// connection carries on.
    ///
    /// Cancel safe: dropping the future closes the connection it was
    /// making. The peer may have seen the handshake start.
    pub async fn connect_early(
        &self,
        to: SocketAddr,
        server_name: &str,
        config: &ClientConfig,
    ) -> io::Result<Connection> {
        let sh = self.engine();
        let h = sh
            .connect(config, to, server_name, true, &self.grants)
            .await?;
        Ok(Connection { sh, h })
    }

    /// Connections this endpoint still holds: open, closing or draining.
    pub fn connections(&self) -> usize {
        self.sh.borrow().connections()
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.sh.borrow().local_addr()
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.sh.borrow().close();
    }
}

/// An established QUIC connection. Dropping the connection and all its
/// streams closes it.
pub struct Connection {
    sh: Engine,
    h: usize,
}

impl Connection {
    /// The next bidirectional stream the peer opens.
    ///
    /// Cancel safe: a stream is taken only when the future completes.
    pub async fn accept_bi(&self) -> io::Result<(SendStream, RecvStream)> {
        let id = self.sh.stream(self.h, false, Dir::Bi).await?;
        Ok(self.pair(id))
    }

    /// Opens a bidirectional stream, waiting while the peer's stream limit
    /// is reached.
    ///
    /// Cancel safe: a stream is opened only when the future completes.
    pub async fn open_bi(&self) -> io::Result<(SendStream, RecvStream)> {
        let id = self.sh.stream(self.h, true, Dir::Bi).await?;
        Ok(self.pair(id))
    }

    /// The next unidirectional stream the peer opens.
    ///
    /// Cancel safe: a stream is taken only when the future completes.
    pub async fn accept_uni(&self) -> io::Result<RecvStream> {
        let id = self.sh.stream(self.h, false, Dir::Uni).await?;
        Ok(RecvStream {
            sh: self.sh.clone(),
            h: self.h,
            id,
            done: false,
        })
    }

    /// Opens a unidirectional stream, waiting while the peer's stream limit
    /// is reached.
    ///
    /// Cancel safe: a stream is opened only when the future completes.
    pub async fn open_uni(&self) -> io::Result<SendStream> {
        let id = self.sh.stream(self.h, true, Dir::Uni).await?;
        Ok(SendStream {
            sh: self.sh.clone(),
            h: self.h,
            id,
            finished: false,
            was_reset: false,
        })
    }

    fn pair(&self, id: Sid) -> (SendStream, RecvStream) {
        (
            SendStream {
                sh: self.sh.clone(),
                h: self.h,
                id,
                finished: false,
                was_reset: false,
            },
            RecvStream {
                sh: self.sh.clone(),
                h: self.h,
                id,
                done: false,
            },
        )
    }

    /// Waits for the end of the handshake. On a client, `true` if the
    /// server took the early data sent before it (see
    /// [`Endpoint::connect_early`]); `false` if none was sent or the server
    /// refused it, in which case the streams opened before fail with
    /// `GIONG-E3605`. On a server, `true` if the client opened a stream in
    /// early data.
    ///
    /// Cancel safe: it only waits.
    pub async fn handshake(&self) -> io::Result<bool> {
        self.sh.handshake(self.h).await
    }

    /// The peer's address: the last one it has answered from. A packet that
    /// only says it comes from another address does not change it, as anyone
    /// can write any address on a packet. A client that has moved and does
    /// not answer from there so keeps its old address, though what it sends
    /// is still read.
    ///
    /// An endpoint bound to `[::]` has an IPv4 peer mapped into IPv6
    /// (`::ffff:192.0.2.1`): [`IpAddr::to_canonical`] gives the IPv4 address.
    ///
    /// [`IpAddr::to_canonical`]: std::net::IpAddr::to_canonical
    ///
    /// A connection accepted with [early data](ServerConfig::early_data)
    /// has the address it began from until the handshake is over, and
    /// nothing has proven that one yet.
    pub fn remote_addr(&self) -> SocketAddr {
        self.sh.remote_addr(self.h)
    }

    /// What this connection has sent, received and lost so far, and what
    /// it now takes the path to be. Cheap: a copy of counters the
    /// connection keeps anyway.
    pub fn stats(&self) -> ConnectionStats {
        self.sh.stats(self.h)
    }

    /// Sets the priority of stream `id`, by its number (see
    /// [`SendStream::set_priority`]): for a protocol that learns of a
    /// stream's priority apart from the stream, such as HTTP/3's
    /// PRIORITY_UPDATE frame (RFC 9218). False when the stream has no
    /// sending side on this end (a unidirectional stream the peer opened,
    /// or one not opened yet), or is over; nothing changes then.
    pub fn set_priority(&self, id: u64, priority: i32) -> bool {
        self.sh.set_priority_of(self.h, id, priority)
    }

    /// Waits until the peer has acknowledged every stream this side
    /// finished or reset. Closing the connection drops what is still unsent
    /// or unacknowledged on them, so a side that closes after its last
    /// writes waits for this first. Streams still being written are not
    /// waited for. Returns at once when the connection is over.
    ///
    /// Cancel safe: it only waits.
    pub async fn flushed(&self) {
        self.sh.flushed(self.h).await
    }

    /// Closes the connection with an application error code and reason.
    ///
    /// The packet that tells the peer is sent by the endpoint's own task,
    /// which ends with the runtime: a program that ends right after this,
    /// or after dropping its connections, leaves the peer to its idle
    /// timeout. With [`giong::Builder::shutdown_grace`] the task finishes
    /// first; without it, drop every handle and wait until
    /// [`Endpoint::connections`] is 0.
    pub fn close(&self, code: u32, reason: &[u8]) {
        self.sh.close_conn(self.h, code, reason);
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if self.h != PUT_AWAY {
            self.sh.release(self.h);
        }
    }
}

/// In place of the connection of a handle whose own is put away
/// ([`Connection::park`]).
const PUT_AWAY: usize = usize::MAX;

/// A silent connection without its handles, which cost more than what is
/// left of it: see [`Connection::park`]. Dropping it closes the connection.
///
/// For the crates of Gióng, outside the semver promise.
#[doc(hidden)]
pub struct Parked {
    sh: Engine,
    h: usize,
}

impl Endpoint {
    /// Whether its connections can [`park`](Connection::park): on Gióng's
    /// own engine.
    #[doc(hidden)]
    pub fn can_park(&self) -> bool {
        self.sh.borrow().can_park()
    }
}

impl Connection {
    /// Puts the connection away with the only streams of it that still have
    /// handles. `waker` is woken, once, when the peer opens a stream, sends
    /// on one or gives one up, or the connection is over.
    ///
    /// Every handle has just been polled with nothing to give:
    /// [`accept_bi`](Self::accept_bi), [`accept_uni`](Self::accept_uni) and
    /// the reads of `recv`. What came before that wakes nobody.
    ///
    /// # Panics
    ///
    /// Unless its endpoint says that it [can](Endpoint::can_park).
    #[doc(hidden)]
    pub fn park(
        mut self,
        send: SendStream,
        recv: impl IntoIterator<Item = RecvStream>,
        waker: &std::task::Waker,
    ) -> Parked {
        let h = std::mem::replace(&mut self.h, PUT_AWAY);
        send.put_away();
        recv.into_iter().for_each(RecvStream::put_away);
        self.sh.park(h, waker);
        let sh = self.sh.clone();
        Parked { sh, h }
    }
}

impl Parked {
    /// The connection with its streams, by their numbers.
    #[doc(hidden)]
    pub fn unpark(mut self, send: u64, recv: &[u64]) -> (Connection, SendStream, Vec<RecvStream>) {
        let h = std::mem::replace(&mut self.h, PUT_AWAY);
        let ids = recv.iter().copied().chain([send]);
        self.sh.unpark(h, ids);
        // A server's: only a client has early data that was refused.
        let sid = |id| Sid { id, early: false };
        let conn = Connection {
            sh: self.sh.clone(),
            h,
        };
        let send = SendStream {
            sh: self.sh.clone(),
            h,
            id: sid(send),
            finished: false,
            was_reset: false,
        };
        let recv = recv.iter().map(|&id| RecvStream {
            sh: self.sh.clone(),
            h,
            id: sid(id),
            done: false,
        });
        (conn, send, recv.collect())
    }
}

impl Drop for Parked {
    fn drop(&mut self) {
        if self.h != PUT_AWAY {
            self.sh.abandon(self.h);
        }
    }
}

/// Counters of one connection, read with [`Connection::stats`].
///
/// Counts go up for the whole life of the connection; `rtt`,
/// `congestion_window` and `mtu` describe the path the connection is on
/// now and start again when the peer moves to another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectionStats {
    /// The round-trip time, smoothed (RFC 9002, section 5.3).
    pub rtt: std::time::Duration,
    /// Bytes the congestion controller lets be in flight.
    pub congestion_window: u64,
    /// Times the congestion controller cut the window for a loss or an
    /// ECN mark.
    pub congestion_events: u64,
    /// Packets sent on this path.
    pub sent_packets: u64,
    /// Packets declared lost on this path, and sent again where needed.
    pub lost_packets: u64,
    /// Bytes in those packets.
    pub lost_bytes: u64,
    /// UDP datagrams sent.
    pub sent_datagrams: u64,
    /// Bytes in the datagrams sent.
    pub sent_bytes: u64,
    /// UDP datagrams received.
    pub received_datagrams: u64,
    /// Bytes in the datagrams received.
    pub received_bytes: u64,
    /// The largest UDP payload the path is known to carry.
    pub mtu: u16,
}

/// The application error code the peer gave when it reset a stream or asked
/// this side to stop sending on it, if `error` is that failure
/// (`GIONG-E3604`, from [`RecvStream::read`] or [`SendStream::write_all`]);
/// `None` for any other error.
pub fn reset_code(error: &io::Error) -> Option<u64> {
    error::reset_code(error)
}

/// The sending half of a stream. Dropping it before
/// [`finish`](SendStream::finish) abandons the stream with code 0
/// (`RESET_STREAM`), so that the peer never takes a stream cut short, by a
/// cancelled write say, for a whole one; a protocol with its own code for
/// that calls [`reset`](SendStream::reset) first.
pub struct SendStream {
    sh: Engine,
    h: usize,
    id: Sid,
    finished: bool,
    /// [`reset`](SendStream::reset) was called.
    was_reset: bool,
}

impl SendStream {
    /// The stream's identifier (RFC 9000, section 2.1).
    pub fn id(&self) -> u64 {
        self.id.id
    }

    /// On a client, whether the stream was opened before the handshake
    /// ended, so that what is written on it before
    /// [`Connection::handshake`] returns goes out in 0-RTT data (see
    /// [`Endpoint::connect_early`]). On a server, whether the peer opened
    /// it in early data.
    pub fn is_early(&self) -> bool {
        self.id.early
    }

    /// Abandons the stream: what was written and not yet delivered may
    /// never arrive, and the peer is told `code` (`RESET_STREAM`).
    pub fn reset(&mut self, code: u32) {
        self.was_reset = true;
        if !self.finished {
            self.finished = true;
            self.sh.sent(self.h, self.id);
        }
        self.sh.reset(self.h, self.id, code);
    }

    /// Sets the stream's priority: of the streams that have data to send,
    /// those with the highest priority go first, and those of equal
    /// priority share the connection in turn. All start at 0. What was
    /// already written takes the new priority the next time the stream is
    /// picked.
    pub fn set_priority(&mut self, priority: i32) {
        self.sh.set_priority(self.h, self.id, priority);
    }

    /// Sends all of `data`, waiting while flow control holds it back.
    ///
    /// Not cancel safe: if the future is dropped, a first part of `data`
    /// may have been sent and the rest not; how much is not known.
    pub async fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.sh.write(self.h, self.id, data).await
    }

    /// Sends all of `data` as [`write_all`](Self::write_all) does, without
    /// copying it: the stream keeps `data` itself (a reference count) until
    /// the peer has acknowledged it. Bulk senders with their bytes already
    /// in [`Bytes`] (a file read, a cached response, a `Bytes::from_static`
    /// body) save a copy of every byte sent: serving 16 MiB answers took
    /// about a quarter less CPU per byte than with `write_all` in
    /// `bench/results/quic-write-chunk`.
    ///
    /// Not cancel safe: if the future is dropped, a first part of `data`
    /// may have been sent and the rest not; how much is not known.
    pub async fn write_chunk(&mut self, data: Bytes) -> io::Result<()> {
        // The endpoint's driver drops it, when the peer has acknowledged it.
        let data = giong::companion::kept_value(data, Bytes::from_owner);
        self.sh.write_chunk(self.h, self.id, data).await
    }

    /// Waits until the peer asks this side to stop sending
    /// (`STOP_SENDING`) and gives the code it sent: a sender with nothing
    /// to write yet learns that nothing more is wanted without writing.
    /// Fails, as [`write_all`](Self::write_all) would, when the connection
    /// ends first, or once all that was sent and its end, or its reset, is
    /// acknowledged: nobody can stop the stream then.
    ///
    /// Cancel safe: it only waits, and a dropped future leaves the stream
    /// as it was.
    pub async fn stopped(&mut self) -> io::Result<u64> {
        self.sh.stopped(self.h, self.id, self.was_reset).await
    }

    /// Waits until the peer has acknowledged everything written to the
    /// stream and its end, after [`finish`](Self::finish). Closing the
    /// connection drops what is still unsent or unacknowledged, so a side
    /// that closes after its last write waits for this first. Fails with the
    /// peer's code when it asked to stop sending, and when the connection
    /// ends first. After [`reset`](Self::reset) it waits until the peer has
    /// acknowledged the reset instead, and returns `Ok` then.
    ///
    /// Cancel safe: it only waits.
    pub async fn acknowledged(&mut self) -> io::Result<()> {
        self.sh.acknowledged(self.h, self.id, self.was_reset).await
    }

    /// Ends the stream after what was written. Fails with the peer's code
    /// when it asked to stop sending: the stream is then abandoned.
    pub fn finish(&mut self) -> io::Result<()> {
        if !self.finished {
            self.finished = true;
            self.sh.sent(self.h, self.id);
        }
        self.sh.finish(self.h, self.id)
    }
}

impl SendStream {
    /// Lets the handle go without a word to the stream.
    fn put_away(mut self) {
        self.h = PUT_AWAY;
    }
}

impl Drop for SendStream {
    fn drop(&mut self) {
        if self.h == PUT_AWAY {
            return;
        }
        if !self.finished {
            self.sh.sent(self.h, self.id);
            self.sh.reset(self.h, self.id, 0);
        }
        self.sh.forget_stream(self.h, self.id, true);
        self.sh.release(self.h);
    }
}

/// The receiving half of a stream. Dropping it before the end asks the
/// peer to stop sending.
pub struct RecvStream {
    sh: Engine,
    h: usize,
    id: Sid,
    done: bool,
}

impl RecvStream {
    /// The stream's identifier (RFC 9000, section 2.1).
    pub fn id(&self) -> u64 {
        self.id.id
    }

    /// Whether the stream's first bytes may have come in 0-RTT data, which
    /// can be replayed (server side; see [`ServerConfig::early_data`]). On
    /// a client, whether they went out in it.
    pub fn is_early(&self) -> bool {
        self.id.early
    }

    /// Asks the peer to stop sending, with `code` (`STOP_SENDING`). What
    /// arrives afterwards is dropped, a reset too: `read` returns `None`.
    pub fn stop(&mut self, code: u32) {
        if !self.done {
            self.done = true;
            self.sh.stop(self.h, self.id, code);
        }
    }

    /// The next piece of the stream, in order; `None` at its end.
    ///
    /// Cancel safe: bytes leave the stream only when the future completes.
    pub async fn read(&mut self) -> io::Result<Option<Bytes>> {
        let r = self.sh.read(self.h, self.id).await;
        if matches!(r, Ok(None) | Err(_)) {
            self.done = true;
        }
        r
    }

    /// Everything up to the end of the stream, at most `limit` bytes.
    ///
    /// Not cancel safe: if the future is dropped, what it had read is lost.
    pub async fn read_to_end(&mut self, limit: usize) -> io::Result<Vec<u8>> {
        let mut all = Vec::new();
        while let Some(b) = self.read().await? {
            if all.len() + b.len() > limit {
                self.sh.stop(self.h, self.id, 0);
                self.done = true;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("the stream is longer than the limit of {limit} bytes"),
                ));
            }
            all.extend_from_slice(&b);
        }
        Ok(all)
    }
}

impl RecvStream {
    /// Lets the handle go without a word to the stream.
    fn put_away(mut self) {
        self.h = PUT_AWAY;
    }
}

impl Drop for RecvStream {
    fn drop(&mut self) {
        if self.h == PUT_AWAY {
            return;
        }
        if !self.done {
            self.sh.stop(self.h, self.id, 0);
        }
        self.sh.forget_stream(self.h, self.id, false);
        self.sh.release(self.h);
    }
}
