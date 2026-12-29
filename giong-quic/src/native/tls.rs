//! The TLS 1.3 handshake carried in CRYPTO frames (RFC 9001, section 4),
//! driven through `rustls::quic`. rustls does every cryptographic step;
//! this module only moves bytes between the packet number spaces and
//! rustls, and hands out the keys rustls derives as the handshake moves
//! from Initial to Handshake to 1-RTT.
//!
//! Received CRYPTO data is reassembled per space ([`Assembler`]) and fed to
//! rustls in order. What rustls writes goes into the outgoing CRYPTO stream
//! of the space it was written for ([`CryptoSend`]), which keeps it until
//! the peer acknowledges it, so lost CRYPTO frames can be sent again.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;

use rustls::quic::{self, DirectionalKeys, KeyChange, Keys, Secrets};

use crate::engine::quietly;

use crate::config::ServerTls;

use super::assemble::{Assembler, Refused};
use super::frame::code;
use super::keys::{self, Raw};
use super::pack::Pack;
use super::params::{self, TransportParams};
use super::ranges::RangeSet;
use super::space::SpaceId;

/// How far ahead of what rustls has read a peer may send CRYPTO data, per
/// space (RFC 9000, 7.5 asks for at least 4096 bytes). A certificate chain
/// fits; more is CRYPTO_BUFFER_EXCEEDED.
pub const CRYPTO_BUFFER: u64 = 64 * 1024;

/// Room for the transport parameters a connection sends: with those of this
/// engine they take about a hundred bytes.
const PARAMS: usize = 160;

/// A handshake error, as the connection closes with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    /// A transport error code: CRYPTO_ERROR plus the TLS alert,
    /// CRYPTO_BUFFER_EXCEEDED, TRANSPORT_PARAMETER_ERROR or
    /// PROTOCOL_VIOLATION.
    pub code: u64,
    pub reason: String,
}

/// What the handshake produced, in order.
pub enum Event {
    /// Packets of the Handshake space can be protected and opened.
    HandshakeKeys(Keys),
    /// 1-RTT keys, and the secrets later key updates derive from.
    /// `raw`: what the keys were made of, if they were made here.
    OneRttKeys {
        keys: Keys,
        next: Secrets,
        raw: Option<Box<Raw>>,
    },
    /// The handshake is complete (RFC 9001, 4.1.1). For a server this is
    /// when HANDSHAKE_DONE is due; a client waits for that frame to
    /// confirm it.
    Complete,
}

impl std::fmt::Debug for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Event::HandshakeKeys(_) => "HandshakeKeys",
            Event::OneRttKeys { .. } => "OneRttKeys",
            Event::Complete => "Complete",
        })
    }
}

/// The outgoing CRYPTO stream of one space.
#[derive(Debug, Default)]
pub struct CryptoSend {
    /// Bytes from offset `base` on, kept until acknowledged.
    data: VecDeque<u8>,
    base: u64,
    /// The first byte never sent.
    next: u64,
    /// Sent and acknowledged (above `base`).
    acked: RangeSet,
    /// Sent, lost, to send again.
    lost: RangeSet,
}

impl CryptoSend {
    fn push(&mut self, bytes: Vec<u8>) {
        if self.data.is_empty() {
            self.data = bytes.into();
        } else {
            self.data.extend(bytes);
        }
    }

    fn end(&self) -> u64 {
        self.base + self.data.len() as u64
    }

    /// Whether anything waits to be sent (new or lost).
    pub fn has_data(&self) -> bool {
        self.next < self.end() || !self.lost.is_empty()
    }

    /// The next piece to put in a CRYPTO frame of at most `max` data
    /// bytes: lost bytes first, then new ones. Marks it sent.
    pub fn next_piece(&mut self, max: usize) -> Option<(u64, &[u8])> {
        if max == 0 {
            return None;
        }
        let first_lost = self.lost.iter().next();
        let range = if let Some(r) = first_lost {
            let r = r.start..r.end.min(r.start + max as u64);
            self.lost.remove_below(r.end);
            r
        } else if self.next < self.end() {
            let r = self.next..self.end().min(self.next + max as u64);
            self.next = r.end;
            r
        } else {
            return None;
        };
        let at = (range.start - self.base) as usize;
        let len = (range.end - range.start) as usize;
        Some((range.start, &self.data.make_contiguous()[at..at + len]))
    }

    /// The peer acknowledged a CRYPTO frame carrying `range`.
    pub fn on_acked(&mut self, range: Range<u64>) {
        self.acked.insert(range);
        let done = self.acked.contiguous_from(self.base);
        if done > self.base {
            self.data.drain(..(done - self.base) as usize);
            self.base = done;
            self.acked.remove_below(done);
            self.lost.remove_below(done);
        }
    }

    /// None of it goes again, and nothing more is heard of it.
    fn forget(&mut self) {
        let end = self.end();
        *self = CryptoSend {
            base: end,
            next: end,
            ..CryptoSend::default()
        };
    }

    /// Whether every byte so far was acknowledged.
    fn all_acked(&self) -> bool {
        self.data.is_empty()
    }

    /// A CRYPTO frame carrying `range` was lost.
    pub fn on_lost(&mut self, range: Range<u64>) {
        let start = range.start.max(self.base);
        if start < range.end {
            // Bytes acknowledged meanwhile need not go again.
            let mut at = start;
            for a in self.acked.iter() {
                if a.start >= range.end {
                    break;
                }
                if a.start > at {
                    self.lost.insert(at..a.start);
                }
                at = at.max(a.end);
            }
            if at < range.end {
                self.lost.insert(at..range.end);
            }
        }
    }
}

fn index(space: SpaceId) -> usize {
    match space {
        SpaceId::Initial => 0,
        SpaceId::Handshake => 1,
        SpaceId::Data => 2,
    }
}

pub struct Handshake {
    /// `None` once a server's is over ([`Handshake::settle`]): 4 KB that
    /// nothing reads again, for as long as the connection lives. Before that
    /// when a panic kept it from being made ([`Handshake::server`]).
    tls: Option<Box<Tls>>,
    is_server: bool,
    complete: bool,
    /// The negotiated protocol, kept when `tls` goes.
    alpn: Option<Box<[u8]>>,
    #[cfg(test)]
    group: Option<rustls::NamedGroup>,
}

/// The TLS connection, and its CRYPTO streams.
struct Tls {
    conn: quic::Connection,
    /// Server: what answers the client instead of `conn` if its first message
    /// says so. `None` once that is there.
    other: Option<Other>,
    /// The space rustls writes into now, and the one it reads from.
    write_space: SpaceId,
    read_space: SpaceId,
    recv: [Assembler; 3],
    send: [CryptoSend; 3],
    events: VecDeque<Event>,
    /// Server: the ClientHello is still to be looked at for its transport
    /// parameters (see [`super::hello`]); what came of it so far, when it
    /// came in pieces.
    hello: Option<Vec<u8>>,
}

/// See [`ServerTls::fast_curves`].
struct Other {
    config: Arc<rustls::ServerConfig>,
    version: quic::Version,
    /// This server's transport parameters.
    params: Vec<u8>,
}

/// The `missing_extension` alert (RFC 8446, section 6.2).
const MISSING_EXTENSION: u64 = 109;
/// The `unexpected_message` alert.
const UNEXPECTED_MESSAGE: u64 = 10;
/// The `internal_error` alert.
const INTERNAL_ERROR: u64 = 80;

/// Looks at the ClientHello as it arrives: a version 1 one with its
/// transport parameters only under the codepoint of the drafts is refused
/// with `missing_extension` (RFC 9001, section 8.2), which rustls leaves
/// to QUIC. Done (`held` taken) once the message is whole.
///
/// `None` until then. After that what was held of it, `piece` included; nothing
/// if all of it is in `piece`.
fn check_hello(held: &mut Option<Vec<u8>>, piece: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    let Some(buf) = held.as_mut() else {
        return Ok(Some(Vec::new()));
    };
    let found = if buf.is_empty() {
        super::hello::params(piece)
    } else {
        buf.extend_from_slice(piece);
        super::hello::params(buf)
    };
    match found {
        super::hello::Params::Incomplete => {
            if buf.is_empty() {
                buf.extend_from_slice(piece);
            }
            return Ok(None);
        }
        super::hello::Params::DraftOnly => {
            *held = None;
            return Err(Error {
                code: code::CRYPTO_ERROR + MISSING_EXTENSION,
                reason: "the ClientHello has no quic_transport_parameters extension, only the \
                         one of the QUIC drafts"
                    .into(),
            });
        }
        // rustls refuses these with the alert that fits each.
        _ => {}
    }
    Ok(held.take())
}

/// RFC 9001, 4.1.3: nothing new comes at a level the handshake has left,
/// only copies of what came before.
fn old_level() -> Error {
    Error {
        code: code::PROTOCOL_VIOLATION,
        reason: "new CRYPTO data at an old encryption level".into(),
    }
}

impl Handshake {
    /// A client's handshake. `params` are the client's own transport
    /// parameters.
    pub fn client(
        config: Arc<rustls::ClientConfig>,
        version: quic::Version,
        server_name: rustls::pki_types::ServerName<'static>,
        params: &TransportParams,
    ) -> Result<Handshake, Error> {
        let mut p = Vec::with_capacity(PARAMS);
        params.encode(None, &mut p);
        let conn = quic::ClientConnection::new(config, version, server_name, p)
            .map_err(|e| tls_error(None, e))?;
        let mut h = Handshake::new(quic::Connection::Client(conn), false);
        h.drain();
        Ok(h)
    }

    /// A server's handshake.
    ///
    /// rustls asks the application here already, whether the client is to show
    /// a certificate. A panic there would unwind out of the endpoint's driver:
    /// it fails the handshake, as one in [`read`](Self::read).
    pub fn server(
        config: impl Into<ServerTls>,
        version: quic::Version,
        params: &TransportParams,
    ) -> Result<Handshake, Error> {
        let ServerTls { all, fast_curves } = config.into();
        let mut p = Vec::with_capacity(PARAMS);
        params.encode(None, &mut p);
        let other = fast_curves.map(|config| Other {
            config,
            version,
            params: p.clone(),
        });
        let Some(conn) = server_conn(all, version, p) else {
            return Ok(Handshake::without_tls(true));
        };
        let mut h = Handshake::new(conn?, true);
        if let Some(tls) = &mut h.tls {
            tls.other = other;
            tls.hello = matches!(version, quic::Version::V1).then(Vec::new);
        }
        Ok(h)
    }

    fn new(conn: quic::Connection, is_server: bool) -> Handshake {
        Handshake {
            tls: Some(Box::new(Tls {
                conn,
                other: None,
                write_space: SpaceId::Initial,
                read_space: SpaceId::Initial,
                recv: Default::default(),
                send: Default::default(),
                events: VecDeque::new(),
                hello: None,
            })),
            ..Handshake::without_tls(is_server)
        }
    }

    fn without_tls(is_server: bool) -> Handshake {
        Handshake {
            tls: None,
            is_server,
            complete: false,
            alpn: None,
            #[cfg(test)]
            group: None,
        }
    }

    /// Lets go of what a server needs no more, once its handshake is
    /// complete, its events are read and the client has acknowledged the
    /// session tickets. What went out before them is not sent again: the
    /// handshake is confirmed as it completes. And a client has no TLS
    /// message to send after its Finished (RFC 9001, sections 4.4 and 6).
    /// A client keeps its own, for the tickets it gets.
    pub fn settle(&mut self) {
        if let Some(tls) = self.tls.as_mut().filter(|_| self.complete) {
            if tls.events.is_empty() {
                // Room for four of them, with their keys, is a kilobyte.
                tls.events = VecDeque::new();
            }
        }
        let over = self.is_server
            && self.complete
            && self.tls.as_ref().is_some_and(|tls| {
                tls.events.is_empty() && tls.send[index(SpaceId::Data)].all_acked()
            });
        if over {
            self.alpn = self.alpn().map(Into::into);
            #[cfg(test)]
            {
                self.group = self.key_exchange();
            }
            self.tls = None;
        }
    }

    /// A server's handshake that is over ([`Handshake::settled`]), for
    /// [`Handshake::pack`] to fill in.
    pub fn over() -> Handshake {
        Handshake {
            tls: None,
            is_server: true,
            complete: true,
            alpn: None,
            #[cfg(test)]
            group: None,
        }
    }

    /// The most bytes [`Handshake::pack`] writes beyond a number.
    pub fn packed(&self) -> usize {
        self.alpn.as_ref().map_or(0, |a| a.len())
    }

    /// The handshake of a connection at rest: of a server, over.
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let Handshake {
            tls: _,
            is_server: _,
            complete: _,
            alpn,
            #[cfg(test)]
                group: _,
        } = self;
        // No protocol, or its length and one more.
        let mut len = alpn.as_ref().map_or(0, |a| a.len() + 1);
        p.count(&mut len);
        if len > 0 {
            p.raw(alpn.get_or_insert_with(|| vec![0; len - 1].into()));
        }
    }

    /// CRYPTO data received in `space`.
    pub fn on_crypto(&mut self, space: SpaceId, offset: u64, data: &[u8]) -> Result<(), Error> {
        let Some(tls) = &mut self.tls else {
            if data.is_empty() {
                return Ok(());
            }
            if !self.complete {
                return Err(panicked());
            }
            return Err(Error {
                code: code::CRYPTO_ERROR + UNEXPECTED_MESSAGE,
                reason: "a TLS message after the handshake".into(),
            });
        };
        let r = &mut tls.recv[index(space)];
        if index(space) < index(tls.read_space) && offset + data.len() as u64 > r.read_offset() {
            return Err(old_level());
        }
        // In order and with nothing held, as nearly always: rustls reads it
        // where it is. A datagram is shorter than the buffer.
        if data.len() as u64 <= CRYPTO_BUFFER {
            if let Some(next) = r.pass(offset, data) {
                return self.read(space, next);
            }
        }
        let limit = r.read_offset() + CRYPTO_BUFFER;
        r.insert(offset, data, limit).map_err(|e| Error {
            code: code::CRYPTO_BUFFER_EXCEEDED,
            reason: match e {
                Refused::Exceeded => "CRYPTO data too far ahead",
                Refused::Fragmented => "CRYPTO data in too many pieces",
            }
            .into(),
        })?;
        while let Some(tls) = &mut self.tls {
            let r = &mut tls.recv[index(space)];
            if index(space) < index(tls.read_space) && r.received_end() > r.read_offset() {
                // Something further on came before the message that ended
                // the level.
                return Err(old_level());
            }
            // All of it in one call, or rustls does not see that more came
            // behind the message that ends the level, and takes it.
            let Some(piece) = r.read_bytes() else {
                break;
            };
            self.read(space, &piece)?;
        }
        Ok(())
    }

    /// Hands rustls what came next in `space`, and takes what comes of it.
    ///
    /// rustls runs the application's code while it reads: what chooses the
    /// certificate and signs with its key, checks the peer's, logs the
    /// secrets and keeps the sessions and tickets. A panic there would
    /// unwind out of the driver, which every connection of the endpoint
    /// shares. Caught here, it is a handshake that failed.
    fn read(&mut self, space: SpaceId, piece: &[u8]) -> Result<(), Error> {
        let Some(tls) = &mut self.tls else {
            return Ok(());
        };
        // The ClientHello goes on in one piece, which says what answers it.
        let held = match space {
            SpaceId::Initial => check_hello(&mut tls.hello, piece)?,
            _ => Some(Vec::new()),
        };
        let Some(held) = held else {
            return Ok(());
        };
        let piece = if held.is_empty() { piece } else { &held };
        let other = tls.other.take();
        if let Some(other) = other.filter(|_| crate::pq::wants_fast_curve(piece)) {
            let Some(conn) = server_conn(other.config, other.version, other.params) else {
                return Err(panicked());
            };
            tls.conn = conn?;
        }
        let conn = &mut tls.conn;
        let within = match space {
            SpaceId::Initial => rustls::quic::Space::Initial,
            SpaceId::Handshake => rustls::quic::Space::Handshake,
            SpaceId::Data => rustls::quic::Space::ApplicationData,
        };
        // The error may be one of the application's, from its verifier: what
        // writes the text of it is the application's code too. A panic leaves
        // the session half way. The error ends the connection: nothing drives
        // it any more.
        quietly(|| {
            let Err(e) = conn.read_hs_in_space(piece, within) else {
                return Ok(());
            };
            if !conn.is_handshaking() && forbidden_by_quic(&e) {
                return Err(Error {
                    code: code::PROTOCOL_VIOLATION,
                    reason: e.to_string(),
                });
            }
            Err(tls_error(conn.alert().map(u8::from), e))
        })
        .unwrap_or_else(|| Err(panicked()))?;
        self.drain();
        Ok(())
    }

    /// Moves what rustls wrote into the CRYPTO streams, and its key changes
    /// into the events.
    fn drain(&mut self) {
        let Some(tls) = &mut self.tls else {
            return;
        };
        loop {
            let mut buf = Vec::new();
            let change = tls.conn.write_hs(&mut buf);
            tls.send[index(tls.write_space)].push(buf);
            match change {
                Some(KeyChange::Handshake { keys }) => {
                    tls.write_space = SpaceId::Handshake;
                    tls.read_space = SpaceId::Handshake;
                    keys::forget_made();
                    tls.events.push_back(Event::HandshakeKeys(keys));
                }
                Some(KeyChange::OneRtt { keys, next }) => {
                    tls.write_space = SpaceId::Data;
                    // Only a server's connection rests ([`super::conn`]).
                    let raw = match self.is_server {
                        true => Raw::of(tls.conn.negotiated_cipher_suite(), &keys),
                        false => {
                            keys::forget_made();
                            None
                        }
                    };
                    tls.events.push_back(Event::OneRttKeys { keys, next, raw });
                }
                None => break,
            }
        }
        if !self.complete && !tls.conn.is_handshaking() {
            self.complete = true;
            tls.read_space = SpaceId::Data;
            tls.events.push_back(Event::Complete);
        }
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.tls.as_mut()?.events.pop_front()
    }

    /// The keys of `space` are gone: nothing in it is sent again. A client
    /// keeps its handshake for as long as the connection lives, but not what
    /// it sent in it.
    pub fn discard(&mut self, space: SpaceId) {
        if let Some(tls) = &mut self.tls {
            tls.send[index(space)].forget();
        }
    }

    /// The outgoing CRYPTO stream of `space`; `None` once all of them are
    /// acknowledged for good.
    pub fn crypto_send(&mut self, space: SpaceId) -> Option<&mut CryptoSend> {
        Some(&mut self.tls.as_mut()?.send[index(space)])
    }

    /// How much of `space`'s CRYPTO stream was received in order.
    pub fn crypto_received(&self, space: SpaceId) -> u64 {
        let tls = self.tls.as_ref();
        tls.map_or(0, |tls| tls.recv[index(space)].read_offset())
    }

    /// Whether `space` has CRYPTO data waiting to be sent.
    pub fn has_crypto(&self, space: SpaceId) -> bool {
        let tls = self.tls.as_ref();
        tls.is_some_and(|tls| tls.send[index(space)].has_data())
    }

    /// The group the handshake agreed its keys with, once it has.
    #[cfg(test)]
    pub(crate) fn key_exchange(&self) -> Option<rustls::NamedGroup> {
        let Some(tls) = &self.tls else {
            return self.group;
        };
        tls.conn
            .negotiated_key_exchange_group()
            .map(|group| group.name())
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    pub fn is_server(&self) -> bool {
        self.is_server
    }

    /// Whether the TLS connection is gone ([`Handshake::settle`]).
    pub(crate) fn settled(&self) -> bool {
        self.tls.is_none()
    }

    /// The room kept for the CRYPTO data sent in each space, in bytes, and
    /// for events.
    #[cfg(test)]
    pub(crate) fn room(&self) -> ([usize; 3], usize) {
        self.tls.as_ref().map_or(([0; 3], 0), |tls| {
            let sent = tls.send.each_ref().map(|s| s.data.capacity());
            (sent, tls.events.capacity())
        })
    }

    /// The peer's transport parameters, once rustls has them (and before
    /// [`Handshake::settle`]).
    pub fn peer_params(&self) -> Option<Result<TransportParams, Error>> {
        let raw = self.tls.as_ref()?.conn.quic_transport_parameters()?;
        let from = if self.is_server {
            params::Side::Client
        } else {
            params::Side::Server
        };
        Some(TransportParams::decode(raw, from).map_err(|e| Error {
            code: e.code(),
            reason: e.reason.as_str().into(),
        }))
    }

    /// The negotiated ALPN protocol.
    pub fn alpn(&self) -> Option<&[u8]> {
        match self.tls.as_ref().map(|tls| &tls.conn) {
            Some(quic::Connection::Client(c)) => c.alpn_protocol(),
            Some(quic::Connection::Server(c)) => c.alpn_protocol(),
            None => self.alpn.as_deref(),
        }
    }

    /// Client: whether the server accepted the early data.
    pub fn early_data_accepted(&self) -> bool {
        match self.tls.as_ref().map(|tls| &tls.conn) {
            Some(quic::Connection::Client(c)) => c.is_early_data_accepted(),
            _ => false,
        }
    }

    /// 0-RTT keys, when rustls has them (a client resuming with early data,
    /// a server that accepted it).
    pub fn zero_rtt_keys(&self) -> Option<DirectionalKeys> {
        let keys = self.tls.as_ref()?.conn.zero_rtt_keys();
        keys::forget_made();
        keys
    }
}

/// What TLS allows after the handshake and QUIC makes a PROTOCOL_VIOLATION
/// rather than an alert: a request for the client's certificate (RFC 9001,
/// 4.4), and a ticket with a limit on early data other than 0xffffffff
/// (4.6.1).
fn forbidden_by_quic(e: &rustls::Error) -> bool {
    use rustls::{Error, HandshakeType, PeerMisbehaved};
    matches!(
        e,
        Error::PeerMisbehaved(PeerMisbehaved::InvalidMaxEarlyDataSize)
            | Error::InappropriateHandshakeMessage {
                got_type: HandshakeType::CertificateRequest,
                ..
            }
    )
}

/// A server's connection; `None` for a panic of the application's code, which
/// rustls asks whether the client is to show a certificate.
fn server_conn(
    config: Arc<rustls::ServerConfig>,
    version: quic::Version,
    params: Vec<u8>,
) -> Option<Result<quic::Connection, Error>> {
    let conn = quietly(|| quic::ServerConnection::new(config, version, params))?;
    Some(
        conn.map(quic::Connection::Server)
            .map_err(|e| tls_error(None, e)),
    )
}

/// The error a connection ends with when code of the TLS configuration
/// panicked.
fn panicked() -> Error {
    Error {
        code: code::CRYPTO_ERROR + INTERNAL_ERROR,
        reason: crate::crypto::PANICKED.into(),
    }
}

fn tls_error(alert: Option<u8>, e: rustls::Error) -> Error {
    Error {
        // No alert: internal_error, as RFC 9001 4.8 suggests for failures
        // without one.
        code: code::CRYPTO_ERROR | alert.map_or(INTERNAL_ERROR, u64::from),
        reason: e.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::native::cid::ConnectionId;

    /// Data that goes again before it counts as lost is in two packets
    /// (`Connection::crypto_again`): whichever is heard of first, what
    /// arrived does not go again.
    #[test]
    fn acknowledged_crypto_data_does_not_go_again() {
        let sent = || {
            let mut s = CryptoSend::default();
            s.push(vec![7; 100]);
            assert_eq!(s.next_piece(100).map(|p| p.0), Some(0));
            s
        };
        let next = |s: &mut CryptoSend| s.next_piece(100).map(|(at, d)| (at, d.len()));
        // The first copy is acknowledged before the second went.
        let mut s = sent();
        s.on_lost(0..100);
        s.on_acked(0..60);
        assert_eq!(next(&mut s), Some((60, 40)));
        assert!(!s.has_data());
        // The first copy is lost after the second arrived.
        let mut s = sent();
        s.on_acked(0..40);
        s.on_acked(70..80);
        s.on_lost(20..90);
        assert_eq!(next(&mut s), Some((40, 30)));
        assert_eq!(next(&mut s), Some((80, 10)));
        assert!(!s.has_data());
    }

    fn provider() -> Arc<rustls::crypto::CryptoProvider> {
        with_our_keys(crate::config::ring_provider())
    }

    /// `provider` with the suites whose keys can be put away, as in the
    /// configurations giong-quic builds for this engine.
    fn with_our_keys(
        mut provider: rustls::crypto::CryptoProvider,
    ) -> Arc<rustls::crypto::CryptoProvider> {
        provider.cipher_suites = keys::suites(provider.cipher_suites);
        Arc::new(provider)
    }

    pub(crate) fn configs() -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
        configs_with(provider(), &["localhost".to_string()])
    }

    /// [`configs`] with X25519MLKEM768 offered first, as in the
    /// configurations giong-quic builds itself: a ClientHello too long for
    /// one Initial packet.
    pub(crate) fn post_quantum_configs() -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
        configs_with(post_quantum_provider(), &["localhost".to_string()])
    }

    pub(crate) fn post_quantum_provider() -> Arc<rustls::crypto::CryptoProvider> {
        with_our_keys(crate::pq::post_quantum(crate::config::ring_provider()))
    }

    /// Configurations on `provider`, the server's certificate naming
    /// `names` (the more names, the longer the server's flight).
    pub(crate) fn configs_with(
        provider: Arc<rustls::crypto::CryptoProvider>,
        names: &[String],
    ) -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
        let cert = rcgen::generate_simple_self_signed(names.to_vec()).unwrap();
        let der = cert.cert.der().clone();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        let mut server = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der.clone()], key.into())
            .unwrap();
        server.alpn_protocols = vec![b"giong".to_vec()];
        let mut roots = rustls::RootCertStore::empty();
        roots.add(der).unwrap();
        let mut client = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client.kx_selector = &crate::pq::FirstShares;
        client.alpn_protocols = vec![b"giong".to_vec()];
        (Arc::new(server), Arc::new(client))
    }

    fn params(server: bool) -> TransportParams {
        TransportParams {
            initial_scid: ConnectionId::new(if server { &[2; 8] } else { &[1; 8] }),
            original_dcid: server.then(|| ConnectionId::new(&[9; 8]).unwrap()),
            initial_max_data: 1 << 20,
            ..TransportParams::default()
        }
    }

    /// Moves everything one side has to send into the other, in pieces of
    /// at most `mtu` bytes, `reverse`d to test reassembly.
    fn pump(from: &mut Handshake, to: &mut Handshake, mtu: usize, reverse: bool) -> usize {
        let mut moved = 0;
        for space in [SpaceId::Initial, SpaceId::Handshake, SpaceId::Data] {
            let mut pieces = Vec::new();
            while let Some(p) = from.crypto_send(space).unwrap().next_piece(mtu) {
                pieces.push((p.0, p.1.to_vec()));
            }
            if reverse {
                pieces.reverse();
            }
            for (off, data) in pieces {
                moved += data.len();
                to.on_crypto(space, off, &data).unwrap();
                from.crypto_send(space)
                    .unwrap()
                    .on_acked(off..off + data.len() as u64);
            }
        }
        moved
    }

    fn events(h: &mut Handshake) -> Vec<String> {
        std::iter::from_fn(|| h.poll_event())
            .map(|e| format!("{e:?}"))
            .collect()
    }

    #[test]
    fn a_handshake_completes_between_our_client_and_server() {
        let (sc, cc) = configs();
        let mut client = Handshake::client(
            cc,
            quic::Version::V1,
            "localhost".try_into().unwrap(),
            &params(false),
        )
        .unwrap();
        let mut server = Handshake::server(sc, quic::Version::V1, &params(true)).unwrap();
        // ClientHello in small, reversed pieces: reassembly before rustls.
        assert!(pump(&mut client, &mut server, 100, true) > 200);
        assert_eq!(events(&mut server), ["HandshakeKeys", "OneRttKeys"]);
        pump(&mut server, &mut client, 1200, false);
        assert_eq!(
            events(&mut client),
            ["HandshakeKeys", "OneRttKeys", "Complete"]
        );
        pump(&mut client, &mut server, 1200, false);
        assert_eq!(events(&mut server), ["Complete"]);
        assert!(client.is_complete() && server.is_complete());
        assert_eq!(client.alpn(), Some(&b"giong"[..]));
        assert_eq!(
            server.peer_params().unwrap().unwrap().initial_scid,
            params(false).initial_scid
        );
        assert_eq!(
            client.peer_params().unwrap().unwrap().original_dcid,
            params(true).original_dcid
        );
        // Nothing left to send.
        for s in [SpaceId::Initial, SpaceId::Handshake] {
            assert!(!client.has_crypto(s) && !server.has_crypto(s));
        }
    }

    /// 4 KB per connection, held until its end, for nothing.
    #[test]
    fn a_server_lets_go_of_tls_once_the_client_has_its_tickets() {
        let (sc, cc) = configs();
        let name = "localhost".try_into().unwrap();
        let mut client = Handshake::client(cc, quic::Version::V1, name, &params(false)).unwrap();
        let mut server = Handshake::server(sc, quic::Version::V1, &params(true)).unwrap();
        pump(&mut client, &mut server, 1200, false);
        pump(&mut server, &mut client, 1200, false);
        server.settle();
        assert!(!server.settled(), "before the client's Finished");
        pump(&mut client, &mut server, 1200, false);
        server.settle();
        assert!(!server.settled(), "with events to read");
        assert!(events(&mut server).contains(&"Complete".into()));
        server.settle();
        assert!(!server.settled(), "with tickets to send");
        let mut sent = Vec::new();
        let tickets = |s: &mut Handshake| {
            let piece = s.crypto_send(SpaceId::Data).unwrap().next_piece(1200);
            piece.map(|(at, data)| (at, data.to_vec()))
        };
        while let Some((at, data)) = tickets(&mut server) {
            client.on_crypto(SpaceId::Data, at, &data).unwrap();
            sent.push(at..at + data.len() as u64);
        }
        server.settle();
        assert!(!server.settled(), "with tickets on their way");
        for range in sent {
            server.crypto_send(SpaceId::Data).unwrap().on_acked(range);
        }
        server.settle();
        assert!(server.settled() && server.is_complete());
        assert_eq!(server.alpn(), Some(&b"giong"[..]));
        assert!(server.crypto_send(SpaceId::Data).is_none() && !server.has_crypto(SpaceId::Data));
        // A client has nothing more to say.
        server.on_crypto(SpaceId::Data, 0, b"").unwrap();
        let e = server.on_crypto(SpaceId::Data, 0, &[24]).unwrap_err();
        assert_eq!(e.code, code::CRYPTO_ERROR + UNEXPECTED_MESSAGE);
        // It keeps its own side: a server may send tickets at any time.
        events(&mut client);
        client.settle();
        assert!(!client.settled());
    }

    #[test]
    fn bad_handshakes_close_with_rfc_codes() {
        let (sc, cc) = configs();
        let mut server = Handshake::server(sc, quic::Version::V1, &params(true)).unwrap();
        // Garbage: a TLS alert (CRYPTO_ERROR range).
        let e = server
            .on_crypto(SpaceId::Initial, 0, &[0x16, 3, 3, 0, 1, 0])
            .unwrap_err();
        assert_eq!(e.code & !0xff, code::CRYPTO_ERROR, "{e:?}");
        // Too far ahead: CRYPTO_BUFFER_EXCEEDED.
        let (sc, _) = configs();
        let mut server = Handshake::server(sc, quic::Version::V1, &params(true)).unwrap();
        let e = server
            .on_crypto(SpaceId::Initial, CRYPTO_BUFFER, &[1])
            .unwrap_err();
        assert_eq!(e.code, code::CRYPTO_BUFFER_EXCEEDED);
        // A client without the required parameter: the server's TLS layer
        // accepts, the parameters do not.
        let mut client = Handshake::client(
            cc,
            quic::Version::V1,
            "localhost".try_into().unwrap(),
            &TransportParams::default(),
        )
        .unwrap();
        let (sc, _) = configs();
        let mut server = Handshake::server(sc, quic::Version::V1, &params(true)).unwrap();
        pump(&mut client, &mut server, 1200, false);
        let e = server.peer_params().unwrap().unwrap_err();
        assert_eq!(e.code, code::TRANSPORT_PARAMETER_ERROR);
    }

    /// RFC 9001, 4.1.3: what comes at a level the handshake has left is
    /// refused, also when it came before the message that ended the level.
    /// Anyone who sees a client's first packet can write Initial packets.
    #[test]
    fn a_message_behind_the_last_of_its_level_is_refused() {
        /// The next bytes of `from` in `space`, whole.
        fn next(from: &mut Handshake, space: SpaceId) -> Vec<u8> {
            from.crypto_send(space)
                .unwrap()
                .next_piece(1 << 16)
                .unwrap()
                .1
                .to_vec()
        }
        /// How the message behind arrives.
        #[derive(Clone, Copy, Debug)]
        enum More {
            InOneFrame,
            First,
            FirstAndAfterAGap,
        }
        let refused = |to: &mut Handshake, space, message: &[u8], how: More| {
            // An EncryptedExtensions without extensions.
            let more = [8, 0, 0, 2, 0, 0];
            let end = message.len() as u64;
            let got = match how {
                More::InOneFrame => to.on_crypto(space, 0, &[message, &more].concat()),
                More::First => {
                    to.on_crypto(space, end, &more).unwrap();
                    to.on_crypto(space, 0, message)
                }
                More::FirstAndAfterAGap => {
                    to.on_crypto(space, end + 1, &more[1..]).unwrap();
                    to.on_crypto(space, 0, message)
                }
            };
            got.unwrap_err().code
        };
        for (how, code) in [
            (More::InOneFrame, code::CRYPTO_ERROR + UNEXPECTED_MESSAGE),
            (More::First, code::CRYPTO_ERROR + UNEXPECTED_MESSAGE),
            (More::FirstAndAfterAGap, code::PROTOCOL_VIOLATION),
        ] {
            let ends = || {
                let (sc, cc) = configs();
                let name = "localhost".try_into().unwrap();
                let v1 = quic::Version::V1;
                let client = Handshake::client(cc, v1, name, &params(false)).unwrap();
                let server = Handshake::server(sc, v1, &params(true)).unwrap();
                (client, server)
            };
            // Behind the ClientHello.
            let (mut client, mut server) = ends();
            let hello = next(&mut client, SpaceId::Initial);
            let got = refused(&mut server, SpaceId::Initial, &hello, how);
            assert_eq!(got, code, "ClientHello, {how:?}");
            // Behind the ServerHello.
            let (mut client, mut server) = ends();
            pump(&mut client, &mut server, 1200, false);
            let hello = next(&mut server, SpaceId::Initial);
            let got = refused(&mut client, SpaceId::Initial, &hello, how);
            assert_eq!(got, code, "ServerHello, {how:?}");
            // Behind the client's Finished.
            let (mut client, mut server) = ends();
            pump(&mut client, &mut server, 1200, false);
            pump(&mut server, &mut client, 1200, false);
            let finished = next(&mut client, SpaceId::Handshake);
            let got = refused(&mut server, SpaceId::Handshake, &finished, how);
            assert_eq!(got, code, "Finished, {how:?}");
        }
    }

    #[test]
    fn a_client_hello_with_only_draft_parameters_is_refused() {
        for mtu in [1200, 100] {
            let (sc, cc) = configs();
            // rustls puts a draft client's parameters under 0xffa5.
            let mut client = Handshake::client(
                cc,
                quic::Version::V1Draft,
                "localhost".try_into().unwrap(),
                &params(false),
            )
            .unwrap();
            let mut server = Handshake::server(sc, quic::Version::V1, &params(true)).unwrap();
            let mut pieces = Vec::new();
            while let Some(p) = client
                .crypto_send(SpaceId::Initial)
                .unwrap()
                .next_piece(mtu)
            {
                pieces.push((p.0, p.1.to_vec()));
            }
            assert!(pieces.len() > 1 || mtu == 1200);
            let e = pieces
                .iter()
                .find_map(|(off, data)| server.on_crypto(SpaceId::Initial, *off, data).err())
                .expect("refused");
            assert_eq!(e.code, code::CRYPTO_ERROR + MISSING_EXTENSION, "{e:?}");
        }
    }

    #[test]
    fn lost_crypto_data_goes_again() {
        let mut s = CryptoSend::default();
        let sent: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
        s.push(sent[..700].to_vec());
        s.push(sent[700..].to_vec());
        let (a, d) = s.next_piece(1000).unwrap();
        assert_eq!(d, &sent[..1000]);
        let (b, _) = s.next_piece(1000).unwrap();
        let (c, _) = s.next_piece(1000).unwrap();
        assert_eq!((a, b, c), (0, 1000, 2000));
        assert!(!s.has_data());
        s.on_acked(1000..2000);
        s.on_lost(0..1000);
        s.on_lost(1000..2000); // acknowledged meanwhile: not resent
        let (again, d) = s.next_piece(600).unwrap();
        assert_eq!((again, d.len()), (0, 600));
        assert_eq!(d, &sent[..600]);
        assert_eq!(s.next_piece(600).unwrap().0, 600);
        assert_eq!(s.next_piece(600), None);
        s.on_acked(0..1000);
        s.on_acked(2000..3000);
        assert_eq!((s.base, s.data.len()), (3000, 0));
    }

    /// The keys of a space go with what was sent in it: nothing of it is
    /// held, or sent again when it is told lost or arrived after all.
    #[test]
    fn a_space_left_keeps_no_crypto_data() {
        let mut s = CryptoSend::default();
        s.push(vec![7; 3000]);
        s.next_piece(1000).unwrap();
        s.next_piece(1000).unwrap();
        s.forget();
        assert_eq!((s.has_data(), s.data.capacity()), (false, 0));
        s.on_acked(0..1000);
        s.on_lost(1000..2000);
        assert!(!s.has_data() && s.all_acked());
        assert_eq!(s.next_piece(1200), None);
    }

    /// Pieces in order go to rustls from the packet they came in; one out of
    /// order waits for those before it, and brings them all.
    #[test]
    fn crypto_data_in_order_is_not_held() {
        let (sc, cc) = post_quantum_configs();
        let name = || "localhost".try_into().unwrap();
        for order in [[0, 1, 2], [2, 0, 1], [1, 2, 0]] {
            let v1 = quic::Version::V1;
            let mut client = Handshake::client(cc.clone(), v1, name(), &params(false)).unwrap();
            let mut server = Handshake::server(sc.clone(), v1, &params(true)).unwrap();
            let send = client.crypto_send(SpaceId::Initial).unwrap();
            let mut pieces = Vec::new();
            while let Some((at, data)) = send.next_piece(500) {
                pieces.push((at, data.to_vec()));
            }
            for i in order.into_iter().chain(3..pieces.len()) {
                let (at, data) = &pieces[i];
                server.on_crypto(SpaceId::Initial, *at, data).unwrap();
                if order[0] == 0 {
                    let recv = &server.tls.as_ref().unwrap().recv[0];
                    assert_eq!(recv.read_offset(), at + data.len() as u64);
                    assert_eq!(recv.stored_at(), 0, "copied, not passed on");
                }
                // A copy that brings nothing new.
                server.on_crypto(SpaceId::Initial, *at, data).unwrap();
            }
            assert_eq!(events(&mut server), ["HandshakeKeys", "OneRttKeys"]);
        }
    }
}
