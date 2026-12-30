//! One QUIC connection, without I/O: datagrams go in through
//! [`Connection::handle_from`] (or [`Connection::handle`] where addresses
//! do not matter), come out of [`Connection::poll_transmit_to`], and time
//! is passed in. The endpoint (one per worker) owns the socket and routes
//! datagrams to connections by connection ID.
//!
//! Milestones 2 to 5 of the own-engine plan: the handshake, the three
//! packet number spaces, ACKs, streams and flow control, closing; loss
//! recovery and congestion control (RFC 9002, `super::recovery`): lost
//! frames go again with current values, probe timeouts, CUBIC or NewReno,
//! pacing, path MTU discovery, ECN; then our own key updates, Retry,
//! version negotiation and 0-RTT; DATAGRAM frames, spare connection IDs,
//! stateless resets, path validation and migration.

use std::collections::{HashMap, VecDeque};
use std::hash::BuildHasherDefault;
use std::net::SocketAddr;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use rustls::quic::{self as rq, DirectionalKeys, Keys, PacketKeySet, Secrets};

use crate::config::ServerTls;

use super::cid::{ConnectionId, Issued};
use super::frame::{self, code, ty, Close, Frame};
use super::keys::{self, Raw, SpaceKeys};
use super::mtu::MtuSearch;
use super::packet::{self, Kind};
use super::params::TransportParams;
use super::ranges::shed;
use super::recovery::{
    self, Congestion, Controller, EcnCodepoint, EcnValidation, Pacer, Reordering, Rtt,
};
use super::space::{AckPolicy, SpaceId, Spaces};
use super::stream::{
    self, Blocked, ConnFlow, Dir, IdHasher, Initiator, Limits, Recv, Send, SendQueue, StreamId,
    StreamMap,
};
use super::tls::{self, Event as TlsEvent, Handshake};
use super::waiting::HANDSHAKE_TIMEOUT;

mod rest;
pub use rest::{Cupboard, Rest};

/// A `tracing` event of connection `$c`, at level `$level`: what a person
/// who looks into a connection has to know, never one per packet. Where
/// nobody listens it is a load and a branch. `conn` is the connection ID the
/// client chose for the server first: both ends know it, and it stays, where
/// those in use change.
macro_rules! tell {
    ($level:ident, $c:expr, $($event:tt)+) => {
        tracing::$level!(conn = ?$c.original_dcid, $($event)+)
    };
}

/// An address in an event, or nothing.
fn at(address: Option<SocketAddr>) -> Option<tracing::field::DisplayValue<SocketAddr>> {
    address.map(tracing::field::display)
}

/// The smallest datagram a client may send an Initial packet in, and the
/// size every endpoint must support (RFC 9000, 14.1).
pub const MIN_INITIAL: usize = 1200;

/// What a connection is configured with, on top of rustls'.
#[derive(Clone, Debug)]
pub struct Config {
    /// Receive window of each stream.
    pub stream_window: u64,
    /// Receive window of the connection.
    pub conn_window: u64,
    /// Streams of each direction the peer may have open at once.
    pub max_streams_bidi: u64,
    pub max_streams_uni: u64,
    pub idle_timeout: Duration,
    /// The datagram size every path carries, sent until path MTU discovery
    /// finds a larger one.
    pub max_datagram: usize,
    /// The largest datagram path MTU discovery tries (1,452: a 1,500-byte
    /// Ethernet MTU under IPv6 and UDP headers); `max_datagram` turns it
    /// off.
    pub max_mtu: usize,
    pub ack: AckPolicy,
    /// The congestion controller (CUBIC unless set).
    pub congestion: Congestion,
    /// Spread each window over a round trip (RFC 9002, 7.7); on unless
    /// turned off.
    pub pacing: bool,
    /// Mark datagrams ECT(0) once the handshake is confirmed, and react to
    /// CE marks, if the path and the peer pass validation (RFC 9000, 13.4);
    /// on unless turned off.
    pub ecn: bool,
    /// Packets sent with one 1-RTT key before we update it (RFC 9001,
    /// 6); `None` updates shortly before the AEAD's confidentiality limit
    /// (2^23 packets for AES-GCM).
    pub key_update_after: Option<u64>,
    /// Unreliable datagrams (RFC 9221): the largest DATAGRAM frame taken
    /// from the peer, `None` (the default) for none.
    pub datagram_frame_size: Option<u64>,
    /// Bytes of datagrams kept for the application to read, and to send;
    /// past it the oldest go. Each datagram counts its length plus the
    /// size of its place in the queue (32 bytes on 64-bit targets).
    pub datagram_buffer: usize,
    /// The peer's connection IDs we keep at once (active_connection_id_limit,
    /// at least 2).
    pub active_cid_limit: u64,
    /// Makes the stateless reset token of each of our connection IDs (a
    /// server's, shared by the servers behind its address); without it
    /// the tokens are random and nobody else can reset the connection.
    pub reset_key: Option<Arc<super::token::ResetKey>>,
    /// Stream bytes written and not yet acknowledged that the
    /// connection holds; [`Connection::write_room`] says what is left.
    pub send_buffer: u64,
    /// Sends a PING after this long without sending anything the peer
    /// acknowledges, so that an idle connection stays open.
    pub keep_alive: Option<Duration>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            stream_window: 1 << 20,
            conn_window: 8 << 20,
            max_streams_bidi: 100,
            max_streams_uni: 100,
            idle_timeout: Duration::from_secs(30),
            max_datagram: MIN_INITIAL,
            max_mtu: 1452,
            ack: AckPolicy::default(),
            congestion: Congestion::default(),
            pacing: true,
            ecn: true,
            key_update_after: None,
            datagram_frame_size: None,
            datagram_buffer: 1 << 20,
            // As quinn-proto's: a client that kept a ticket from a server
            // on that engine takes less for a violation (RFC 9000, 7.4.1).
            active_cid_limit: 5,
            reset_key: None,
            send_buffer: 8 << 20,
            keep_alive: None,
        }
    }
}

/// Why [`Connection::send_datagram`] refused a datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatagramError {
    /// The peer takes no datagrams, or the handshake has not said yet.
    NotNegotiated,
    /// Larger than the peer takes or than one packet carries.
    TooLarge { max: usize },
}

/// Why a connection ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Closed {
    /// We closed it, with this error (code, application or transport).
    Local {
        code: u64,
        app: bool,
        reason: String,
    },
    /// The peer did (CONNECTION_CLOSE).
    Peer {
        code: u64,
        app: bool,
        reason: Vec<u8>,
    },
    /// Nothing was heard for the idle timeout.
    Idle,
    /// The server speaks none of our versions; it listed these (RFC 9000,
    /// 6.2).
    VersionMismatch(Vec<u32>),
    /// The peer no longer knows the connection: a stateless reset (RFC
    /// 9000, 10.3).
    Reset,
    /// The path in use failed validation and there was no validated one
    /// to go back to (RFC 9000, 9.3.2).
    PathFailed,
}

/// What a connection counted, for [`Connection::stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// The smoothed round-trip time.
    pub rtt: Duration,
    /// The congestion window, in bytes.
    pub congestion_window: u64,
    /// Losses and CE marks the congestion controller reacted to.
    pub congestion_events: u64,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub lost_bytes: u64,
    pub sent_datagrams: u64,
    pub sent_bytes: u64,
    pub received_datagrams: u64,
    pub received_bytes: u64,
    /// The largest datagram the path is known to carry.
    pub mtu: usize,
}

/// A datagram to send: its length, ECN codepoint and destination (the
/// peer's address on the path, once [`Connection::handle_from`] said it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transmit {
    pub len: usize,
    pub ecn: Option<EcnCodepoint>,
    pub to: Option<SocketAddr>,
}

/// The validation of a path in progress (RFC 9000, 8.2).
#[derive(Clone, Copy, Debug)]
struct Challenge {
    /// What the next PATH_CHALLENGE carries: each has data of its own (RFC
    /// 9000, 8.2.1 and 13.3).
    data: [u8; 8],
    /// What the last ones carried, the newest first, and whether each went
    /// in a datagram of 1,200 bytes. The peer may answer any of them.
    sent: [Option<([u8; 8], bool)>; CHALLENGES_KEPT],
    /// The peer answered one that went in a shorter datagram: the address
    /// is its own, and what is left to find out is whether the path
    /// carries 1,200 bytes (RFC 9000, 8.2.3).
    answered: bool,
    /// When the first went.
    since: Instant,
    /// When the next goes.
    next_send: Instant,
    /// When the path counts as failed.
    deadline: Instant,
}

/// PATH_CHALLENGEs whose answer is still taken. Each goes twice as long
/// after the first as the one before.
const CHALLENGES_KEPT: usize = 4;

impl Challenge {
    /// The first goes `now`; without an answer the path fails after `wait`.
    fn new(now: Instant, wait: Duration) -> Challenge {
        Challenge {
            data: super::random(),
            sent: [None; CHALLENGES_KEPT],
            answered: false,
            since: now,
            next_send: now,
            deadline: now + wait,
        }
    }

    /// The one due went `now`, in a datagram of 1,200 bytes or a shorter
    /// one. The next goes after `pto`, and after twice as long each time,
    /// as an Initial packet would (RFC 9000, 8.2.1).
    fn on_sent(&mut self, now: Instant, whole: bool, pto: Duration) {
        self.sent.rotate_right(1);
        self.sent[0] = Some((self.data, whole));
        self.data = super::random();
        self.next_send = now + pto.max(now.saturating_duration_since(self.since));
    }
}

/// A PATH_CHALLENGE for a path that is not in use: the one the peer
/// apparently left, or one given up.
#[derive(Clone, Copy, Debug)]
struct OldPath {
    to: SocketAddr,
    dcid: ConnectionId,
    data: [u8; 8],
    /// Bytes that may go there: no limit for an address that was validated
    /// (RFC 9000, 8.1).
    room: usize,
}

/// A path that failed validation, for as long as the one gone back to has
/// not answered: loss may have eaten the answers.
#[derive(Clone, Copy, Debug)]
struct GivenUp {
    to: SocketAddr,
    /// What may still be sent there of three times what came from it.
    room: usize,
    /// The peer had not changed our connection ID there, as after a NAT
    /// rebinding, so its own stays the same as well (RFC 9000, 9.5).
    same_cid: bool,
}

/// What a path learned, kept to go back to if the next one fails
/// validation.
#[derive(Clone, Debug)]
struct PrevPath {
    remote: Option<SocketAddr>,
    /// The peer's connection ID last used on it, and ours that the peer did.
    cid: ConnectionId,
    dcid: ConnectionId,
    /// Its number ([`Space::path`]), which is the one in use too if only
    /// the peer's port changed.
    path: u32,
    rtt: Rtt,
    cc: Controller,
    reordering: Reordering,
    pacer: Pacer,
    mtu: MtuSearch,
    ecn: EcnValidation,
    /// What went out on it and is still neither acknowledged nor lost.
    in_flight: u64,
}

/// The frames of a packet sent only to probe or answer on a path.
#[derive(Clone, Copy, Debug, Default)]
struct PathFrames {
    challenge: Option<[u8; 8]>,
    response: Option<[u8; 8]>,
    /// Sent to another address than the path's: outside its congestion
    /// control.
    off_path: bool,
    /// The peer's connection ID to send to, if not the one in use.
    dcid: Option<ConnectionId>,
    /// With a PING, which makes the packet more than a probe.
    ping: bool,
    /// No longer than it has to be, not padded to the room there is.
    short: bool,
}

/// A short packet is as much longer than the connection IDs we gave out
/// (RFC 9000, 10.3).
const RESET_ROOM: usize = 22;

/// No datagram is built with less room than this.
const SMALLEST_ROOM: usize = 64;

/// No CRYPTO frame is written with less room than this.
const LEAST_CRYPTO: usize = 16;
/// A peer that moves is followed this many times in a row without having
/// acknowledged what leaves nothing in flight from before it moved last.
const MAX_MOVES_UNHEARD: u32 = 64;
/// A PATH_CHALLENGE alone, in a packet no longer than it has to be, but with
/// the longest connection ID and packet number: one that is due must fit.
const CHALLENGE_ROOM: usize = 1 + 20 + 4 + PATH_FRAME + 16;

/// A PATH_CHALLENGE or PATH_RESPONSE frame.
const PATH_FRAME: usize = 9;

/// PATH_RESPONSEs owed to other addresses than the path's, at most.
const MAX_OFF_PATH_RESPONSES: usize = 4;

/// PATH_RESPONSEs owed on the path, at most.
const MAX_PATH_RESPONSES: usize = 4;

/// What happened, for the endpoint and the application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The handshake completed: streams can be opened.
    Connected,
    /// The peer opened a stream ([`Connection::accept_stream`] takes it).
    StreamOpened(StreamId),
    /// Data or a FIN or a reset arrived on a stream.
    Readable(StreamId),
    /// Flow control or the stream limit gave room to write again.
    Writable(StreamId),
    /// The connection is over; nothing more will be sent.
    Closed(Closed),
    /// Datagrams arrived while none were waiting to be read
    /// ([`Connection::recv_datagram`]).
    Datagrams,
    /// The peer retired one of our connection IDs: packets to it will not
    /// come again (the endpoint stops routing it, and may hand the
    /// connection a new one, [`Connection::cids_wanted`]).
    CidRetired(ConnectionId),
    /// The peer reset a stream (RESET_STREAM) with this error code: what
    /// was not read of it is gone. The stream may be dropped before the
    /// event is polled, so the code comes with it.
    StreamReset(StreamId, u64),
    /// The peer asked a stream of ours to stop (STOP_SENDING) with this
    /// error code; the stream was reset with it.
    StreamStopped(StreamId, u64),
    /// Acknowledgements made room under [`Config::send_buffer`] after
    /// [`Connection::want_room`].
    WriteRoom,
    /// The peer raised its stream limit: [`Connection::open`] may succeed
    /// where it failed.
    StreamsAvailable,
    /// Client: the server gave an address validation token (NEW_TOKEN)
    /// for a later connection to it ([`Connection::set_token`]).
    NewToken(Vec<u8>),
    /// Client: the server refused the early data. Every stream opened
    /// before the handshake ended is gone, stream numbers start again, and
    /// what was written on them has to be written again (RFC 9000, 7.4.1).
    ZeroRttRejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Handshaking,
    Established,
    /// A CONNECTION_CLOSE is to be sent, then the connection drains.
    Closing,
    /// Waiting out three PTOs so late packets find a connection (RFC 9000,
    /// 10.2) before it is dropped.
    Draining,
    Closed,
}

/// A server keeps this many 1-RTT packets that came before its handshake
/// completed.
const EARLY_SHORT_KEPT: usize = 4;

/// None of them longer than this: a datagram may hold 64 KiB, and the
/// client has proven nothing yet.
const EARLY_SHORT_LEN: usize = 4096;

/// A client remembers this many of the server's last tokens.
const NEW_TOKENS_KEPT: usize = 8;

/// What a packet carried that may need sending again or acting on when it
/// is acknowledged.
#[derive(Clone, Debug)]
enum Retx {
    Crypto(SpaceId, Range<u64>),
    Stream {
        id: StreamId,
        range: Range<u64>,
        fin: bool,
    },
    HandshakeDone,
    /// NEW_TOKEN with this token.
    NewToken(Vec<u8>),
    MaxData,
    MaxStreams(Dir),
    MaxStreamData(StreamId),
    /// RESET_STREAM: stream, error code, final size.
    ResetStream(StreamId, u64, u64),
    StopSending(StreamId, u64),
    /// A path MTU probe of this size.
    MtuProbe(usize),
    /// NEW_CONNECTION_ID of our ID with this sequence number.
    NewCid(u64),
    /// RETIRE_CONNECTION_ID of the peer's ID with this sequence number.
    RetireCid(u64),
    /// A 1-RTT ACK of several ranges, up to this packet: never sent again.
    Ack(u64),
    /// DATA_BLOCKED, STREAM_DATA_BLOCKED or STREAMS_BLOCKED.
    Blocked(Scope),
}

/// What a limit of the peer's is for.
#[derive(Clone, Copy, Debug)]
enum Scope {
    Connection,
    Stream(StreamId),
    Streams(Dir),
}

impl Retx {
    /// Whether a probe leaves it in the packet that carried it. A token: the
    /// peer would have it twice if the packet was only late, and it goes
    /// again once lost. An MTU probe or ACK.
    fn stays(&self) -> bool {
        matches!(self, Retx::MtuProbe(_) | Retx::NewToken(_) | Retx::Ack(_))
    }
}

/// What a connection goes by of the peer's transport parameters, once it
/// has them.
#[derive(Clone, Debug)]
struct PeerParams {
    max_idle_timeout: u64,
    max_udp_payload_size: u64,
    initial_max_data: u64,
    initial_max_stream_data_bidi_local: u64,
    initial_max_stream_data_bidi_remote: u64,
    initial_max_stream_data_uni: u64,
    initial_max_streams_bidi: u64,
    initial_max_streams_uni: u64,
    ack_delay_exponent: u64,
    max_ack_delay: u64,
    active_connection_id_limit: u64,
    max_datagram_frame_size: Option<u64>,
    disable_active_migration: bool,
    grease_quic_bit: bool,
}

impl PeerParams {
    /// To be filled in.
    const NONE: PeerParams = PeerParams {
        max_idle_timeout: 0,
        max_udp_payload_size: 0,
        initial_max_data: 0,
        initial_max_stream_data_bidi_local: 0,
        initial_max_stream_data_bidi_remote: 0,
        initial_max_stream_data_uni: 0,
        initial_max_streams_bidi: 0,
        initial_max_streams_uni: 0,
        ack_delay_exponent: 0,
        max_ack_delay: 0,
        active_connection_id_limit: 0,
        max_datagram_frame_size: None,
        disable_active_migration: false,
        grease_quic_bit: false,
    };
}

impl From<&TransportParams> for PeerParams {
    fn from(p: &TransportParams) -> PeerParams {
        PeerParams {
            max_idle_timeout: p.max_idle_timeout,
            max_udp_payload_size: p.max_udp_payload_size,
            initial_max_data: p.initial_max_data,
            initial_max_stream_data_bidi_local: p.initial_max_stream_data_bidi_local,
            initial_max_stream_data_bidi_remote: p.initial_max_stream_data_bidi_remote,
            initial_max_stream_data_uni: p.initial_max_stream_data_uni,
            initial_max_streams_bidi: p.initial_max_streams_bidi,
            initial_max_streams_uni: p.initial_max_streams_uni,
            ack_delay_exponent: p.ack_delay_exponent,
            max_ack_delay: p.max_ack_delay,
            active_connection_id_limit: p.active_connection_id_limit,
            max_datagram_frame_size: p.max_datagram_frame_size,
            disable_active_migration: p.disable_active_migration,
            grease_quic_bit: p.grease_quic_bit,
        }
    }
}

/// Eight bits nobody can tell in advance, for the header bits that mean
/// nothing. No secret hangs on them.
fn noise() -> u8 {
    // Tests: the same bits for the same seed.
    #[cfg(test)]
    return super::random::<1>()[0];
    #[cfg(not(test))]
    noise_of_thread()
}

#[cfg(not(test))]
fn noise_of_thread() -> u8 {
    thread_local! {
        static STATE: std::cell::Cell<u64> = std::cell::Cell::new(u64::from_le_bytes(super::random()) | 1);
    }
    STATE.with(|s| {
        // xorshift64*
        let mut x = s.get();
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        s.set(x);
        (x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56) as u8
    })
}

/// The `ack_delay_exponent` we announce.
const ACK_DELAY_EXPONENT: u64 = 3;

/// What was in the packets in flight, by their tokens.
type Records = HashMap<u32, Vec<Retx>, BuildHasherDefault<IdHasher>>;

#[derive(Debug, Default)]
struct StreamState {
    send: Option<Send>,
    recv: Option<Recv>,
    /// The peer opened it in a 0-RTT packet.
    early: bool,
    /// An [`Event::Readable`] / [`Event::Writable`] for it waits in the
    /// queue: one is enough, however many frames came (a peer sending
    /// empty STREAM or repeated MAX_STREAM_DATA frames would otherwise
    /// grow the queue by an event a frame).
    readable_queued: bool,
    writable_queued: bool,
}

impl StreamState {
    /// Whether nothing needs either half any more.
    fn is_done(&self) -> bool {
        !self.send.as_ref().is_some_and(|x| !x.is_done())
            && !self.recv.as_ref().is_some_and(|r| !r.is_done())
    }
}

/// What a queued datagram counts against [`Config::datagram_buffer`]: its
/// bytes and its place in the queue, so that empty datagrams are not free
/// (RUSTSEC-2026-0342 in quinn-proto: a queue of them grew without bound).
fn queued_size(d: &Bytes) -> usize {
    d.len() + std::mem::size_of::<Bytes>()
}

/// An error that closes the connection with a transport error code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportError {
    pub code: u64,
    pub frame_type: u64,
    pub reason: String,
}

impl TransportError {
    fn new(code: u64, frame_type: u64, reason: impl Into<String>) -> TransportError {
        TransportError {
            code,
            frame_type,
            reason: reason.into(),
        }
    }
}

impl From<tls::Error> for TransportError {
    fn from(e: tls::Error) -> TransportError {
        TransportError::new(e.code, ty::CRYPTO, e.reason)
    }
}

/// Packets kept back from a key's confidentiality limit for the
/// CONNECTION_CLOSE: it goes again as the 1st, 2nd, 4th, .. packet comes in,
/// at most 32 times ([`Connection::heard_closing`]).
const CLOSES: u64 = 64;

/// What the CONNECTION_CLOSE of a connection closed here says.
#[derive(Clone)]
struct Closing {
    /// The application closed it, with a code of its own.
    app: bool,
    code: u64,
    frame_type: u64,
    reason: Vec<u8>,
}

/// Header fields copied out of a received packet before it is opened in
/// place.
struct Parsed {
    kind: Kind,
    /// 0 for a short header.
    version: u32,
    /// Whether an Initial carries a token.
    token: bool,
    scid: ConnectionId,
    dcid: ConnectionId,
    pn_offset: usize,
    len: usize,
}

pub struct Connection {
    side: Initiator,
    /// Shared by the endpoint's connections.
    config: Rc<Config>,
    version: u32,
    hs: Handshake,
    spaces: Spaces,
    keys: [Option<SpaceKeys>; 3],
    /// 1-RTT secrets the next key updates derive from.
    next_secrets: Option<Secrets>,
    /// The keys of the next key phase, for the peer's update: ready from
    /// the packet [`NEXT_KEYS_AT`] on, made when first wanted before that.
    /// With `keys` while those are [`SpaceKeys::Again`] and were put away
    /// with them; `raw_keys` always is then.
    next_keys: Option<PacketKeySet>,
    /// Server: what the 1-RTT keys above were made of, to put them away at
    /// rest ([`Connection::try_rest`]).
    raw_keys: Option<Box<Raw>>,
    /// The peer's previous key, for packets reordered across an update.
    prev_remote: Option<Box<dyn rustls::quic::PacketKey>>,
    key_phase: bool,
    /// Key updates so far, ours and the peer's, and ours alone.
    pub(crate) key_updates: u32,
    pub(crate) own_key_updates: u32,
    /// The first packet number we sent in the current key phase, and
    /// whether one sent in it was acknowledged: our next update waits for
    /// that (RFC 9001, 6.1).
    phase_first_sent: Option<u64>,
    phase_acked: bool,
    /// Packets sent with the current 1-RTT key.
    phase_sent: u64,
    /// The lowest packet number received in the current key phase: a
    /// packet in the other phase above it is the peer's update, one below
    /// it was sent before the update (RFC 9001, 6.5).
    phase_first_received: Option<u64>,
    /// When the peer's previous key goes: three PTOs after its first packet
    /// under the next one (RFC 9001, 6.5). Not before: a peer that has not
    /// heard of our update, over a path that stalls, still sends with the
    /// old key, and nothing it sends could be read.
    prev_remote_until: Option<Instant>,
    /// The AEAD's confidentiality and integrity limits (RFC 9001, 6.6),
    /// and the packets received so far that failed authentication.
    aead_limits: (u64, u64),
    auth_failures: u64,
    discarded: [bool; 3],
    /// 0-RTT (RFC 9001, 4.6): a client resuming with early data seals with
    /// these keys until 1-RTT keys come; a server that took the early data
    /// opens with them until three PTOs after the first 1-RTT packet, for
    /// early packets the network held back (RFC 9001, 4.9.3).
    zero_rtt: Option<DirectionalKeys>,
    zero_rtt_until: Option<Instant>,
    /// Client: it offered early data; server: it took it.
    early: bool,
    /// Client: the server accepted the early data.
    early_accepted: bool,
    /// Client: the server's limits remembered from the last connection,
    /// which early data keeps within (RFC 9000, 7.4.1).
    remembered: Option<Box<PeerParams>>,
    /// Datagrams received and not yet read, datagrams to send, and their
    /// bytes (RFC 9221).
    datagrams_in: VecDeque<Bytes>,
    datagrams_in_bytes: usize,
    datagrams_out: VecDeque<Bytes>,
    datagrams_out_bytes: usize,
    /// Datagrams dropped because the application did not keep up.
    pub(crate) datagrams_dropped: u64,
    local_cid: ConnectionId,
    remote_cid: ConnectionId,
    /// Our connection IDs by sequence number (0 is `local_cid`), the next
    /// number, and those to announce (RFC 9000, 5.1).
    local_cids: Issued<[u8; 16]>,
    next_local_seq: u64,
    new_cids_due: Vec<u64>,
    /// The peer's connection IDs by sequence number, with their stateless
    /// reset tokens; the one we send to, the peer's retire_prior_to, and
    /// those to retire.
    remote_cids: Issued<Option<[u8; 16]>>,
    remote_seq: u64,
    /// The reset token of the ID we send to (`remote_cids[remote_seq]`),
    /// looked at for every datagram.
    remote_token: Option<[u8; 16]>,
    /// Which of the spare ones went to an address off the path, in the
    /// answer to a probe from there.
    probed: Vec<(u64, SocketAddr)>,
    retire_prior_to: u64,
    retires_due: Vec<u64>,
    /// The Destination Connection ID of the packet being handled.
    rx_dcid: ConnectionId,
    /// The Destination Connection ID the peer last used on the path.
    path_dcid: ConnectionId,
    /// The Destination Connection ID of the client's first Initial.
    original_dcid: ConnectionId,
    /// A client takes the server's Source Connection ID once.
    remote_cid_set: bool,
    /// The Source Connection ID of the peer's long packets, once settled:
    /// packets with another are not its (RFC 9000, 7.2).
    peer_scid: Option<ConnectionId>,
    /// The token every Initial carries: the one of the server's Retry
    /// after it came (RFC 9000, 17.2.5), before that the one an earlier
    /// connection got in a NEW_TOKEN frame ([`Connection::set_token`]).
    /// And the Source Connection ID the Retry came from.
    token: Vec<u8>,
    pub(crate) retry_scid: Option<ConnectionId>,
    peer_params: Option<PeerParams>,
    state: State,
    close: Option<Closing>,
    /// Boxed: the map has places to spare.
    streams: StreamMap<Box<StreamState>>,
    accept_queue: VecDeque<StreamId>,
    bidi: Limits,
    uni: Limits,
    flow: ConnFlow,
    retx: Records,
    /// Emptied record lists, for the next packets.
    retx_spare: Vec<Vec<Retx>>,
    next_token: u32,
    handshake_done_due: bool,
    /// Server: tokens to send in NEW_TOKEN frames, and those sent and not
    /// yet acknowledged (a lost one goes again while it is among them).
    /// Client: the last tokens taken, so that one that comes twice (it
    /// was sent again and both copies arrived) is reported once.
    new_tokens_due: Vec<Vec<u8>>,
    new_tokens: Vec<Vec<u8>>,
    confirmed: bool,
    /// The data of the peer's PATH_CHALLENGEs on the path not answered yet.
    path_response: VecDeque<[u8; 8]>,
    /// One of them went although the window was full, and no probe timeout
    /// has passed since.
    answered_past_window: bool,
    /// The peer's address on the path in use, once known.
    remote: Option<SocketAddr>,
    /// Where the datagram being handled came from, and its length.
    rx_from: Option<SocketAddr>,
    rx_len: usize,
    /// Whether the packet being handled carried a frame other than the
    /// probing ones (RFC 9000, 9.1).
    rx_non_probing: bool,
    /// The packet being read brought stream data that could not be kept.
    rx_refused: bool,
    /// PATH_RESPONSEs owed to other addresses, with the length of the
    /// datagram that challenged (three times it may go back), which one
    /// it was, by [`Stats::received_datagrams`], and whether it came to
    /// another connection ID than the path in use does: the peer probes.
    off_path_responses: Vec<(SocketAddr, [u8; 8], usize, u64, bool)>,
    /// Boxed: paths change seldom.
    challenge: Option<Box<Challenge>>,
    prev_path: Option<Box<PrevPath>>,
    /// The PATH_CHALLENGE due on the path the peer left.
    old_path: Option<OldPath>,
    /// Moves followed in a row with something sent before the last one still
    /// remembered, and the first packet number after that one.
    moves: (u32, u64),
    path_given_up: Option<GivenUp>,
    /// Paths used so far: the number of the last one.
    paths: u32,
    /// Set while a path packet is built.
    path_only: Option<PathFrames>,
    /// The packet being handled is a 0-RTT one.
    rx_zero_rtt: bool,
    /// Server: 1-RTT packets that came before the handshake completed,
    /// with where they came from and their ECN codepoint, read once it has
    /// (RFC 9001, 5.7).
    early_short: Vec<(Vec<u8>, Option<SocketAddr>, Option<EcnCodepoint>)>,
    /// Tests: the next this many packets go out with a reserved header bit
    /// set, as a broken peer's would.
    #[cfg(test)]
    reserved_out: u32,
    /// Tests: no packet is built in this space, as when one cannot fit.
    #[cfg(test)]
    no_packets_in: Option<SpaceId>,
    /// Stream bytes written and not yet acknowledged or reset.
    buffered: u64,
    /// The application waits for room under `Config::send_buffer`.
    room_wanted: bool,
    /// Counters for [`Connection::stats`] (its other fields are filled
    /// in when asked).
    stats: Stats,
    /// RESET_STREAM (stream, error, final size) and STOP_SENDING (stream,
    /// error) frames to send.
    resets_due: Vec<(StreamId, u64, u64)>,
    stops_due: Vec<(StreamId, u64)>,
    /// STOP_SENDING (stream, error) frames of the packet being read, for
    /// after its other frames: an ACK behind one may say that the peer has
    /// the whole stream.
    stops_heard: Vec<(StreamId, u64)>,
    /// Streams with something to send, in the order they send it.
    send_queue: SendQueue,
    /// MAX_DATA went up in the datagram being read: writers may go on.
    wake_writers: bool,
    /// When a PING keeps the connection alive ([`Config::keep_alive`]).
    keep_alive_at: Option<Instant>,
    /// Streams whose MAX_STREAM_DATA may be due (some may no longer be).
    windows_due: Vec<StreamId>,
    /// The limits the peer may have to be told of that they hold us up
    /// (some may have gone up meanwhile).
    blocked_due: Vec<Scope>,
    close_sent: bool,
    /// Another client has its place: over once the CONNECTION_CLOSE went.
    given_up: bool,
    /// Datagrams heard since the connection was closed.
    heard_closing: u32,
    /// Anti-amplification (RFC 9000, 8.1): a server sends at most three
    /// times what it received until the client's address is validated.
    validated: bool,
    bytes_in: u64,
    /// Packets authenticated so far: a short packet that did not add one
    /// may be a stateless reset.
    opened: u64,
    bytes_out: u64,
    /// `None` for an established connection without an idle timeout.
    idle_deadline: Option<Instant>,
    /// Server: when the client must be done with its handshake, whatever
    /// it sends meanwhile.
    handshake_until: Option<Instant>,
    /// Nothing ack-eliciting was sent since the last packet came: the next
    /// such packet starts the idle timer again (RFC 9000, 10.1).
    idle_restart: bool,
    drain_deadline: Option<Instant>,
    events: VecDeque<Event>,
    // Loss recovery and congestion control (RFC 9002).
    rtt: Rtt,
    cc: Controller,
    /// What the path in use showed of packets that overtake each other.
    reordering: Reordering,
    pacer: Pacer,
    /// When the pacer lets the next datagram go, while it holds one back.
    paced_until: Option<Instant>,
    /// Bytes of packets in flight.
    in_flight: u64,
    /// The bytes sent since [`rest`](Self::rest) found the peer to have
    /// everything.
    pub(crate) burst: u64,
    /// Probe timeouts in a row without an acknowledgement.
    pto_count: u32,
    /// When the last packet before the latest PTO was sent.
    last_pto: Option<Instant>,
    /// Ack-eliciting probe packets owed per space after a PTO.
    probes: [u8; 3],
    /// Handshake probes left that go before the PTO: with our CRYPTO data
    /// again, on a sign that the peer lost it (RFC 9002, 6.2.3), or to ask
    /// for the client's Finished.
    speedups: u8,
    /// When the last packet was sent (the client's anti-deadlock timer).
    last_sent: Instant,
    /// Packets declared lost so far.
    pub(crate) lost_packets: u64,
    /// Set while the congestion window is full: packets carry ACKs only.
    ack_only: bool,
    /// The window was just made smaller for a loss, and one packet may go
    /// past it, so that what was lost goes again at once (RFC 9002, 7.3.2).
    resend_now: bool,
    /// The last time the connection could have sent more than it did, it
    /// had nothing to send (RFC 9002, 7.8): the window does not grow.
    app_limited: bool,
    /// The 1-RTT packets below this number were in flight, or before that,
    /// when the congestion window was last full.
    window_filled: u64,
    /// And those when the socket last had no room for what came next.
    pub(crate) held_back: u64,
    mtu: MtuSearch,
    /// Set while a path MTU probe is built: PING and padding only.
    probe_only: bool,
    ecn: EcnValidation,
    /// The ECN codepoint of the datagram being handled.
    rx_ecn: Option<EcnCodepoint>,
    /// Whether the datagram being built is marked ECT(0).
    tx_ecn: bool,
    /// Whether the datagram being built carries an ack-eliciting packet.
    tx_eliciting: bool,
    /// Congestion events from CE marks.
    pub(crate) ce_events: u64,
}

/// At most `n` bytes of a close reason, whole characters if it is text.
fn cut(reason: &[u8], mut n: usize) -> &[u8] {
    // A character's later bytes, three at most.
    for _ in 0..3 {
        if n > 0 && reason.get(n).is_some_and(|b| b & 0xc0 == 0x80) {
            n -= 1;
        }
    }
    &reason[..n.min(reason.len())]
}

fn sidx(s: SpaceId) -> usize {
    match s {
        SpaceId::Initial => 0,
        SpaceId::Handshake => 1,
        SpaceId::Data => 2,
    }
}

/// Room a datagram must have left for the next packet to go in it: a long
/// header with the longest connection IDs, the AEAD tag and a few frames.
const NEXT_PACKET: usize = 128;

/// The peer's 1-RTT packet number from which on the keys of the next phase
/// are kept ready. RFC 9001 (6.3) wants them there before the peer's update,
/// so that the time a packet takes does not tell its key phase bit. But they
/// are as much work as the 1-RTT keys, and 1.2 kB: a client that never
/// finishes its handshake, or closes after a request or two, is spared them.
/// An update that comes sooner (the same section allows it) has them made
/// then, once: the time that takes can tell the key phase bit of one packet
/// in the connection, no more.
const NEXT_KEYS_AT: u64 = 16;

/// Handshake probes per connection that go before the PTO
/// ([`Connection::speed_up`], [`Connection::ask_for_finished`]).
const HANDSHAKE_SPEEDUPS: u8 = 2;

const SPACES: [SpaceId; 3] = [SpaceId::Initial, SpaceId::Handshake, SpaceId::Data];

/// Emptied record lists a connection keeps for its next packets: about a
/// window's worth of packets in flight at a time.
const RETX_SPARE: usize = 256;
/// And with fewer packets than that in flight, at most this many.
const RETX_SPARE_QUIET: usize = 8;

/// Writes a server's refusal of a connection it does not make: a
/// CONNECTION_CLOSE with `error` in an Initial packet (RFC 9000, 10.2.3),
/// from `local` to a client at `scid` whose Initial went to `dcid`.
pub(super) fn write_refusal(
    out: &mut [u8],
    dcid: &ConnectionId,
    scid: &ConnectionId,
    local: &ConnectionId,
    error: u64,
) -> Option<usize> {
    let close = Frame::ConnectionClose(Close {
        error,
        frame_type: Some(0),
        reason: b"",
    });
    let (pn_len, tag) = (1, 16);
    let header = packet::long_header_len(Kind::Initial, scid.len(), local.len(), 0, pn_len);
    let len = close.encode(out.get_mut(header..)?)?;
    let end = header + len + tag;
    let (_, pn_offset) = packet::write_long(
        out,
        Kind::Initial,
        packet::V1,
        scid,
        local,
        &[],
        0,
        pn_len,
        len,
        tag,
    )?;
    let keys = initial_keys(dcid, rustls::Side::Server).local;
    packet::seal(out.get_mut(..end)?, pn_offset, 0, keys::pair(&keys)).ok()?;
    Some(end)
}

/// Our connection IDs the peer holds at most, whatever its limit.
const MAX_LOCAL_CIDS: u64 = 8;
/// RETIRE_CONNECTION_ID frames waiting to go out before a peer that keeps
/// retiring its IDs is refused (RFC 9000, 5.1.2).
const MAX_RETIRES_DUE: usize = 64;

/// The stateless reset token of our connection ID `cid`: from the reset
/// key when there is one, random otherwise.
fn reset_token(config: &Config, cid: &[u8]) -> [u8; 16] {
    match &config.reset_key {
        Some(k) => k.token(cid),
        None => super::random(),
    }
}

/// Equality that takes as long whatever the bytes (RFC 9000, 10.3: a
/// token compared faster when more of it matches leaks it).
fn same_token(a: &[u8; 16], b: &[u8]) -> bool {
    b.len() == 16 && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn initial_keys(dcid: &[u8], side: rustls::Side) -> Keys {
    let suite = rustls::crypto::ring::cipher_suite::TLS13_AES_128_GCM_SHA256
        .tls13()
        .expect("a TLS 1.3 suite");
    Keys::initial(
        rq::Version::V1,
        suite,
        suite.quic.expect("AES-128-GCM has QUIC keys"),
        dcid,
        side,
    )
}

impl Connection {
    fn local_params(config: &Config, scid: &ConnectionId) -> TransportParams {
        TransportParams {
            initial_scid: Some(*scid),
            max_idle_timeout: config.idle_timeout.as_millis() as u64,
            initial_max_data: config.conn_window,
            initial_max_stream_data_bidi_local: config.stream_window,
            initial_max_stream_data_bidi_remote: config.stream_window,
            initial_max_stream_data_uni: config.stream_window,
            initial_max_streams_bidi: config.max_streams_bidi,
            initial_max_streams_uni: config.max_streams_uni,
            max_udp_payload_size: 65_527,
            active_connection_id_limit: config.active_cid_limit.max(2),
            ack_delay_exponent: ACK_DELAY_EXPONENT,
            max_ack_delay: config.ack.max_delay.as_millis() as u64,
            max_datagram_frame_size: config.datagram_frame_size,
            // See `packet::parse`.
            grease_quic_bit: true,
            ..TransportParams::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        side: Initiator,
        config: Rc<Config>,
        hs: Handshake,
        reset_token: [u8; 16],
        local_cid: ConnectionId,
        remote_cid: ConnectionId,
        original_dcid: ConnectionId,
        now: Instant,
    ) -> Connection {
        let rustls_side = match side {
            Initiator::Client => rustls::Side::Client,
            Initiator::Server => rustls::Side::Server,
        };
        let mut c = Self::blank(side, config, hs, local_cid, remote_cid, original_dcid, now);
        c.keys[0] = Some(SpaceKeys::Made(initial_keys(&original_dcid, rustls_side)));
        c.local_cids.insert(0, local_cid, reset_token);
        c.next_local_seq = 1;
        c
    }

    /// A connection with every field as it starts, and no keys.
    fn blank(
        side: Initiator,
        config: Rc<Config>,
        hs: Handshake,
        local_cid: ConnectionId,
        remote_cid: ConnectionId,
        original_dcid: ConnectionId,
        now: Instant,
    ) -> Connection {
        Connection {
            side,
            version: packet::V1,
            spaces: if hs.settled() {
                Spaces::late()
            } else {
                Spaces::default()
            },
            hs,
            keys: [None, None, None],
            next_secrets: None,
            next_keys: None,
            raw_keys: None,
            prev_remote: None,
            key_phase: false,
            key_updates: 0,
            own_key_updates: 0,
            phase_first_sent: None,
            phase_acked: false,
            phase_sent: 0,
            phase_first_received: None,
            prev_remote_until: None,
            // Initial keys are AES-128-GCM's; the 1-RTT keys set them.
            aead_limits: (1 << 23, 1 << 52),
            auth_failures: 0,
            discarded: [false; 3],
            zero_rtt: None,
            zero_rtt_until: None,
            datagrams_in: VecDeque::new(),
            datagrams_in_bytes: 0,
            datagrams_out: VecDeque::new(),
            datagrams_out_bytes: 0,
            datagrams_dropped: 0,
            early: false,
            early_accepted: false,
            remembered: None,
            local_cid,
            remote_cid,
            local_cids: Issued::default(),
            next_local_seq: 0,
            new_cids_due: Vec::new(),
            remote_cids: Issued::default(),
            remote_seq: 0,
            remote_token: None,
            probed: Vec::new(),
            retire_prior_to: 0,
            retires_due: Vec::new(),
            rx_dcid: local_cid,
            path_dcid: local_cid,
            original_dcid,
            remote_cid_set: false,
            peer_scid: None,
            token: Vec::new(),
            retry_scid: None,
            peer_params: None,
            state: State::Handshaking,
            close: None,
            streams: StreamMap::default(),
            accept_queue: VecDeque::new(),
            bidi: Limits::new(0, config.max_streams_bidi),
            uni: Limits::new(0, config.max_streams_uni),
            flow: ConnFlow::new(0, config.conn_window),
            retx: HashMap::default(),
            retx_spare: Vec::new(),
            next_token: 0,
            handshake_done_due: false,
            new_tokens_due: Vec::new(),
            new_tokens: Vec::new(),
            confirmed: false,
            path_response: VecDeque::new(),
            answered_past_window: false,
            remote: None,
            rx_from: None,
            rx_len: 0,
            rx_non_probing: false,
            rx_refused: false,
            off_path_responses: Vec::new(),
            challenge: None,
            prev_path: None,
            old_path: None,
            moves: (0, 0),
            path_given_up: None,
            paths: 0,
            path_only: None,
            rx_zero_rtt: false,
            early_short: Vec::new(),
            #[cfg(test)]
            reserved_out: 0,
            #[cfg(test)]
            no_packets_in: None,
            buffered: 0,
            room_wanted: false,
            stats: Stats::default(),
            resets_due: Vec::new(),
            stops_due: Vec::new(),
            stops_heard: Vec::new(),
            send_queue: SendQueue::default(),
            wake_writers: false,
            keep_alive_at: None,
            windows_due: Vec::new(),
            blocked_due: Vec::new(),
            close_sent: false,
            given_up: false,
            heard_closing: 0,
            validated: side == Initiator::Client,
            bytes_in: 0,
            opened: 0,
            bytes_out: 0,
            idle_deadline: now.checked_add(match config.idle_timeout {
                Duration::ZERO => HANDSHAKE_TIMEOUT,
                t => t,
            }),
            handshake_until: (side == Initiator::Server)
                .then(|| now.checked_add(HANDSHAKE_TIMEOUT))
                .flatten(),
            idle_restart: true,
            drain_deadline: None,
            events: VecDeque::new(),
            rtt: Rtt::default(),
            cc: Controller::new(config.congestion, config.max_datagram),
            reordering: Reordering::default(),
            pacer: Pacer::new(),
            paced_until: None,
            in_flight: 0,
            burst: 0,
            pto_count: 0,
            last_pto: None,
            probes: [0; 3],
            speedups: HANDSHAKE_SPEEDUPS,
            last_sent: now,
            lost_packets: 0,
            ack_only: false,
            resend_now: false,
            app_limited: true,
            window_filled: 0,
            held_back: 0,
            mtu: MtuSearch::new(config.max_datagram, config.max_mtu),
            probe_only: false,
            ecn: EcnValidation::new(config.ecn),
            rx_ecn: None,
            tx_ecn: false,
            tx_eliciting: false,
            ce_events: 0,
            config,
        }
    }

    /// A client connection to `server_name`. `local_cid` is the ID the
    /// server will address us by; `initial_dcid` the random ID (8 bytes or
    /// more) the first Initial is sent to.
    pub fn connect(
        tls: Arc<rustls::ClientConfig>,
        config: impl Into<Rc<Config>>,
        server_name: rustls::pki_types::ServerName<'static>,
        local_cid: ConnectionId,
        initial_dcid: ConnectionId,
        now: Instant,
    ) -> Result<Connection, TransportError> {
        let config = config.into();
        let params = Self::local_params(&config, &local_cid);
        let hs = Handshake::client(tls, rq::Version::V1, server_name, &params)?;
        let token = reset_token(&config, &local_cid);
        let mut c = Self::new(
            Initiator::Client,
            config,
            hs,
            token,
            local_cid,
            initial_dcid,
            initial_dcid,
            now,
        );
        // Resuming with early data: rustls has 0-RTT keys and the server's
        // limits from the last connection, which the early data keeps to
        // (RFC 9000, 7.4.1).
        if let (Some(keys), Some(Ok(remembered))) = (c.hs.zero_rtt_keys(), c.hs.peer_params()) {
            c.flow.on_max_data(remembered.initial_max_data);
            c.bidi.on_max_streams(remembered.initial_max_streams_bidi);
            c.uni.on_max_streams(remembered.initial_max_streams_uni);
            c.remembered = Some(Box::new(PeerParams::from(&remembered)));
            c.zero_rtt = Some(keys);
            c.early = true;
        }
        Ok(c)
    }

    /// The largest datagram [`Connection::send_datagram`] takes now: what
    /// the peer's limit and one packet on the current path leave, `None`
    /// if the peer takes no datagrams (or has not said yet).
    pub fn max_datagram_size(&self) -> Option<usize> {
        let peer = self.peer_params.as_ref()?.max_datagram_frame_size?;
        // 0 says the same as no parameter (RFC 9221, 3), and an empty
        // datagram takes 2 bytes: its type and its length.
        if peer < 2 {
            return None;
        }
        // Type and a length of up to 4 bytes; a short header with the
        // longest packet number, and the AEAD tag.
        let frame = usize::try_from(peer)
            .unwrap_or(usize::MAX)
            .saturating_sub(1 + 4);
        let packet = self
            .mtu
            .current()
            .saturating_sub(1 + self.remote_cid.len() + 4 + 16 + 1 + 4);
        Some(frame.min(packet))
    }

    /// Queues an unreliable datagram (RFC 9221): sent once, under
    /// congestion control, never again if lost. Past
    /// [`Config::datagram_buffer`] bytes queued, the oldest go.
    pub fn send_datagram(&mut self, data: Bytes) -> Result<(), DatagramError> {
        let max = self
            .max_datagram_size()
            .ok_or(DatagramError::NotNegotiated)?;
        if data.len() > max {
            return Err(DatagramError::TooLarge { max });
        }
        self.datagrams_out_bytes += queued_size(&data);
        self.datagrams_out.push_back(data);
        while self.datagrams_out_bytes > self.config.datagram_buffer {
            let Some(d) = self.datagrams_out.pop_front() else {
                break;
            };
            self.datagrams_out_bytes -= queued_size(&d);
            self.datagrams_dropped += 1;
        }
        Ok(())
    }

    /// The next datagram received, oldest first.
    pub fn recv_datagram(&mut self) -> Option<Bytes> {
        let d = self.datagrams_in.pop_front()?;
        shed!(self.datagrams_in);
        self.datagrams_in_bytes -= queued_size(&d);
        Some(d)
    }

    /// Client: whether it is sending early data (0-RTT), so streams open
    /// before the handshake ends. Server: whether it took the client's.
    pub fn has_0rtt(&self) -> bool {
        self.early
    }

    /// Client: whether the server accepted the early data (known once the
    /// handshake completes).
    pub fn accepted_0rtt(&self) -> bool {
        self.early_accepted
    }

    /// Client: whether the server refused the early data. It is gone then,
    /// with its streams, and their numbers are given out again.
    pub(crate) fn refused_0rtt(&self) -> bool {
        let offered = self.early && self.side == Initiator::Client;
        offered && self.remembered.is_none() && !self.early_accepted
    }

    /// A server connection for a client's first Initial packet, whose
    /// Destination and Source Connection IDs are `client_dcid` and
    /// `client_scid`. `local_cid` is the ID we pick. The Initial itself is
    /// then passed to [`Connection::handle`].
    pub fn accept(
        tls: impl Into<ServerTls>,
        config: impl Into<Rc<Config>>,
        local_cid: ConnectionId,
        client_dcid: ConnectionId,
        client_scid: ConnectionId,
        now: Instant,
    ) -> Result<Connection, TransportError> {
        let config = config.into();
        let mut params = Self::local_params(&config, &local_cid);
        params.original_dcid = Some(client_dcid);
        // The first token goes out in the transport parameters.
        let token = reset_token(&config, &local_cid);
        params.stateless_reset_token = Some(token);
        let hs = Handshake::server(tls, rq::Version::V1, &params)?;
        let mut c = Self::new(
            Initiator::Server,
            config,
            hs,
            token,
            local_cid,
            client_scid,
            client_dcid,
            now,
        );
        c.remote_cid_set = true;
        c.peer_scid = Some(client_scid);
        Ok(c)
    }

    /// A server connection for a client's Initial that carried a valid
    /// Retry token (see [`super::token::TokenKey`]): `original_dcid` is
    /// what the token says the client's first Initial went to, and the
    /// client's address counts as validated (RFC 9000, 8.1.2).
    pub fn accept_retried(
        tls: impl Into<ServerTls>,
        config: impl Into<Rc<Config>>,
        local_cid: ConnectionId,
        client_dcid: ConnectionId,
        client_scid: ConnectionId,
        original_dcid: ConnectionId,
        now: Instant,
    ) -> Result<Connection, TransportError> {
        let config = config.into();
        let mut params = Self::local_params(&config, &local_cid);
        params.original_dcid = Some(original_dcid);
        params.retry_scid = Some(client_dcid);
        // The first token goes out in the transport parameters.
        let token = reset_token(&config, &local_cid);
        params.stateless_reset_token = Some(token);
        let hs = Handshake::server(tls, rq::Version::V1, &params)?;
        let mut c = Self::new(
            Initiator::Server,
            config,
            hs,
            token,
            local_cid,
            client_scid,
            client_dcid,
            now,
        );
        c.remote_cid_set = true;
        c.peer_scid = Some(client_scid);
        c.validated = true;
        Ok(c)
    }

    /// A Retry from the server (RFC 9000, 17.2.5.2): taken once, before
    /// any Initial from the server, if its integrity tag is right and it
    /// carries a token. The client starts over towards the Retry's Source
    /// Connection ID, with new Initial keys and the token, and sends its
    /// handshake again; packet numbers go on.
    fn on_retry(&mut self, buf: &[u8], p: &Parsed) -> Result<(), TransportError> {
        if self.side != Initiator::Client
            || self.remote_cid_set
            || self.retry_scid.is_some()
            || p.dcid != self.local_cid
            || p.scid == self.remote_cid
            || !packet::retry_is_valid(&self.original_dcid, buf)
        {
            return Ok(());
        }
        let Ok(h) = packet::parse(buf, self.local_cid.len()) else {
            return Ok(());
        };
        if h.token.is_empty() {
            return Ok(());
        }
        // Every Initial from now on has the token, the tag and a piece of
        // the handshake, whichever connection ID the server goes on with.
        // With no room for them nothing would follow, until the timeout.
        let (scid, token) = (self.local_cid.len(), h.token.len());
        let header = packet::long_header_len(Kind::Initial, packet::MAX_CID, scid, token, 4);
        if header + 16 + LEAST_CRYPTO > self.config.max_datagram {
            return Err(TransportError::new(
                code::PROTOCOL_VIOLATION,
                0,
                "Initial token leaves insufficient packet space",
            ));
        }
        tell!(
            debug,
            self,
            "the server asks for a proof of the address (Retry)"
        );
        self.token = h.token.to_vec();
        self.retry_scid = Some(p.scid);
        self.remote_cid = p.scid;
        self.keys[0] = Some(SpaceKeys::Made(initial_keys(&p.scid, rustls::Side::Client)));
        // What went out under the old keys goes again under the new ones,
        // and so does the early data, which the server dropped with the
        // Initial (RFC 9000, 17.2.5.3); the timers and congestion control
        // start over (RFC 9002, 6.3).
        let early = self.spaces[2].discard();
        for sent in self.spaces[0].discard().into_iter().chain(early) {
            if sent.in_flight {
                self.in_flight = self.in_flight.saturating_sub(u64::from(sent.size));
            }
            if let Some(mut records) = self.retx.remove(&sent.token) {
                for r in records.drain(..) {
                    self.on_lost(r);
                }
                self.recycle(records);
            }
        }
        self.pto_count = 0;
        self.probes = [0; 3];
        // The window is as it was, with nothing acknowledged yet. The pacer
        // let out as much as it may at once, and what comes back at the
        // round trip assumed so far is a datagram in 26 ms.
        self.pacer = Pacer::new();
        Ok(())
    }

    /// A Version Negotiation packet (RFC 9000, 6.2): taken only by a
    /// client that has heard nothing else from the server, for its own
    /// connection IDs; one that lists our version is a forgery or a late
    /// copy and is dropped. Otherwise the attempt ends, without a word.
    fn on_version_negotiation(&mut self, buf: &[u8], p: &Parsed) {
        if self.side != Initiator::Client
            || self.remote_cid_set
            || self.retry_scid.is_some()
            || p.dcid != self.local_cid
            || p.scid != self.remote_cid
        {
            return;
        }
        let Ok(h) = packet::parse(buf, self.local_cid.len()) else {
            return;
        };
        let Some(versions) = packet::negotiated_versions(buf, &h) else {
            return;
        };
        if versions.contains(&self.version) {
            return;
        }
        self.state = State::Closed;
        self.ended(Closed::VersionMismatch(versions));
    }

    /// The connection is over: the event that says why.
    #[cold]
    fn ended(&mut self, why: Closed) {
        // The peer says how much of these there is: the start will do.
        const REASON: usize = 128;
        const VERSIONS: usize = 8;
        if !tracing::enabled!(tracing::Level::DEBUG) {
            self.events.push_back(Event::Closed(why));
            return;
        }
        let to = at(self.remote);
        let start = |reason: &[u8]| {
            let start = &reason[..reason.len().min(REASON)];
            String::from_utf8_lossy(start).into_owned()
        };
        match &why {
            Closed::Local { code, app, reason } => {
                let reason = start(reason.as_bytes());
                tell!(
                    debug,
                    self,
                    to,
                    code,
                    app,
                    ?reason,
                    "closing the connection"
                );
            }
            Closed::Peer { code, app, reason } => {
                let (length, reason) = (reason.len(), start(reason));
                tell!(
                    debug,
                    self,
                    to,
                    code,
                    app,
                    ?reason,
                    length,
                    "the peer closed the connection"
                );
            }
            Closed::Idle if self.state == State::Handshaking && self.handshake_until.is_some() => {
                let received = self.stats.received_datagrams;
                tell!(
                    debug,
                    self,
                    to,
                    received,
                    "timed out: the handshake did not finish"
                );
            }
            Closed::Idle => {
                let connected = self.state == State::Established;
                tell!(
                    debug,
                    self,
                    to,
                    connected,
                    "timed out: nothing came from this address"
                );
            }
            Closed::VersionMismatch(offered) => {
                let count = offered.len();
                let offered = format!("{:x?}", &offered[..count.min(VERSIONS)]);
                tell!(debug, self, to, %offered, count, "the server speaks no version of ours");
            }
            Closed::Reset => {
                tell!(
                    debug,
                    self,
                    to,
                    "the peer no longer knows the connection (stateless reset)"
                );
            }
            Closed::PathFailed => {
                tell!(
                    debug,
                    self,
                    to,
                    "the path to the peer's new address does not work"
                );
            }
        }
        self.events.push_back(Event::Closed(why));
    }

    pub fn local_cid(&self) -> &ConnectionId {
        &self.local_cid
    }

    pub fn is_client(&self) -> bool {
        self.side == Initiator::Client
    }

    pub fn is_established(&self) -> bool {
        self.state == State::Established
    }

    /// Client, before anything is sent: a token the server gave an earlier
    /// connection ([`Event::NewToken`]) goes in the Initial packets, and
    /// may spare the connection the limit on what the server sends before
    /// it knows our address, or a Retry (RFC 9000, 8.1.3). A token is for
    /// one connection: the server may take it once.
    pub fn set_token(&mut self, token: Vec<u8>) {
        if self.side == Initiator::Client && !self.remote_cid_set && self.retry_scid.is_none() {
            self.token = token;
        }
    }

    /// Server: the client's first Initial brought a token of ours that
    /// proves its address (RFC 9000, 8.1.3), so the limit of three times
    /// what it sent does not hold us.
    pub fn address_validated(&mut self) {
        if self.side == Initiator::Server {
            self.validated = true;
        }
    }

    /// Server: sends the client `token` in a NEW_TOKEN frame, for its
    /// next connection.
    pub fn send_new_token(&mut self, token: Vec<u8>) {
        if self.side == Initiator::Server && !token.is_empty() {
            self.new_tokens_due.push(token);
        }
    }

    /// The group the handshake agreed its keys with, once it has.
    #[cfg(test)]
    pub(crate) fn key_exchange(&self) -> Option<rustls::NamedGroup> {
        self.hs.key_exchange()
    }

    pub fn is_closed(&self) -> bool {
        self.state == State::Closed
    }

    /// Closing, draining or closed: the connection is over, whatever is
    /// left to send or wait out.
    pub fn has_ended(&self) -> bool {
        !matches!(self.state, State::Handshaking | State::Established)
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        let Some(e) = self.events.pop_front() else {
            shed!(self.events);
            return None;
        };
        match e {
            Event::Readable(id) => {
                if let Some(s) = self.streams.get_mut(&id) {
                    s.readable_queued = false;
                }
            }
            Event::Writable(id) => {
                if let Some(s) = self.streams.get_mut(&id) {
                    s.writable_queued = false;
                }
            }
            _ => {}
        }
        Some(e)
    }

    /// Queues [`Event::Readable`] for `id` unless one waits already.
    fn readable(&mut self, id: StreamId) {
        match self.streams.get_mut(&id) {
            Some(s) if s.readable_queued => {}
            Some(s) => {
                s.readable_queued = true;
                self.events.push_back(Event::Readable(id));
            }
            None => self.events.push_back(Event::Readable(id)),
        }
    }

    /// Queues [`Event::Writable`] for `id` unless one waits already.
    fn writable(&mut self, id: StreamId) {
        match self.streams.get_mut(&id) {
            Some(s) if s.writable_queued => {}
            Some(s) => {
                s.writable_queued = true;
                self.events.push_back(Event::Writable(id));
            }
            None => self.events.push_back(Event::Writable(id)),
        }
    }

    pub fn alpn(&self) -> Option<&[u8]> {
        self.hs.alpn()
    }

    // ------------------------------------------------------------ receive

    /// A datagram from the peer. It is decrypted in place.
    pub fn handle(&mut self, now: Instant, datagram: &mut [u8]) {
        self.handle_ecn(now, datagram, None);
    }

    /// A datagram from the peer that arrived with the ECN codepoint `ecn`
    /// in its IP header (`None` for Not-ECT, or where the socket does not
    /// say). It is decrypted in place.
    pub fn handle_ecn(&mut self, now: Instant, datagram: &mut [u8], ecn: Option<EcnCodepoint>) {
        #[cfg(test)]
        self.nap();
        self.rx_ecn = ecn;
        self.handle_datagram(now, datagram);
        self.rx_ecn = None;
        if self.wake_writers {
            self.wake_writers();
        }
    }

    /// [`Connection::handle_ecn`] for a datagram from `from`. A server
    /// follows a client that moved to a new address (RFC 9000, 9): a
    /// packet from it that is not only probing and the newest yet moves
    /// the path, which is then validated; a client takes datagrams only
    /// from the server's address.
    pub fn handle_from(
        &mut self,
        now: Instant,
        from: SocketAddr,
        datagram: &mut [u8],
        ecn: Option<EcnCodepoint>,
    ) {
        #[cfg(test)]
        self.nap();
        match self.remote {
            None => self.remote = Some(from),
            Some(r) if r != from => {
                // Not before the handshake is confirmed (RFC 9000, 9), and
                // a client from elsewhere is not on this machine now: it
                // is someone who wants the server to send there (21.5.6),
                // unless that is the address it has proven.
                let local = |a: SocketAddr| a.ip().to_canonical().is_loopback();
                let lured = local(from) && !local(r) && self.validated_addr() != Some(from);
                if self.side == Initiator::Client || !self.confirmed || lured {
                    tell!(
                        trace,
                        self,
                        ?from,
                        to = at(Some(r)),
                        "a packet from elsewhere: dropped"
                    );
                    return;
                }
            }
            Some(_) => {}
        }
        self.rx_from = Some(from);
        self.handle_ecn(now, datagram, ecn);
        self.rx_from = None;
    }

    /// Client: the server's address, before anything came from it.
    pub(super) fn set_remote_addr(&mut self, addr: SocketAddr) {
        self.remote = Some(addr);
    }

    /// Packets authenticated so far: none, and nothing says that what came
    /// was a client's.
    pub(super) fn opened(&self) -> u64 {
        self.opened
    }

    /// Server: tokens sent, or to be sent, that the client has not
    /// acknowledged.
    pub(super) fn tokens_outstanding(&self) -> usize {
        self.new_tokens.len().max(self.new_tokens_due.len())
    }

    /// The stateless reset token of the peer's connection ID in use: a
    /// datagram that cannot be read and ends in it ends the connection.
    pub(super) fn peer_reset_token(&self) -> Option<[u8; 16]> {
        self.remote_token
    }

    /// Where a stateless reset of the peer's may come from: the address of
    /// the last path it has proven, as anyone can put any on a packet.
    pub(super) fn reset_addr(&self) -> Option<SocketAddr> {
        self.validated_addr()
            .filter(|_| self.validated || self.prev_path.is_some())
    }

    /// The peer's address on the path in use, once
    /// [`Connection::handle_from`] said it.
    pub fn remote_addr(&self) -> Option<SocketAddr> {
        self.remote
    }

    /// Whether the path in use is validated: the handshake did it for the
    /// first one, a PATH_RESPONSE for later ones.
    pub fn path_validated(&self) -> bool {
        self.validated && self.challenge.as_ref().is_none_or(|c| c.answered)
    }

    /// The peer's address on the last path that was validated, which the
    /// one in use need not be. Who the application takes the peer for goes
    /// by this, as anyone can put any source address on a packet (RFC 9000,
    /// 9.3). Before the handshake is over it is where the peer began from.
    pub fn validated_addr(&self) -> Option<SocketAddr> {
        match &self.prev_path {
            Some(prev) if !self.path_validated() => prev.remote,
            _ => self.remote,
        }
    }

    /// The path just left, if a PATH_RESPONSE had proven its address: a
    /// short one is enough for that, but not to fall back to.
    #[cfg(any(test, fuzzing))]
    #[doc(hidden)]
    pub fn left_addr(&self) -> Option<SocketAddr> {
        let proven = self.old_path.filter(|old| old.room == usize::MAX);
        proven.map(|old| old.to)
    }

    /// Bytes that may be sent before the peer's address is validated (RFC
    /// 9000, 8.1); no limit after that.
    fn allowance(&self) -> usize {
        if self.validated {
            return usize::MAX;
        }
        let left = (3 * self.bytes_in).saturating_sub(self.bytes_out);
        usize::try_from(left).unwrap_or(usize::MAX)
    }

    /// What of that is for anything but path frames. While the peer's address
    /// is not proven, room for three PATH_CHALLENGEs is kept: the answer to
    /// one lifts the limit, and the first may be lost. A client that only
    /// acknowledges leaves room for little more. A PATH_RESPONSE may use it
    /// up: it goes in 1,200 bytes wherever the limit lets it (8.2.2), to a
    /// client that says more than ACKs.
    fn room(&self) -> usize {
        let kept = match self.challenge {
            Some(_) if !self.validated => 3 * CHALLENGE_ROOM,
            _ => 0,
        };
        self.allowance().saturating_sub(kept)
    }

    /// Held by that limit: nothing goes before more comes from the peer,
    /// whatever is due, but for path frames.
    fn held(&self) -> bool {
        self.room() < SMALLEST_ROOM
    }

    /// Whether a PATH_CHALLENGE on the path in use may go.
    fn may_challenge(&self) -> bool {
        self.allowance() >= CHALLENGE_ROOM
    }

    /// A client whose socket moved (a new local address or port: the
    /// endpoint rebound it) moves the connection to the new path: a fresh
    /// connection ID of the server's (so that the two paths cannot be
    /// linked, RFC 9000, 9.5), congestion control and RTT from scratch,
    /// and a PATH_CHALLENGE. Returns false where it may not: not a client,
    /// before the handshake is confirmed, a server that refuses
    /// migration, or no spare ID to move to.
    pub fn migrate(&mut self, now: Instant) -> bool {
        if self.side != Initiator::Client
            || !self.confirmed
            || self.state != State::Established
            || !self
                .peer_params
                .as_ref()
                .is_some_and(|p| !p.disable_active_migration)
            || self.remote_cids.after(self.remote_seq).is_none()
        {
            return false;
        }
        self.save_path();
        self.switch_remote_cid(None);
        self.reset_path_state();
        self.start_challenge(now);
        true
    }

    /// The peer moved to `from`: the path follows (RFC 9000, 9.3).
    #[cold]
    fn on_peer_migrated(&mut self, now: Instant, from: SocketAddr) {
        self.path_given_up = None;
        if self
            .prev_path
            .as_ref()
            .is_some_and(|p| p.remote == Some(from))
        {
            // Back on the path it was validated on: it never left, someone
            // sent a copy of its packet from elsewhere (RFC 9000, 9.3.3),
            // or it returned.
            let left = self.remote;
            self.restore_path();
            tell!(
                debug,
                self,
                from = at(left),
                to = at(self.remote),
                "the peer is back at its last address"
            );
            self.path_dcid = self.rx_dcid;
            self.take_responses(from);
            return;
        }
        // Each path starts with a window of its own: a client that has a
        // network of addresses to come from and acknowledges nothing would
        // have what went to all of them remembered. An ACK of what went out
        // after the last move leaves nothing of the paths before it, but for
        // one of a packet that is not remembered itself, a PATH_CHALLENGE to
        // the address left: so it is asked whether anything is left.
        let data = &self.spaces[sidx(SpaceId::Data)];
        let heard = data.sent().next().is_none_or(|p| p.pn >= self.moves.1);
        let unheard = if heard { 0 } else { self.moves.0 };
        if unheard == MAX_MOVES_UNHEARD {
            return;
        }
        self.moves = (unheard + 1, data.next_pn());
        tell!(
            debug,
            self,
            from = at(self.remote),
            to = at(Some(from)),
            "the peer has another address, not proven yet"
        );
        let was_validated = self.path_validated();
        self.save_path();
        let old = self.remote.replace(from);
        self.old_path = old.filter(|_| was_validated).map(|to| OldPath {
            to,
            dcid: self.remote_cid,
            data: super::random(),
            room: usize::MAX,
        });
        if old.map(|o| o.ip()) != Some(from.ip()) {
            // A new path; only a port change (a NAT rebinding) keeps what
            // the old one learned (RFC 9000, 9.4).
            self.reset_path_state();
        }
        self.validated = false;
        self.bytes_in = self.rx_len as u64;
        self.bytes_out = 0;
        // A peer that moved on purpose comes with a new connection ID, and
        // gets one back. A NAT rebinding keeps the peer's ID, and ours
        // stays too (RFC 9000, 9.5): the peer did not ask for one, and
        // a trace of the path, which may not have seen the frames that
        // gave the next one, can still follow it.
        if self.rx_dcid != self.path_dcid {
            self.switch_remote_cid(Some(from));
        }
        self.path_dcid = self.rx_dcid;
        self.take_responses(from);
        self.start_challenge(now);
    }

    /// The answers owed to `from`, where the path leads now, are the
    /// path's: they count against what may be sent there before it is
    /// validated. Those owed to where it led are not for `from`.
    #[cold]
    fn take_responses(&mut self, from: SocketAddr) {
        self.path_response.clear();
        self.off_path_responses.retain(|&(to, data, ..)| {
            if to == from {
                self.path_response.push_back(data);
            }
            to != from
        });
    }

    /// Keeps the path in use to go back to, if it is validated in full: one
    /// proven by a short challenge alone may not carry what QUIC needs (RFC
    /// 9000, 8.2.3). If it is not, but is the last validated one but for the
    /// peer's port, what was learned since is kept with that.
    #[cold]
    fn save_path(&mut self) {
        let path = self.data_path();
        let remote = match &self.prev_path {
            _ if self.validated && self.challenge.is_none() => self.remote,
            Some(prev) if prev.path == path => prev.remote,
            _ => return,
        };
        let mut mtu = self.mtu.clone();
        mtu.forget_probe();
        self.prev_path = Some(Box::new(PrevPath {
            remote,
            cid: self.remote_cid,
            dcid: self.path_dcid,
            path,
            rtt: self.rtt,
            cc: self.cc.clone(),
            reordering: self.reordering.settled(),
            pacer: self.pacer.clone(),
            mtu,
            ecn: self.ecn.clone(),
            in_flight: self.in_flight,
        }));
    }

    /// Another path is in use from here on: what was sent before says
    /// nothing about it, neither about its congestion nor its round trip
    /// (RFC 9000, 9.4). Only the 1-RTT space is left when paths change.
    #[cold]
    fn reset_path_state(&mut self) {
        self.paths += 1;
        self.spaces[sidx(SpaceId::Data)].path = self.paths;
        self.in_flight = 0;
        self.pto_count = 0;
        self.rtt = Rtt::default();
        self.cc = Controller::new(self.config.congestion, self.config.max_datagram);
        self.reordering = Reordering::default();
        self.mtu = MtuSearch::new(self.config.max_datagram, self.config.max_mtu);
        if let Some(p) = &self.peer_params {
            self.mtu.set_peer_max(p.max_udp_payload_size);
        }
        self.ecn.move_to(None, self.config.ecn);
        self.pacer = Pacer::new();
    }

    /// The number of the path 1-RTT packets go out on ([`Space::path`]).
    fn data_path(&self) -> u32 {
        self.spaces[sidx(SpaceId::Data)].path
    }

    /// A packet that went out on another path than the one in use left the
    /// network. It counts for the path to go back to, if that is its own.
    fn left_other_path(&mut self, p: &super::space::Sent) -> Option<&mut PrevPath> {
        let prev = self.prev_path.as_mut().filter(|prev| prev.path == p.path)?;
        if p.in_flight {
            prev.in_flight = prev.in_flight.saturating_sub(p.size.into());
        }
        Some(prev)
    }

    #[cold]
    fn start_challenge(&mut self, now: Instant) {
        self.challenge = Some(Box::new(Challenge::new(now, self.challenge_wait())));
    }

    /// How long a path has to answer (RFC 9000, 8.2.4): three times the
    /// larger of the PTO and that of a path nothing is known about.
    fn challenge_wait(&self) -> Duration {
        let unknown = Rtt::default().pto_base() + self.peer_max_ack_delay();
        self.pto().max(unknown) * 3
    }

    /// A PATH_RESPONSE: to one of our challenges, or to nothing.
    #[cold]
    fn on_path_response(&mut self, now: Instant, data: [u8; 8]) {
        let wait = self.challenge_wait();
        let Some(c) = &mut self.challenge else {
            return;
        };
        let Some(&(_, whole)) = c.sent.iter().flatten().find(|s| s.0 == data) else {
            return;
        };
        self.validated = true;
        if whole {
            tell!(debug, self, to = at(self.remote), "the new path works");
            self.challenge = None;
            self.prev_path = None;
        } else if !c.answered {
            // The limit of three times what came kept the challenge short.
            // The address is validated; the path, by another challenge in
            // 1,200 bytes (RFC 9000, 8.2.3), unless one is on its way.
            c.answered = true;
            c.deadline = now + wait;
            if !c.sent.iter().flatten().any(|s| s.1) {
                c.since = now;
                c.next_send = now;
            }
        }
    }

    fn pto(&self) -> Duration {
        self.rtt.pto_base() + self.peer_max_ack_delay()
    }

    /// The path failed validation: back to the last validated one, or the
    /// end of the connection (RFC 9000, 9.3.2).
    #[cold]
    fn on_path_failed(&mut self) {
        let (to, room, cid) = (self.remote, self.allowance(), self.remote_cid);
        // The address did, if not in 1,200 bytes: the path is too narrow.
        let answered = self.challenge.as_ref().is_some_and(|c| c.answered);
        if !self.restore_path() {
            self.challenge = None;
            self.state = State::Closed;
            self.ended(Closed::PathFailed);
            return;
        }
        tell!(
            debug,
            self,
            failed = at(to),
            to = at(self.remote),
            answered,
            "a path does not work: back to the last"
        );
        let same_cid = self.remote_cid == cid;
        self.path_given_up =
            to.filter(|_| to != self.remote)
                .map(|to| GivenUp { to, room, same_cid });
    }

    /// The path gone back to does not answer either. The one given up may
    /// have been the right one, and a peer that only receives does not say
    /// so: it is asked again with each probe timeout, for as long as what
    /// came from there allows. A peer that is there answers with more than
    /// a probe, and is followed again (RFC 9000, 9.3.3).
    #[cold]
    fn ask_given_up(&mut self) {
        let Some(g) = self.path_given_up.filter(|g| g.room >= CHALLENGE_ROOM) else {
            return;
        };
        let dcid = if g.same_cid {
            Some(self.remote_cid)
        } else {
            self.take_spare_cid(g.to)
        };
        self.old_path = dcid.map(|dcid| OldPath {
            to: g.to,
            dcid,
            data: super::random(),
            room: g.room,
        });
    }

    /// Back to the last validated path, if there is one.
    #[cold]
    fn restore_path(&mut self) -> bool {
        let Some(p) = self.prev_path.take() else {
            return false;
        };
        self.challenge = None;
        self.old_path = None;
        if self.remote_cid != p.cid {
            // The path left for this one again has seen that ID, and the
            // one used here is retired.
            self.switch_remote_cid(p.remote);
        }
        self.remote = p.remote;
        // A peer that comes from the path left once more, still to the ID it
        // took for that, has changed it.
        self.path_dcid = p.dcid;
        self.validated = true;
        if p.path != self.data_path() {
            // As it was left: what went out on it is still under way, and
            // a peer that goes back and forth gets no more than one that
            // stays.
            self.spaces[sidx(SpaceId::Data)].path = p.path;
            self.rtt = p.rtt;
            self.cc = p.cc;
            self.reordering = p.reordering;
            self.pacer = p.pacer;
            self.mtu = p.mtu;
            self.ecn.move_to(Some(p.ecn), self.config.ecn);
            self.in_flight = p.in_flight;
            self.pto_count = 0;
        }
        true
    }

    /// The spare connection ID of the peer's to use towards `to`: the one
    /// used there before, or the next one used nowhere (RFC 9000, 9.5: an ID
    /// goes to one address).
    fn spare_cid(&self, to: Option<SocketAddr>) -> Option<(u64, ConnectionId)> {
        let used = |seq| self.probed.iter().find(|p| p.0 == seq).map(|p| p.1);
        let mut unused = None;
        for &(seq, cid, _) in self.remote_cids.iter().filter(|x| x.0 > self.remote_seq) {
            match used(seq) {
                Some(at) if Some(at) == to => return Some((seq, cid)),
                None if unused.is_none() => unused = Some((seq, cid)),
                _ => {}
            }
        }
        unused
    }

    /// [`Connection::spare_cid`], for a packet that goes to `to` off the
    /// path in use: no other address gets that ID from now on.
    fn take_spare_cid(&mut self, to: SocketAddr) -> Option<ConnectionId> {
        let (seq, cid) = self.spare_cid(Some(to))?;
        let held = &self.remote_cids;
        self.probed
            .retain(|p| p.0 != seq && held.get(p.0).is_some());
        self.probed.push((seq, to));
        Some(cid)
    }

    /// Moves to another of the peer's connection IDs, for a path to `to`,
    /// and retires the one in use and those before the new one. With none
    /// left but such that another address has seen, one of them has to do.
    /// Returns whether there was one.
    #[cold]
    fn switch_remote_cid(&mut self, to: Option<SocketAddr>) -> bool {
        let next = self.remote_cids.after(self.remote_seq);
        let Some((seq, cid)) = self.spare_cid(to).or(next) else {
            return false;
        };
        while let Some((old, _)) = self.remote_cids.first().filter(|x| x.0 < seq) {
            self.remote_cids.remove(old);
            self.retires_due.push(old);
        }
        self.probed.retain(|p| p.0 > seq);
        self.remote_seq = seq;
        self.remote_cid = cid;
        self.sync_remote_token();
        true
    }

    /// Whether ECN validation succeeded: datagrams go out marked ECT(0).
    pub fn ecn_capable(&self) -> bool {
        self.ecn.is_capable()
    }

    /// The ECN counts of the 1-RTT packets received.
    #[cfg(test)]
    pub(crate) fn ecn_received(&self) -> frame::Ecn {
        self.spaces[sidx(SpaceId::Data)].ecn_received
    }

    fn handle_datagram(&mut self, now: Instant, datagram: &mut [u8]) {
        self.read_datagram(now, datagram);
        if self.state == State::Established && !self.early_short.is_empty() {
            // The handshake completed: the 1-RTT packets that waited, as if
            // they came now (counted already as they arrived).
            let (rx_from, rx_ecn, rx_len) = (self.rx_from, self.rx_ecn, self.rx_len);
            for (mut packet, from, ecn) in std::mem::take(&mut self.early_short) {
                if self.state != State::Established {
                    break;
                }
                (self.rx_from, self.rx_ecn, self.rx_len) = (from, ecn, packet.len());
                if let Some(p) = Self::parse(&packet, self.local_cid.len()) {
                    if let Err(e) = self.handle_packet(now, &mut packet, &p) {
                        self.fail(now, e);
                    }
                }
            }
            (self.rx_from, self.rx_ecn, self.rx_len) = (rx_from, rx_ecn, rx_len);
        }
    }

    fn read_datagram(&mut self, now: Instant, datagram: &mut [u8]) {
        if matches!(self.state, State::Draining | State::Closed) {
            return;
        }
        if self.rx_from.is_none() || self.rx_from == self.remote {
            self.bytes_in += datagram.len() as u64;
        }
        self.rx_len = datagram.len();
        self.stats.received_datagrams += 1;
        self.stats.received_bytes += datagram.len() as u64;
        if self.state == State::Closing {
            // The peer did not hear our CONNECTION_CLOSE: one more, for the
            // first datagram it still sends, the second, the fourth and so
            // on, so that two ends that closed at once do not answer each
            // other until both are gone. Nothing in them is read (RFC 9000,
            // 10.2.1): a handshake failed on one packet could still
            // complete on the next.
            self.heard_closing = self.heard_closing.saturating_add(1);
            if self.heard_closing.is_power_of_two() {
                self.close_sent = false;
            }
            return;
        }
        let mut at = 0;
        let mut first = None;
        while at < datagram.len() {
            let rest = &mut datagram[at..];
            let Some(p) = Self::parse(rest, self.local_cid.len()) else {
                if at == 0 {
                    self.check_reset(now, datagram);
                }
                return;
            };
            let len = p.len;
            if *first.get_or_insert(p.dcid) != p.dcid {
                // One datagram, one connection (RFC 9000, 12.2).
                return;
            }
            if p.kind == Kind::Short
                && self.side == Initiator::Server
                && self.state == State::Handshaking
            {
                // A server reads no 1-RTT packet before the handshake is
                // complete (RFC 9001, 5.7): acknowledged, it would tell the
                // client its handshake was confirmed, and a client whose
                // Finished was lost would never send it again. A few wait.
                if self.early_short.len() < EARLY_SHORT_KEPT && rest.len() <= EARLY_SHORT_LEN {
                    self.early_short
                        .push((rest.to_vec(), self.rx_from, self.rx_ecn));
                }
                self.ask_for_finished();
                return;
            }
            let opened = self.opened;
            if let Err(e) = self.handle_packet(now, rest, &p) {
                self.fail(now, e);
                return;
            }
            let short = p.kind == Kind::Short;
            if (at == 0 || short)
                && self.opened == opened
                && matches!(self.state, State::Handshaking | State::Established)
            {
                self.check_reset(now, datagram);
            }
            if short {
                // The datagram's last packet.
                return;
            }
            // The packet may have ended the connection: what came with it
            // is not read (RFC 9000, 10.2.2).
            if len == 0 || !matches!(self.state, State::Handshaking | State::Established) {
                break;
            }
            at += len;
        }
    }

    /// Fuzzing only: `payload` as the frames of an authenticated packet of
    /// `space` (packet number `pn`), so that a fuzz target reaches the frame
    /// handling past the AEAD it cannot forge. A space without keys (not
    /// there yet, or discarded) takes nothing, as `handle` would. Returns
    /// the bytes it counted as received from the peer's address.
    #[cfg(fuzzing)]
    #[doc(hidden)]
    pub fn fuzz_frames(&mut self, now: Instant, space: SpaceId, pn: u64, payload: &[u8]) -> usize {
        let i = sidx(space);
        if self.keys[i].is_none() || matches!(self.state, State::Draining | State::Closed) {
            return 0;
        }
        if self.spaces[i].is_duplicate(pn) {
            return 0;
        }
        self.rx_len = payload.len() + 27;
        self.bytes_in += self.rx_len as u64;
        let kind = match space {
            SpaceId::Initial => Kind::Initial,
            SpaceId::Handshake => Kind::Handshake,
            SpaceId::Data => Kind::Short,
        };
        if let Err(e) = self.handle_payload(now, space, kind, pn, payload) {
            self.fail(now, e);
        }
        self.rx_len
    }

    /// Keeps [`Connection::peer_reset_token`] the one of the ID in use.
    fn sync_remote_token(&mut self) {
        self.remote_token = self.remote_cids.get(self.remote_seq).and_then(|x| x.1);
    }

    /// Closes the connection if `datagram`, which nothing could be read
    /// from, is a stateless reset: it ends in the reset token of the
    /// connection ID we send to (RFC 9000, 10.3.1; only that ID's, the
    /// others are not in use). It may have either header (10.3). A reset
    /// comes to an unknown ID, so its tail is as it came: only a packet to
    /// one of ours is decrypted in place, and a reset is not one but by a
    /// chance of 2^-64.
    #[cold]
    fn check_reset(&mut self, now: Instant, datagram: &[u8]) {
        let Some(token) = self.remote_token else {
            return;
        };
        if datagram.len() < packet::MIN_STATELESS_RESET
            || !same_token(&token, &datagram[datagram.len() - 16..])
        {
            return;
        }
        self.ended(Closed::Reset);
        self.state = State::Draining;
        self.drain_deadline = Some(now + self.drain_time());
    }

    /// A NEW_CONNECTION_ID frame (RFC 9000, 19.15 and 5.1.2).
    #[cold]
    fn on_new_cid(
        &mut self,
        t: u64,
        seq: u64,
        retire_prior_to: u64,
        cid: &[u8],
        token: &[u8; 16],
    ) -> Result<(), TransportError> {
        let violation =
            |reason: &'static str| TransportError::new(code::PROTOCOL_VIOLATION, t, reason);
        if self.remote_cid.is_empty() {
            return Err(violation(
                "NEW_CONNECTION_ID with a zero-length connection ID",
            ));
        }
        let Some(cid) = ConnectionId::new(cid) else {
            return Err(violation("bad connection ID"));
        };
        if self.remote_cids.is_empty() {
            self.remote_cids.insert(0, self.remote_cid, None);
        }
        match self.remote_cids.get(seq) {
            Some((c, tok)) => {
                if c != cid || tok.is_some_and(|x| x != *token) {
                    return Err(violation("a connection ID sequence number reused"));
                }
            }
            None if seq < self.retire_prior_to || seq < self.remote_seq => {
                // Retired before it arrived, or left behind when we moved
                // on to a later one and come again.
                if !self.retires_due.contains(&seq) {
                    self.retires_due.push(seq);
                }
            }
            None => {
                if self.remote_cids.has(&cid) {
                    return Err(violation("a connection ID issued twice"));
                }
                self.remote_cids.insert(seq, cid, Some(*token));
            }
        }
        if retire_prior_to > self.retire_prior_to {
            self.retire_prior_to = retire_prior_to;
            while let Some((s, _)) = self.remote_cids.first() {
                if s >= retire_prior_to {
                    break;
                }
                self.remote_cids.remove(s);
                self.retires_due.push(s);
            }
            if self.remote_seq < retire_prior_to {
                // The frame's own ID is at least retire_prior_to, so one
                // is left.
                self.switch_remote_cid(self.remote);
            }
        }
        if self.remote_cids.len() as u64 > self.config.active_cid_limit.max(2)
            || self.retires_due.len() > MAX_RETIRES_DUE
        {
            return Err(TransportError::new(
                code::CONNECTION_ID_LIMIT_ERROR,
                t,
                "more connection IDs than active_connection_id_limit",
            ));
        }
        Ok(())
    }

    /// A RETIRE_CONNECTION_ID frame (RFC 9000, 19.16).
    #[cold]
    fn on_retire_cid(&mut self, t: u64, seq: u64) -> Result<(), TransportError> {
        let violation =
            |reason: &'static str| TransportError::new(code::PROTOCOL_VIOLATION, t, reason);
        if self.local_cid.is_empty() {
            return Err(violation(
                "RETIRE_CONNECTION_ID with a zero-length connection ID",
            ));
        }
        if seq >= self.next_local_seq {
            return Err(violation("RETIRE_CONNECTION_ID for an ID never issued"));
        }
        let Some((cid, _)) = self.local_cids.get(seq) else {
            // Retired already.
            return Ok(());
        };
        if cid == self.rx_dcid {
            return Err(violation("RETIRE_CONNECTION_ID for the ID it came to"));
        }
        self.local_cids.remove(seq);
        self.new_cids_due.retain(|&s| s != seq);
        if cid == self.local_cid {
            if let Some((_, c)) = self.local_cids.first() {
                self.local_cid = c;
            }
        }
        self.events.push_back(Event::CidRetired(cid));
        Ok(())
    }

    /// Server: gives the connection up, its place being needed for another
    /// client's. The client is told, unless it is over already, and nothing
    /// is kept for what it still sends.
    pub(crate) fn give_up(&mut self, now: Instant) {
        self.close_with(
            now,
            Closing {
                app: false,
                code: code::CONNECTION_REFUSED,
                frame_type: 0,
                reason: b"too many clients at once".to_vec(),
            },
        );
        self.given_up = true;
        // Not before it is told: timers may be served first. The room kept
        // for PATH_CHALLENGEs is the close's too.
        let room = self.allowance() >= SMALLEST_ROOM;
        let tells = self.state == State::Closing && !self.close_sent && room;
        if !tells && !self.is_closed() {
            self.drain_deadline = Some(now);
        }
    }

    /// The connection is over, and nobody is left to ask for its streams: what
    /// they hold goes now. How long the closing or draining period takes is
    /// the peer's to say, by the round trips it shows and its max_ack_delay,
    /// which alone makes 49 seconds of it.
    pub(crate) fn forget_streams(&mut self) {
        debug_assert!(self.has_ended());
        if self.streams.is_empty() && self.retx.is_empty() {
            return;
        }
        self.streams = StreamMap::default();
        self.send_queue.clear();
        self.buffered = 0;
        self.retx = HashMap::default();
        self.retx_spare = Vec::new();
        self.spaces[sidx(SpaceId::Data)].discard();
    }

    /// Whether this side closed the connection and has not let go of it yet.
    pub fn is_closing(&self) -> bool {
        self.state == State::Closing
    }

    /// How many more connection IDs the peer takes: [`Connection::add_cid`]
    /// that many (RFC 9000, 5.1.1). None with zero-length IDs or before
    /// the peer's transport parameters.
    pub fn cids_wanted(&self) -> usize {
        if self.local_cid.is_empty() || self.state != State::Established {
            return 0;
        }
        let Some(p) = &self.peer_params else {
            return 0;
        };
        let limit = p.active_connection_id_limit.min(MAX_LOCAL_CIDS) as usize;
        limit.saturating_sub(self.local_cids.len())
    }

    /// Issues `cid` to the peer in a NEW_CONNECTION_ID frame, so that the
    /// peer may address us by it too. It must be as long as the others and
    /// new; returns whether it was taken.
    pub fn add_cid(&mut self, cid: ConnectionId) -> bool {
        if cid.len() != self.local_cid.len() || cid.is_empty() || self.local_cids.has(&cid) {
            return false;
        }
        let seq = self.next_local_seq;
        self.next_local_seq += 1;
        let token = reset_token(&self.config, &cid);
        self.local_cids.insert(seq, cid, token);
        self.new_cids_due.push(seq);
        true
    }

    /// The peer's connection IDs we hold.
    #[cfg(test)]
    pub(crate) fn remote_cid_count(&self) -> usize {
        self.remote_cids.len()
    }

    /// The connection IDs the peer may address us by.
    pub fn local_cids(&self) -> impl Iterator<Item = &ConnectionId> {
        self.local_cids.iter().map(|(_, c, _)| c)
    }

    fn parse(buf: &[u8], cid_len: usize) -> Option<Parsed> {
        let h = packet::parse(buf, cid_len).ok()?;
        Some(Parsed {
            kind: h.kind,
            version: h.version,
            token: !h.token.is_empty(),
            scid: ConnectionId::new(h.scid)?,
            dcid: ConnectionId::new(h.dcid)?,
            pn_offset: h.pn_offset,
            len: h.len,
        })
    }

    fn handle_packet(
        &mut self,
        now: Instant,
        buf: &mut [u8],
        p: &Parsed,
    ) -> Result<(), TransportError> {
        if !matches!(p.kind, Kind::Short | Kind::VersionNegotiation) && p.version != self.version {
            // Not of this connection (RFC 9000, 5.2). The parser reads
            // version 2 as well, and who knows the Initial keys can seal a
            // packet with them under any header.
            return Ok(());
        }
        let space = match p.kind {
            Kind::Initial => SpaceId::Initial,
            Kind::Handshake => SpaceId::Handshake,
            Kind::Short => SpaceId::Data,
            Kind::ZeroRtt if self.side == Initiator::Server => SpaceId::Data,
            Kind::Retry => {
                return self.on_retry(buf, p);
            }
            Kind::VersionNegotiation => {
                self.on_version_negotiation(buf, p);
                return Ok(());
            }
            _ => return Ok(()),
        };
        let zero = p.kind == Kind::ZeroRtt;
        if self.zero_rtt_until.is_some_and(|t| now >= t) {
            self.drop_0rtt_keys();
        }
        if p.dcid != self.local_cid
            && !(self.side == Initiator::Server
                && (space == SpaceId::Initial || zero)
                && p.dcid == self.original_dcid)
            && !(p.kind == Kind::Short && self.local_cids.has(&p.dcid))
        {
            return Ok(());
        }
        if p.kind != Kind::Short && self.peer_scid.is_some_and(|scid| scid != p.scid) {
            // After the server's first Initial with handshake data, a client
            // takes no long packet from another Source Connection ID (RFC
            // 9000, 7.2): a server that set up a second connection for a
            // copy of the ClientHello answers from it, and its ServerHello
            // would bring transport parameters naming the other ID. A
            // server takes them from the ID of the client's first Initial.
            return Ok(());
        }
        if p.kind == Kind::Initial {
            let bad = match self.side {
                // Only a client's carries a token (RFC 9000, 17.2.2).
                Initiator::Client => p.token,
                // RFC 9000, 14.1.
                Initiator::Server => self.rx_len < MIN_INITIAL,
            };
            if bad {
                return Ok(());
            }
        }
        let i = sidx(space);
        let (hp, current): (
            &dyn rustls::quic::HeaderProtectionKey,
            &dyn rustls::quic::PacketKey,
        ) = if zero {
            // Early data the server took; none once it is over.
            let Some(z) = &self.zero_rtt else {
                return Ok(());
            };
            keys::pair(z)
        } else {
            let Some(keys) = &self.keys[i] else {
                // Keys not there yet (a reordered Handshake packet) or
                // gone. A client with no Handshake keys yet that gets one
                // lost the server's Initial (RFC 9002, 6.2.3): its Initial
                // probe, with the ACK the server needs to send it again,
                // goes now rather than at the PTO.
                if self.side == Initiator::Client
                    && !self.discarded[i]
                    && self.keys[sidx(SpaceId::Handshake)].is_none()
                {
                    self.speed_up(SpaceId::Initial);
                }
                return Ok(());
            };
            keys.remote()
        };
        let header = packet::Header {
            kind: p.kind,
            version: self.version,
            dcid: &[],
            scid: &[],
            token: &[],
            pn_offset: p.pn_offset,
            len: p.len,
        };
        let largest = self.spaces[i].largest_received();
        let Ok(u) = packet::unprotect(buf, &header, hp, largest) else {
            return Ok(());
        };
        // 1-RTT packets pick their key by the key phase bit (RFC 9001, 6):
        // the current key, the next one for a newer packet in the other
        // phase (the peer updated), the previous one for an older packet.
        let phase = u.first & 0x04 != 0;
        let mut update = false;
        if self.prev_remote_until.is_some_and(|t| now >= t) {
            self.prev_remote = None;
            self.prev_remote_until = None;
        }
        let newer = match self.phase_first_received {
            Some(first) => u.pn > first,
            None => self.prev_remote.is_none(),
        };
        let short = p.kind == Kind::Short;
        let key: &dyn rustls::quic::PacketKey = if !short || phase == self.key_phase {
            current
        } else if let (false, Some(prev)) = (newer, &self.prev_remote) {
            prev.as_ref()
        } else {
            // An old number whose key is gone goes this way as well: that
            // the packet was not even tried would show in the time it
            // takes, and with it the key phase bit under the header
            // protection (RFC 9001, 9.5).
            self.make_next_keys();
            let Some(next) = self.next_remote() else {
                return Ok(());
            };
            update = true;
            next
        };
        let Ok(payload) = packet::decrypt(buf, &header, &u, key) else {
            // Not authenticated: dropped without a word (RFC 9000, 12.2),
            // up to the AEAD's integrity limit (RFC 9001, 6.6).
            tell!(
                trace,
                self,
                failed = self.auth_failures + 1,
                "a packet does not open: dropped"
            );
            self.auth_failures += 1;
            if self.auth_failures > self.aead_limits.1 {
                return Err(TransportError::new(
                    code::AEAD_LIMIT_REACHED,
                    0,
                    "too many packets failed authentication",
                ));
            }
            return Ok(());
        };
        // The reserved bits, read only now that both protections are off
        // (RFC 9000, 17.2 and 17.3.1).
        let reserved = if p.kind == Kind::Short { 0x18 } else { 0x0c };
        if u.first & reserved != 0 {
            return Err(TransportError::new(
                code::PROTOCOL_VIOLATION,
                0,
                "reserved header bits set",
            ));
        }
        let pn = u.pn;
        // The first packet under new keys, below one that came under the
        // old ones (RFC 9001, 6.4).
        let first = update
            || short
                && phase == self.key_phase
                && self.phase_first_received.is_none()
                && self.prev_remote.is_some();
        if first && largest.is_some_and(|l| pn <= l) {
            return Err(TransportError::new(
                code::KEY_UPDATE_ERROR,
                0,
                "newer keys for an older packet",
            ));
        }
        self.opened += 1;
        self.rx_dcid = p.dcid;
        if update {
            self.update_keys();
        }
        if p.kind == Kind::Short {
            if phase == self.key_phase && self.phase_first_received.unwrap_or(u64::MAX) > pn {
                if self.phase_first_received.is_none() && self.prev_remote.is_some() {
                    self.prev_remote_until = Some(now + self.drain_time());
                }
                self.phase_first_received = Some(pn);
            }
            if pn >= NEXT_KEYS_AT {
                self.make_next_keys();
            }
            // The client has its 1-RTT keys: no more 0-RTT but what the
            // network held back.
            if self.zero_rtt.is_some() && self.zero_rtt_until.is_none() {
                self.zero_rtt_until = Some(now + self.drain_time());
            }
        }
        if self.spaces[i].is_duplicate(pn) {
            return Ok(());
        }
        // The client sends to the Source Connection ID of the server's
        // Initials, and holds on to it from the first one that brings
        // handshake data: msquic's server ACKs a ClientHello it cannot read
        // yet from the client's own Destination Connection ID, then sends
        // its ServerHello, and transport parameters, from another ID.
        let pick_scid =
            self.side == Initiator::Client && space == SpaceId::Initial && self.peer_scid.is_none();
        if pick_scid {
            self.remote_cid = p.scid;
            self.remote_cid_set = true;
        }
        if self.side == Initiator::Server && space == SpaceId::Handshake {
            // A Handshake packet proves the client's address (RFC 9000,
            // 8.1), and the server is done with Initial keys (RFC 9001,
            // 4.9.1).
            self.validated = true;
            self.discard(SpaceId::Initial);
        }
        self.restart_idle_timer(now);
        self.idle_restart = true;
        // From another address than the path's: the peer may have moved.
        let moved = match (self.rx_from, self.remote) {
            (Some(from), Some(r)) if from != r && p.kind == Kind::Short => {
                Some((from, pn >= self.spaces[i].largest_received().unwrap_or(0)))
            }
            _ => None,
        };
        if moved.is_none() {
            self.path_dcid = p.dcid;
        }
        self.handle_payload(now, space, p.kind, pn, &buf[payload])?;
        if space == SpaceId::Handshake && !self.early_short.is_empty() {
            self.ask_for_finished();
        }
        if pick_scid && self.hs.crypto_received(SpaceId::Initial) > 0 {
            self.peer_scid = Some(p.scid);
        }
        if let Some((from, true)) = moved {
            if self.rx_non_probing && self.state == State::Established {
                self.on_peer_migrated(now, from);
            }
        }
        Ok(())
    }

    /// The frames of an authenticated packet, `pn` in `space`.
    fn handle_payload(
        &mut self,
        now: Instant,
        space: SpaceId,
        kind: Kind,
        pn: u64,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        let i = sidx(space);
        if payload.is_empty() {
            return Err(TransportError::new(
                code::PROTOCOL_VIOLATION,
                0,
                "packet without frames",
            ));
        }
        let mut eliciting = false;
        self.rx_non_probing = false;
        self.rx_refused = false;
        self.rx_zero_rtt = kind == Kind::ZeroRtt;
        for f in frame::frames(payload) {
            let f =
                f.map_err(|e| TransportError::new(e.code(), e.frame_type, e.reason.as_str()))?;
            if !f.allowed_in(kind) {
                return Err(TransportError::new(
                    code::PROTOCOL_VIOLATION,
                    f.ty(),
                    "frame not allowed in this packet type",
                ));
            }
            eliciting |= f.ack_eliciting();
            self.rx_non_probing |= !f.probing();
            self.handle_frame(now, space, f)?;
            if matches!(self.state, State::Draining | State::Closed) {
                return Ok(());
            }
        }
        self.on_stops();
        // Data that could not be kept: the packet counts as lost, and the
        // peer sends it again, after what fills the gaps before it.
        // quinn-proto closes the connection, which a plain download over a
        // path with a long queue then does not survive.
        if self.rx_refused {
            self.spaces[i].on_refused(pn);
            return Ok(());
        }
        if !self.discarded[i] {
            self.spaces[i].on_received(now, pn, eliciting, &self.config.ack);
            if let Some(cp) = self.rx_ecn {
                self.spaces[i].on_ecn(cp, eliciting);
            }
        }
        Ok(())
    }

    /// The STOP_SENDING frames of the packet, after its others or in front
    /// of its CONNECTION_CLOSE.
    fn on_stops(&mut self) {
        if self.stops_heard.is_empty() {
            return;
        }
        for (id, error) in std::mem::take(&mut self.stops_heard) {
            self.on_stopped(id, error);
        }
    }

    /// The peer wants no more of a stream of ours (STOP_SENDING): once for
    /// each, as `Send::stop_heard` lets no second frame through.
    fn on_stopped(&mut self, id: StreamId, error: u64) {
        let send = self.streams.get_mut(&id).and_then(|s| s.send.as_mut());
        // Not of what it has already: it acknowledged all of it.
        if let Some(send) = send.filter(|s| s.reset.is_some() || !s.is_over()) {
            send.stop_requested = Some(error);
            if let Some(held) = send.abandon(error) {
                self.resets_due.push((id, error, send.buf.next_offset()));
                self.release(held);
            }
            self.events.push_back(Event::StreamStopped(id, error));
        }
        self.maybe_drop_stream(id);
    }

    fn handle_frame(
        &mut self,
        now: Instant,
        space: SpaceId,
        f: Frame<'_>,
    ) -> Result<(), TransportError> {
        let t = f.ty();
        // CONNECTION_CLOSE names the frame at fault (RFC 9000, 19.19).
        let broken = |e: stream::Error| TransportError::new(e.code, t, e.reason);
        match f {
            Frame::Padding(_) | Frame::Ping => {}
            // The space went with this very packet: a frame before this one
            // confirmed the handshake.
            Frame::Ack(_) if self.discarded[sidx(space)] => {}
            Frame::Ack(ack) => {
                let full = self.window_full();
                let acked = self.spaces[sidx(space)].on_ack(now, &ack).map_err(|_| {
                    TransportError::new(code::PROTOCOL_VIOLATION, t, "ACK of an unsent packet")
                })?;
                if space == SpaceId::Data
                    && self
                        .phase_first_sent
                        .is_some_and(|first| ack.largest >= first)
                {
                    self.phase_acked = true;
                }
                let before = self.reordering.on_ack(now, space, &ack);
                if let Some(before) = before.filter(|b| b.window() > self.cc.window()) {
                    self.cc = before;
                    self.cc.on_mtu(self.mtu.current());
                }
                if acked.packets.is_empty() {
                    // It may name a packet that is not remembered (a
                    // PATH_CHALLENGE to another address): what went long
                    // before that one is lost, and waits for no other ACK.
                    if acked.largest_increased {
                        // Mostly an ACK alone, and never more than every
                        // path carries: where all that is larger is lost,
                        // nothing else may tell of a narrower path.
                        self.mtu.on_acked(0);
                        self.detect_lost(now, space);
                    }
                    return Ok(());
                }
                // What left on another path says nothing about this one.
                let path = self.spaces[sidx(space)].path;
                let newest_here = acked.packets.last().is_some_and(|p| p.path == path);
                if acked.largest_increased {
                    let marked = acked.packets.iter().filter(|p| p.ecn).count() as u64;
                    let here = acked.packets.iter().filter(|p| p.ecn && p.path == path);
                    let failed = self.ecn.is_failed();
                    if self
                        .ecn
                        .on_ack(sidx(space), marked, here.count() as u64, ack.ecn)
                    {
                        // A CE mark: a congestion event as of the newest
                        // packet acknowledged (RFC 9002, 7.1 and B.7).
                        if let Some(p) = acked.packets.last().filter(|_| newest_here) {
                            self.ce_events += 1;
                            self.stats.congestion_events += 1;
                            self.cc.on_congestion(now, p.time);
                            self.reordering.no_undo();
                        }
                    }
                    self.ecn_was(failed);
                }
                // The window grows only while the sender is using it (RFC
                // 9002, 7.8). A flight that filled it did, though the data
                // ended since: an answer a little longer than the window is
                // all sent when the first two packets are acknowledged.
                // Nor does it when the socket had no room for what came
                // after such a packet, unless the window has none either.
                let limited = self.app_limited;
                let (filled, held) = match space {
                    SpaceId::Data if full => (self.window_filled, 0),
                    SpaceId::Data => (self.window_filled, self.held_back),
                    _ => (0, 0),
                };
                let unused = |pn| pn >= filled && (limited || pn < held);
                // How far the backoff goes back: to nothing, but for a sample
                // that came after a timeout which may be too short.
                let mut backoff = 0;
                if let Some(sample) = acked.rtt_sample.filter(|_| newest_here) {
                    let exp = match (space, &self.peer_params) {
                        (SpaceId::Data, Some(p)) => p.ack_delay_exponent,
                        _ => 3,
                    };
                    let delay = Duration::from_micros(
                        ack.delay.checked_shl(exp as u32).unwrap_or(u64::MAX),
                    );
                    let sent = now.checked_sub(sample);
                    let late = self.last_pto.is_some_and(|t| sent.is_some_and(|s| s <= t));
                    let across = late
                        .then(|| self.rtt.update_across_timeout(now, sample, delay))
                        .flatten();
                    if let Some(better) = across {
                        if !better {
                            // The path takes no longer than that, so the next
                            // timeout is not to be shorter. Reset by each such
                            // ACK it would be too short every time, and move
                            // the data to a new packet before the ACK of the
                            // last one is there, without end.
                            let mut base = self.rtt.pto_base();
                            if space == SpaceId::Data {
                                base += self.peer_max_ack_delay();
                            }
                            backoff = (0..self.pto_count)
                                .find(|&n| recovery::pto(base, n) > sample)
                                .unwrap_or(self.pto_count);
                        }
                    } else {
                        // The peer's ack delay counts in the application space
                        // only (RFC 9002, 5.3).
                        let delay = match space {
                            SpaceId::Data => delay,
                            _ => Duration::ZERO,
                        };
                        let max = self.peer_max_ack_delay();
                        self.rtt.update(now, sample, delay, max, self.confirmed);
                    }
                    if space == SpaceId::Data && !unused(ack.largest) {
                        let next = self.spaces[sidx(space)].next_pn();
                        self.cc.on_sample(sample, ack.largest, next);
                    }
                }
                for p in acked.packets {
                    let here = p.path == path;
                    if !here {
                        self.left_other_path(&p);
                    } else if p.in_flight {
                        self.in_flight = self.in_flight.saturating_sub(u64::from(p.size));
                        let size = p.size.into();
                        self.cc.on_ack(now, p.time, size, unused(p.pn), &self.rtt);
                        self.mtu.on_acked(p.size.into());
                    }
                    if let Some(mut records) = self.retx.remove(&p.token) {
                        for r in records.drain(..) {
                            if here || !matches!(r, Retx::MtuProbe(_)) {
                                self.on_acked(r);
                            }
                        }
                        self.recycle(records);
                    }
                }
                if limited {
                    self.cc.on_out_of_data(now);
                }
                // A client's PTO backoff survives an Initial ACK until it
                // knows the server validated its address (RFC 9002, 6.2.1).
                if !(self.side == Initiator::Client && space == SpaceId::Initial) {
                    self.pto_count = backoff;
                }
                self.path_given_up = None;
                self.detect_lost(now, space);
                if backoff > 0
                    && space == SpaceId::Data
                    && self.spaces[2].oldest_eliciting().is_none()
                    && !self.has_frames(space)
                {
                    // Nothing is left that a timeout is for.
                    self.pto_count = 0;
                }
            }
            Frame::Crypto { offset, data } => {
                // CRYPTO data we had already: the peer sent it again, so it
                // probably lacks ours (RFC 9002, 6.2.3).
                if space != SpaceId::Data
                    && offset + data.len() as u64 <= self.hs.crypto_received(space)
                {
                    self.speed_up(space);
                }
                self.hs.on_crypto(space, offset, data)?;
                self.handshake_progress(now)?;
            }
            Frame::Stream(s) => {
                let id = StreamId(s.id);
                if !self.recv_stream(id, t)? {
                    return Ok(());
                }
                let Some(st) = self.streams.get_mut(&id) else {
                    return Ok(());
                };
                let Some(recv) = st.recv.as_mut() else {
                    return Err(TransportError::new(
                        code::STREAM_STATE_ERROR,
                        t,
                        "STREAM on a send-only stream",
                    ));
                };
                let hole = s.offset > recv.highest();
                let data = recv.on_data(s.offset, s.data, s.fin);
                let (grew, kept) = data.map_err(broken)?;
                if hole {
                    self.spaces[sidx(space)].on_hole(&self.config.ack);
                }
                self.flow.on_received(grew).map_err(broken)?;
                self.rx_refused |= !kept;
                if recv.stopped {
                    // Nobody reads it: thrown away, the window kept open.
                    let n = recv.read(|_| {});
                    self.flow.on_consumed(n as u64);
                    self.maybe_drop_stream(id);
                } else if !st.readable_queued {
                    st.readable_queued = true;
                    self.events.push_back(Event::Readable(id));
                }
            }
            Frame::ResetStream {
                id,
                error,
                final_size,
            } => {
                let id = StreamId(id);
                if !self.recv_stream(id, t)? {
                    return Ok(());
                }
                let Some(st) = self.streams.get_mut(&id) else {
                    return Ok(());
                };
                let Some(recv) = st.recv.as_mut() else {
                    return Err(TransportError::new(
                        code::STREAM_STATE_ERROR,
                        t,
                        "RESET_STREAM on a send-only stream",
                    ));
                };
                let before = recv.reset;
                let end = recv.on_reset(error, final_size);
                let (grew, unread) = end.map_err(broken)?;
                let now_reset = before.is_none() && recv.reset.is_some();
                self.flow.on_received(grew).map_err(broken)?;
                self.flow.on_consumed(unread);
                if now_reset {
                    self.readable(id);
                    self.events.push_back(Event::StreamReset(id, error));
                }
                self.maybe_drop_stream(id);
            }
            Frame::StopSending { id, error } => {
                let id = StreamId(id);
                if !self.send_stream_frame(id, t)? {
                    return Ok(());
                }
                let send = self.streams.get_mut(&id).and_then(|s| s.send.as_mut());
                if let Some(send) = send.filter(|s| !s.stop_heard) {
                    send.stop_heard = true;
                    self.stops_heard.push((id, error));
                }
            }
            Frame::MaxData(max) => {
                // Only a raise wakes anyone, once for the datagram: it costs
                // a pass over every stream.
                self.wake_writers |= self.flow.on_max_data(max);
            }
            Frame::MaxStreamData { id, max } => {
                let id = StreamId(id);
                if !self.send_stream_frame(id, t)? {
                    return Ok(());
                }
                if let Some(send) = self.streams.get_mut(&id).and_then(|s| s.send.as_mut()) {
                    if send.on_max_data(max) {
                        self.queue_send(id);
                        if self.flow.credit() == 0 {
                            self.held_at_once(id);
                        }
                        self.writable(id);
                    }
                }
            }
            Frame::MaxStreams { dir, max } => {
                let limits = match dir {
                    frame::Dir::Bi => &mut self.bidi,
                    frame::Dir::Uni => &mut self.uni,
                };
                let was = limits.local_max;
                limits.on_max_streams(max);
                // Once for raises in a row: a frame is 3 bytes.
                if limits.local_max > was && self.events.back() != Some(&Event::StreamsAvailable) {
                    self.events.push_back(Event::StreamsAvailable);
                }
            }
            Frame::StreamsBlocked { dir, .. } => match dir {
                frame::Dir::Bi => self.bidi.on_blocked(),
                frame::Dir::Uni => self.uni.on_blocked(),
            },
            // Names a stream as STREAM does, so the same checks: past
            // MAX_STREAMS, or our send-only stream, closes the connection
            // (RFC 9000, 4.6 and 19.13).
            Frame::StreamDataBlocked { id, .. } => {
                self.recv_stream(StreamId(id), t)?;
            }
            Frame::DataBlocked(_) => {}
            Frame::NewConnectionId {
                seq,
                retire_prior_to,
                cid,
                reset_token,
            } => self.on_new_cid(t, seq, retire_prior_to, cid, reset_token)?,
            Frame::RetireConnectionId(seq) => self.on_retire_cid(t, seq)?,
            Frame::NewToken(token) => {
                if self.side == Initiator::Server {
                    return Err(TransportError::new(
                        code::PROTOCOL_VIOLATION,
                        t,
                        "NEW_TOKEN from a client",
                    ));
                }
                if !self.new_tokens.iter().any(|t| t == token) {
                    if self.new_tokens.len() == NEW_TOKENS_KEPT {
                        self.new_tokens.remove(0);
                    }
                    self.new_tokens.push(token.to_vec());
                    self.events.push_back(Event::NewToken(token.to_vec()));
                }
            }
            Frame::PathChallenge(data) => match self.rx_from {
                Some(from) if Some(from) != self.remote => {
                    // One answer to a datagram, however many challenges
                    // and packets are in it: each may be three times the
                    // size of it, and only one may.
                    let nth = self.stats.received_datagrams;
                    let owed = &mut self.off_path_responses;
                    if owed.last().is_some_and(|o| o.3 == nth) {
                        owed.pop();
                    }
                    if owed.len() < MAX_OFF_PATH_RESPONSES {
                        let probe = self.rx_dcid != self.path_dcid;
                        owed.push((from, data, self.rx_len, nth, probe));
                    }
                }
                _ => {
                    // Every challenge gets its response (RFC 9000, 8.2.2):
                    // ngtcp2 sends two at once on a new path. The newest
                    // few are kept.
                    if self.path_response.len() == MAX_PATH_RESPONSES {
                        self.path_response.pop_front();
                    }
                    self.path_response.push_back(data);
                }
            },
            Frame::PathResponse(data) => self.on_path_response(now, data),
            Frame::ConnectionClose(c) => {
                // What the writers were stopped with comes first.
                self.on_stops();
                self.ended(Closed::Peer {
                    code: c.error,
                    app: c.frame_type.is_none(),
                    reason: c.reason.to_vec(),
                });
                self.state = State::Draining;
                self.drain_deadline = Some(now + self.drain_time());
            }
            Frame::HandshakeDone => {
                if self.side == Initiator::Server {
                    return Err(TransportError::new(
                        code::PROTOCOL_VIOLATION,
                        t,
                        "HANDSHAKE_DONE from a client",
                    ));
                }
                self.confirm();
            }
            Frame::Datagram(data) | Frame::LastDatagram(data) => {
                let max = self.config.datagram_frame_size;
                // The size counts the whole frame (RFC 9221, 3).
                if !max.is_some_and(|m| f.len() as u64 <= m) {
                    return Err(TransportError::new(
                        code::PROTOCOL_VIOLATION,
                        t,
                        "DATAGRAM not negotiated or too large",
                    ));
                }
                if self.datagrams_in.is_empty() {
                    self.events.push_back(Event::Datagrams);
                }
                let data = Bytes::copy_from_slice(data);
                self.datagrams_in_bytes += queued_size(&data);
                self.datagrams_in.push_back(data);
                while self.datagrams_in_bytes > self.config.datagram_buffer {
                    let Some(d) = self.datagrams_in.pop_front() else {
                        break;
                    };
                    self.datagrams_in_bytes -= queued_size(&d);
                    self.datagrams_dropped += 1;
                }
            }
            Frame::AckFrequency { .. } | Frame::ImmediateAck => {
                // Never offered here, so of an unknown type (RFC 9000,
                // 12.4).
                return Err(TransportError::new(
                    code::FRAME_ENCODING_ERROR,
                    t,
                    "ACK frequency not negotiated",
                ));
            }
        }
        Ok(())
    }

    fn on_acked(&mut self, r: Retx) {
        match r {
            Retx::Crypto(space, range) => {
                if let Some(send) = self.hs.crypto_send(space) {
                    send.on_acked(range);
                    self.hs.settle();
                }
            }
            Retx::Stream { id, range, fin } => {
                let Some(st) = self.streams.get_mut(&id) else {
                    return;
                };
                let Some(send) = st.send.as_mut() else {
                    return;
                };
                let before = send.buf.unacked();
                send.buf.on_acked(range);
                let freed = before - send.buf.unacked();
                if fin {
                    send.fin_acked = true;
                    // Of two copies one may have been lost before.
                    send.fin_sent = true;
                }
                // Whoever waits for the acknowledgement of it all.
                if send.reset.is_none() && send.is_over() && !st.writable_queued {
                    st.writable_queued = true;
                    self.events.push_back(Event::Writable(id));
                }
                let done = st.is_done();
                self.release(freed);
                if done {
                    self.drop_stream(id);
                }
            }
            Retx::ResetStream(id, ..) => {
                if let Some(send) = self.streams.get_mut(&id).and_then(|s| s.send.as_mut()) {
                    send.reset_acked = true;
                    self.writable(id);
                    self.maybe_drop_stream(id);
                }
            }
            Retx::NewToken(token) => self.new_tokens.retain(|t| *t != token),
            Retx::HandshakeDone
            | Retx::MaxData
            | Retx::MaxStreams(_)
            | Retx::MaxStreamData(_)
            | Retx::StopSending(..) => {}
            Retx::MtuProbe(size) => {
                self.mtu.on_probe_acked(size);
                self.cc.on_mtu(self.mtu.current());
                tell!(trace, self, size, "the path carries larger datagrams");
            }
            Retx::NewCid(_) | Retx::RetireCid(_) | Retx::Blocked(_) => {}
            Retx::Ack(largest) => self.spaces[2].on_ack_acked(largest),
        }
    }

    /// `bytes` queued on streams are held no more: there may be room again
    /// for who waits to write.
    fn release(&mut self, bytes: u64) {
        self.buffered -= bytes;
        if self.room_wanted && self.buffered < self.config.send_buffer {
            self.room_wanted = false;
            self.events.push_back(Event::WriteRoom);
        }
    }

    /// A frame of a lost packet: what still matters goes again, with
    /// current values (RFC 9000, 13.3).
    fn on_lost(&mut self, r: Retx) {
        match r {
            Retx::Crypto(space, range) => {
                if !self.discarded[sidx(space)] {
                    if let Some(send) = self.hs.crypto_send(space) {
                        send.on_lost(range);
                    }
                }
            }
            Retx::Stream { id, range, fin } => {
                if let Some(send) = self.streams.get_mut(&id).and_then(|s| s.send.as_mut()) {
                    if send.reset.is_none() {
                        send.buf.on_lost(range);
                        // It rides on the last of the data resent, or goes by
                        // itself where another packet brought the data.
                        if fin && !send.fin_acked {
                            send.fin_sent = false;
                        }
                        self.queue_send(id);
                    }
                }
            }
            Retx::HandshakeDone => self.handshake_done_due = true,
            Retx::NewToken(token) => {
                // Not if another packet brought it meanwhile.
                if self.new_tokens.contains(&token) && !self.new_tokens_due.contains(&token) {
                    self.new_tokens_due.push(token);
                }
            }
            Retx::MaxData => self.flow.max_data_due = true,
            Retx::MaxStreams(Dir::Bi) => self.bidi.max_streams_due = true,
            Retx::MaxStreams(Dir::Uni) => self.uni.max_streams_due = true,
            Retx::MaxStreamData(id) => {
                let recv = self.streams.get_mut(&id).and_then(|s| s.recv.as_mut());
                if recv.is_some_and(|r| r.on_credit_lost()) {
                    self.windows_due.push(id);
                }
            }
            Retx::ResetStream(id, error, size) => {
                let due = self
                    .streams
                    .get(&id)
                    .and_then(|s| s.send.as_ref())
                    .is_some_and(|s| !s.reset_acked);
                if due && !self.resets_due.contains(&(id, error, size)) {
                    self.resets_due.push((id, error, size));
                }
            }
            Retx::MtuProbe(size) => self.mtu.on_probe_lost(size),
            Retx::NewCid(seq) => {
                if self.local_cids.get(seq).is_some() && !self.new_cids_due.contains(&seq) {
                    self.new_cids_due.push(seq);
                }
            }
            Retx::RetireCid(seq) => {
                if !self.retires_due.contains(&seq) {
                    self.retires_due.push(seq);
                }
            }
            Retx::Ack(_) => {}
            Retx::Blocked(scope) => {
                if let Some(told) = self.blocked(scope).filter(|b| **b == Blocked::Told) {
                    *told = Blocked::Due;
                    self.blocked_due.push(scope);
                }
            }
            Retx::StopSending(id, error) => {
                let open = self
                    .streams
                    .get(&id)
                    .and_then(|s| s.recv.as_ref())
                    .is_some_and(|r| !r.is_over());
                if open && !self.stops_due.contains(&(id, error)) {
                    self.stops_due.push((id, error));
                }
            }
        }
    }

    fn peer_max_ack_delay(&self) -> Duration {
        Duration::from_millis(self.peer_params.as_ref().map_or(25, |p| p.max_ack_delay))
    }

    /// Declares lost what the packet and time thresholds say is lost in
    /// `space`, sends its frames again and tells congestion control.
    fn detect_lost(&mut self, now: Instant, space: SpaceId) {
        let delay = self.rtt.loss_delay(self.reordering.time_threshold());
        let threshold = self.reordering.packet_threshold();
        let lost = self.spaces[sidx(space)].detect_lost(now, delay, threshold);
        if lost.is_empty() {
            return;
        }
        let mut newest = None;
        let mut newest_before = None;
        // When the first ack-eliciting packet of an outage went out, for
        // persistent congestion: one sent since the first round-trip sample,
        // with nothing acknowledged that was sent after it. ACKs that are
        // lost too, numbers left out and MTU probes do not end the outage.
        let mut outage: Option<Instant> = None;
        let mut heard = false;
        let mut persistent = false;
        let max_ack_delay = self.peer_max_ack_delay();
        let failed = self.ecn.is_failed();
        let mut smallest = u16::MAX;
        // Those the window is made smaller for.
        let mut congestion = Vec::new();
        for p in &lost {
            if std::mem::replace(&mut heard, p.heard_after) {
                outage = None;
            }
            let mut records = self.retx.remove(&p.token).unwrap_or_default();
            // A lost MTU probe says the path is narrower, not congested
            // (RFC 9000, 14.4).
            let probe = records.iter().any(|r| matches!(r, Retx::MtuProbe(_)));
            if p.path != self.spaces[sidx(space)].path {
                // The frames go again. It is news of the path to go back
                // to at most.
                let prev = self.left_other_path(p);
                if prev.is_some() && p.in_flight && !probe {
                    newest_before = newest_before.max(Some(p.time));
                }
                for r in records.drain(..) {
                    if !matches!(r, Retx::MtuProbe(_)) {
                        self.on_lost(r);
                    }
                }
                self.recycle(records);
                if !probe {
                    self.lost_packets += 1;
                    self.stats.lost_bytes += u64::from(p.size);
                }
                continue;
            }
            for r in records.drain(..) {
                self.on_lost(r);
            }
            self.recycle(records);
            if p.in_flight {
                self.in_flight = self.in_flight.saturating_sub(u64::from(p.size));
            }
            if p.ecn {
                self.ecn.on_marked_lost();
            }
            if probe {
                continue;
            }
            self.lost_packets += 1;
            self.stats.lost_bytes += u64::from(p.size);
            if p.in_flight {
                newest = Some(newest.map_or(p.time, |t: Instant| t.max(p.time)));
                smallest = smallest.min(p.size);
                congestion.push(p.pn);
            }
            if p.ack_eliciting && self.rtt.first_sample.is_some_and(|t| p.time >= t) {
                let first = *outage.get_or_insert(p.time);
                persistent |=
                    recovery::persistent_congestion(&self.rtt, max_ack_delay, first, p.time);
            }
        }
        self.ecn_was(failed);
        if let (Some(sent), Some(prev)) = (newest_before, &mut self.prev_path) {
            prev.cc.on_congestion(now, sent);
        }
        if let Some(sent) = newest {
            self.stats.congestion_events += 1;
            tell!(
                trace,
                self,
                ?space,
                packets = lost.len(),
                "packets are lost"
            );
            let before = self.cc.clone();
            let reduced = self.cc.on_congestion(now, sent);
            let (lost, before) = (congestion.into_iter(), reduced.then_some(before));
            self.reordering
                .on_lost(space, lost, before, now + self.pto());
            // Not into a queue that just overflowed: it would be dropped.
            self.resend_now |= reduced && !self.rtt.queued();
            if persistent {
                self.cc.on_persistent_congestion();
                self.reordering.no_undo();
                self.rtt.renew_min();
            }
            if self.mtu.on_lost(now, smallest.into()) {
                self.cc.on_mtu(self.mtu.current());
                let size = self.mtu.current();
                tell!(
                    debug,
                    self,
                    size,
                    "large datagrams no longer arrive: smaller ones from now on"
                );
            }
        }
    }

    /// Whether ECN was given up already, before what was just learnt.
    fn ecn_was(&self, failed: bool) {
        if !failed && self.ecn.is_failed() {
            tell!(
                debug,
                self,
                "no ECN: the path or the peer does not keep the marks"
            );
        }
    }

    /// The loss detection timer (RFC 9002, 6.2 and A.8): the earliest time
    /// threshold of a space, else the probe timeout. `true` with a loss
    /// time, `false` with a PTO.
    fn loss_timer(&self) -> Option<(Instant, SpaceId, bool)> {
        let loss = SPACES
            .into_iter()
            .filter_map(|s| self.spaces[sidx(s)].loss_time.map(|t| (t, s)))
            .min_by_key(|(t, _)| *t);
        if let Some((t, s)) = loss {
            return Some((t, s, true));
        }
        // A server held by the amplification limit sends nothing, so it
        // arms nothing either.
        if self.held() {
            return None;
        }
        let mut best: Option<(Instant, SpaceId)> = None;
        for s in SPACES {
            let i = sidx(s);
            if self.keys[i].is_none() {
                continue;
            }
            let last = match self.spaces[i].last_eliciting() {
                Some(last) => last,
                // Handshake data found lost waits for the window, and what
                // fills the window may be 1-RTT data that the peer cannot
                // read before it has the handshake: then nothing else moves
                // the connection on. A probe needs no room (RFC 9002, 7.5).
                None if s != SpaceId::Data && self.hs_send_pending(s) && self.window_full() => {
                    self.spaces[i].last_asked().unwrap_or(self.last_sent)
                }
                None => continue,
            };
            let mut base = self.rtt.pto_base();
            if s == SpaceId::Data {
                // Application data is not probed before the handshake is
                // confirmed, and its PTO includes max_ack_delay.
                if !self.confirmed {
                    continue;
                }
                base += self.peer_max_ack_delay();
            }
            let t = last + recovery::pto(base, self.pto_count);
            if best.is_none_or(|(b, _)| t < b) {
                best = Some((t, s));
            }
        }
        if best.is_none()
            && self.side == Initiator::Client
            && !self.confirmed
            && self.spaces[sidx(SpaceId::Handshake)]
                .largest_acked()
                .is_none()
        {
            // The client's anti-deadlock probe (RFC 9002, 6.2.2.1): until
            // it knows the server validated its address, it keeps a PTO
            // armed with nothing in flight.
            let s = if self.keys[sidx(SpaceId::Handshake)].is_some() {
                SpaceId::Handshake
            } else {
                SpaceId::Initial
            };
            if self.keys[sidx(s)].is_some() {
                let t = self.last_sent + recovery::pto(self.rtt.pto_base(), self.pto_count);
                best = Some((t, s));
            }
        }
        best.map(|(t, s)| (t, s, false))
    }

    /// Sends `space`'s unacknowledged CRYPTO data again now, in a probe,
    /// a few times per connection only: an endpoint that always answered
    /// what it cannot use would keep a loop of packets going.
    fn speed_up(&mut self, space: SpaceId) {
        if self.speedups == 0 || self.confirmed {
            return;
        }
        let i = sidx(space);
        if !self.crypto_again(space) {
            return;
        }
        self.speedups -= 1;
        self.probes[i] = self.probes[i].max(1);
    }

    /// The client sends 1-RTT packets and its Finished has not come: most
    /// likely it is lost, and nothing of ours need be in flight. A probe that
    /// acknowledges what did come tells the client so within a round trip,
    /// where it would wait for its PTO; or draws the ACK to acknowledge.
    fn ask_for_finished(&mut self) {
        let hs = sidx(SpaceId::Handshake);
        if self.speedups == 0 || self.state != State::Handshaking || self.keys[hs].is_none() {
            return;
        }
        self.spaces[hs].ack_again();
        // What comes with more in one turn is asked for once.
        if self.probes[hs] == 0 {
            self.probes[hs] = 1;
            self.speedups -= 1;
        }
    }

    /// Queues `space`'s unacknowledged CRYPTO data to go again; `false`
    /// when there is none.
    fn crypto_again(&mut self, space: SpaceId) -> bool {
        let unacked: Vec<Retx> = self.spaces[sidx(space)]
            .sent()
            .filter(|p| p.ack_eliciting)
            .filter_map(|p| self.retx.get(&p.token))
            .flatten()
            .filter(|r| matches!(r, Retx::Crypto(..)))
            .cloned()
            .collect();
        if unacked.is_empty() {
            return false;
        }
        for r in unacked {
            self.on_lost(r);
        }
        true
    }

    /// A PTO fired in `space`: two ack-eliciting probes, with new data where
    /// there is some and else the data of the oldest packets in flight again
    /// (RFC 9002, 6.2.4). Handshake data is no use to the peer before what
    /// comes first in it, so there the oldest goes again in any case.
    fn on_pto(&mut self, space: SpaceId) {
        self.pto_count += 1;
        self.last_pto = Some(self.last_sent);
        tell!(
            trace,
            self,
            ?space,
            times = self.pto_count,
            "no answer in time: a probe"
        );
        self.answered_past_window = false;
        // Probes and what follows go unmarked until a marked packet is
        // answered: a path that drops marks must not hold the handshake.
        self.ecn.on_pto();
        self.probes[sidx(space)] = 2;
        if self.pto_count > 1 {
            self.ask_given_up();
        }
        if space == SpaceId::Data {
            // The peer may have had all that was sent before: with a number
            // missing in front of it one probe is acknowledged at once, and
            // does not wait for a second packet (RFC 9000, 13.2.1).
            self.spaces[2].skip_number();
            // The ACK of what the peer sent may be lost as well, and nothing
            // else sends it again: the peer would hear these probes, and back
            // its own PTO off all the while.
            self.spaces[2].ack_again();
            if self.frames_to_send() {
                // Most often the ACK was lost, and what is in flight would
                // arrive twice. If not, the ACK of a probe says what is lost.
                return;
            }
        }
        if space == SpaceId::Handshake && self.keys[2].is_some() {
            // A client waiting for HANDSHAKE_DONE: its probes are Handshake
            // packets the server, done with those keys, no longer reads,
            // and its 1-RTT ACKs went out alone, never to go again. One
            // rides along, or the server, hearing nothing, backs its PTO
            // off to the idle timeout while the client still answers.
            self.spaces[2].ack_again();
        }
        if space == SpaceId::Handshake && self.side == Initiator::Server {
            self.spaces[1].ack_again();
        }
        self.send_oldest_again(space);
    }

    /// The next datagram is a probe: what the next space has in flight goes
    /// along in the room that is left, in each of the two (RFC 9002, 6.2.4).
    /// The peer may have the keys of one of the two spaces alone, and lost
    /// with the same datagram it would wait for a timeout of its own, a
    /// round trip later. A server's ACK of the ClientHello does so too.
    fn probe_along(&mut self) {
        let next = if self.probes[sidx(SpaceId::Initial)] > 0 {
            // Not a client: servers that set up two connections for one
            // ClientHello number their packets alike, and would take the
            // ACK of one for that of the other.
            if self.side == Initiator::Server {
                self.spaces[sidx(SpaceId::Initial)].ack_again();
            }
            if self.keys[sidx(SpaceId::Handshake)].is_some() {
                SpaceId::Handshake
            } else if self.sends_0rtt() {
                SpaceId::Data
            } else {
                return;
            }
        } else if self.probes[sidx(SpaceId::Handshake)] > 0 && self.keys[2].is_some() {
            SpaceId::Data
        } else {
            return;
        };
        if !self.has_frames(next) {
            self.send_oldest_again(next);
        }
    }

    /// The data of the two oldest packets of `space` that still carry some
    /// goes again, taken out of them (RFC 9002, 6.2.4): left in, the same
    /// packets would be picked at every PTO, and what came after them, a
    /// response say, never.
    fn send_oldest_again(&mut self, space: SpaceId) {
        let i = sidx(space);
        let tokens: Vec<u32> = self.spaces[i]
            .sent()
            .filter(|p| p.ack_eliciting)
            .map(|p| p.token)
            .collect();
        let mut taken = 0;
        for token in tokens {
            if taken == 2 {
                break;
            }
            let Some(records) = self.retx.get_mut(&token) else {
                continue;
            };
            if records.iter().all(Retx::stays) {
                continue;
            }
            let mut again = self.retx_spare.pop().unwrap_or_default();
            again.extend(records.iter().filter(|r| !r.stays()).cloned());
            records.retain(Retx::stays);
            if records.is_empty() {
                if let Some(empty) = self.retx.remove(&token) {
                    self.recycle(empty);
                }
            }
            for r in again.drain(..) {
                self.on_lost(r);
            }
            self.recycle(again);
            taken += 1;
        }
    }

    /// Unless there is something to send in 1-RTT packets, queues the data of
    /// the oldest packet in flight that still has some to go again, and
    /// leaves it there: whichever of the two arrives will do.
    #[cold]
    fn data_again(&mut self) {
        let tokens: Vec<u32> = self.spaces[2].sent().map(|p| p.token).collect();
        for token in tokens {
            if self.frames_to_send() {
                return;
            }
            for r in self.retx.get(&token).cloned().unwrap_or_default() {
                if !r.stays() {
                    self.on_lost(r);
                }
            }
        }
    }

    fn handshake_progress(&mut self, now: Instant) -> Result<(), TransportError> {
        // A client's rustls holds the remembered parameters until the
        // server's arrive with its Finished, before the 1-RTT keys.
        let server = self.side == Initiator::Server;
        if self.peer_params.is_none() && server {
            if let Some(params) = self.hs.peer_params() {
                self.apply_peer_params(params?)?;
            }
        }
        if server && !self.early && self.keys[2].is_none() {
            if let Some(keys) = self.hs.zero_rtt_keys() {
                self.zero_rtt = Some(keys);
                self.early = true;
            }
        }
        while let Some(e) = self.hs.poll_event() {
            match e {
                TlsEvent::HandshakeKeys(keys) => self.keys[1] = Some(SpaceKeys::Made(keys)),
                TlsEvent::OneRttKeys { keys, next, raw } => {
                    self.aead_limits = (
                        keys.local.packet.confidentiality_limit(),
                        keys.remote.packet.integrity_limit(),
                    );
                    self.keys[2] = Some(SpaceKeys::Made(keys));
                    self.spaces[2].skip_numbers();
                    self.raw_keys = raw;
                    self.next_secrets = Some(next);
                    if !server {
                        if let Some(params) = self.hs.peer_params() {
                            self.apply_peer_params(params?)?;
                        }
                        self.end_0rtt()?;
                    }
                }
                TlsEvent::Complete => {
                    if self.state != State::Handshaking {
                        // Over already: the CONNECTION_CLOSE came first.
                        continue;
                    }
                    self.state = State::Established;
                    self.handshake_until = None;
                    self.restart_idle_timer(now);
                    tell!(debug, self, side = ?self.side, to = at(self.remote), "connected");
                    self.events.push_back(Event::Connected);
                    if self.side == Initiator::Server {
                        // The server confirms the handshake when it completes
                        // (RFC 9001, 4.1.2) and tells the client.
                        self.handshake_done_due = true;
                        self.confirm();
                    }
                }
            }
        }
        self.hs.settle();
        Ok(())
    }

    /// Client, with the 1-RTT keys: 0-RTT is over (RFC 9001, 4.9.3). The
    /// early data the server accepted stays, and its limits may not have
    /// shrunk (RFC 9000, 7.4.1); refused, it is gone with its streams.
    fn end_0rtt(&mut self) -> Result<(), TransportError> {
        self.zero_rtt = None;
        let Some(old) = self.remembered.take() else {
            return Ok(());
        };
        self.early_accepted = self.hs.early_data_accepted();
        if self.early_accepted {
            let new = self
                .peer_params
                .as_ref()
                .expect("applied with the 1-RTT keys");
            if new.initial_max_data < old.initial_max_data
                || new.initial_max_stream_data_bidi_remote < old.initial_max_stream_data_bidi_remote
                || new.initial_max_stream_data_uni < old.initial_max_stream_data_uni
                || new.initial_max_streams_bidi < old.initial_max_streams_bidi
                || new.initial_max_streams_uni < old.initial_max_streams_uni
                || new.max_datagram_frame_size.unwrap_or(0)
                    < old.max_datagram_frame_size.unwrap_or(0)
            {
                return Err(TransportError::new(
                    code::PROTOCOL_VIOLATION,
                    0,
                    "limits shrank under accepted 0-RTT data",
                ));
            }
            // The streams opened meanwhile got the remembered limits; the
            // new ones may be higher, and the server, which counts from
            // them, may not send MAX_STREAM_DATA before it is far past the
            // old.
            let mut raised: Vec<StreamId> = self
                .streams
                .iter_mut()
                .filter(|(id, _)| id.initiator() == Initiator::Client)
                .filter_map(|(id, s)| {
                    let max = match id.dir() {
                        Dir::Bi => new.initial_max_stream_data_bidi_remote,
                        Dir::Uni => new.initial_max_stream_data_uni,
                    };
                    s.send.as_mut()?.on_max_data(max).then_some(*id)
                })
                .collect();
            raised.sort_unstable();
            for id in raised {
                self.queue_send(id);
                self.writable(id);
            }
            return Ok(());
        }
        // Refused: the 0-RTT packets will never be acknowledged, and
        // nothing in them is sent again.
        tell!(debug, self, "the server refused the early data");
        for sent in self.spaces[2].refused_early() {
            if sent.in_flight {
                self.in_flight = self.in_flight.saturating_sub(u64::from(sent.size));
            }
            self.retx.remove(&sent.token);
        }
        self.streams.clear();
        self.send_queue.clear();
        self.windows_due.clear();
        self.blocked_due.clear();
        self.release(self.buffered);
        self.accept_queue.clear();
        self.resets_due.clear();
        self.stops_due.clear();
        let new = self
            .peer_params
            .as_ref()
            .expect("applied with the 1-RTT keys");
        self.bidi = Limits::new(0, self.config.max_streams_bidi);
        self.bidi.on_max_streams(new.initial_max_streams_bidi);
        self.uni = Limits::new(0, self.config.max_streams_uni);
        self.uni.on_max_streams(new.initial_max_streams_uni);
        self.flow = ConnFlow::new(0, self.config.conn_window);
        self.flow.on_max_data(new.initial_max_data);
        self.events.push_back(Event::ZeroRttRejected);
        Ok(())
    }

    fn apply_peer_params(&mut self, p: TransportParams) -> Result<(), TransportError> {
        let bad = |reason: &str| {
            TransportError::new(code::TRANSPORT_PARAMETER_ERROR, 0, reason.to_string())
        };
        // RFC 9000, 7.3: the IDs the peer used must match what it says.
        if p.initial_scid != Some(self.remote_cid) {
            return Err(bad("initial_source_connection_id does not match"));
        }
        if self.side == Initiator::Client {
            if p.original_dcid != Some(self.original_dcid) {
                return Err(bad("original_destination_connection_id does not match"));
            }
            if p.retry_scid != self.retry_scid {
                return Err(bad("retry_source_connection_id does not match the Retry"));
            }
        }
        // RFC 9368, 4: so that nobody on the path changed the version.
        let chosen = p.version_information.as_ref().map(|v| v.chosen);
        if chosen.is_some_and(|v| v != self.version) {
            return Err(TransportError::new(
                code::VERSION_NEGOTIATION_ERROR,
                0,
                "the chosen version is not the one in use",
            ));
        }
        let token = match self.side {
            Initiator::Client => p.stateless_reset_token,
            Initiator::Server => None,
        };
        if self.remote_cid.is_empty() {
            // RFC 9000, 18.2: a preferred address needs an ID to go with.
            if p.preferred_address.is_some() {
                return Err(bad("a preferred address without connection IDs"));
            }
            // The one ID there will be, and it has a token too.
            self.remote_token = token;
        } else {
            self.remote_cids.insert(0, self.remote_cid, token);
            // The ID that comes with a preferred address is the second one
            // (RFC 9000, 5.1.1), whether we ever go to that address or not.
            if let Some(a) = p.preferred_address.as_ref() {
                self.remote_cids.insert(1, a.cid, Some(a.reset_token));
            }
            self.sync_remote_token();
        }
        self.mtu.set_peer_max(p.max_udp_payload_size);
        self.flow.on_max_data(p.initial_max_data);
        self.bidi.on_max_streams(p.initial_max_streams_bidi);
        self.uni.on_max_streams(p.initial_max_streams_uni);
        self.peer_params = Some(PeerParams::from(&p));
        Ok(())
    }

    /// Starts a key update (RFC 9001, 6.1) if one may start: the handshake
    /// is confirmed and a packet sent with the current key was
    /// acknowledged. Returns whether it started. Updates also start on
    /// their own after [`Config::key_update_after`] packets.
    pub fn initiate_key_update(&mut self) -> bool {
        if !self.may_update_keys() {
            return false;
        }
        self.update_keys();
        self.own_key_updates += 1;
        true
    }

    /// A client sending early data: Data space packets go out as 0-RTT.
    fn sends_0rtt(&self) -> bool {
        self.side == Initiator::Client && self.zero_rtt.is_some() && self.keys[2].is_none()
    }

    fn may_update_keys(&self) -> bool {
        self.confirmed && self.phase_acked && self.next_secrets.is_some()
    }

    /// Packets one 1-RTT key protects before we update it.
    fn key_update_threshold(&self) -> u64 {
        let limit = self.aead_limits.0.saturating_sub(CLOSES);
        self.config
            .key_update_after
            .unwrap_or(limit - limit / 8)
            .min(limit)
    }

    /// The server is done with early data.
    fn drop_0rtt_keys(&mut self) {
        self.zero_rtt = None;
        self.zero_rtt_until = None;
    }

    /// The peer's key of the next key phase, if it is made.
    fn next_remote(&self) -> Option<&dyn rustls::quic::PacketKey> {
        if let Some(next) = &self.next_keys {
            return Some(&*next.remote);
        }
        match &self.keys[2] {
            Some(SpaceKeys::Again(keys)) => keys.next_remote(),
            _ => None,
        }
    }

    /// Has the keys of the next key phase made, if they are not yet.
    #[inline]
    fn make_next_keys(&mut self) {
        if self.next_remote().is_none() {
            self.next_keys_made();
        }
    }

    #[cold]
    fn next_keys_made(&mut self) {
        let Some(secrets) = &mut self.next_secrets else {
            return;
        };
        let next = secrets.next_packet_keys();
        let raw = match &mut self.keys[2] {
            Some(SpaceKeys::Again(keys)) => Some(keys.raw_mut()),
            _ => self.raw_keys.as_deref_mut(),
        };
        Raw::next_made(raw, &next);
        self.next_keys = Some(next);
    }

    /// 1-RTT keys made again after a rest, as they were before the first:
    /// each on its own, and those of the next key phase in `next_keys`.
    fn keys_apart(&mut self) {
        if let Some(SpaceKeys::Again(_)) = &self.keys[2] {
            if let Some(SpaceKeys::Again(keys)) = self.keys[2].take() {
                let (keys, next, raw) = keys.apart();
                self.keys[2] = Some(SpaceKeys::Made(keys));
                self.raw_keys = Some(raw);
                self.next_keys = next.or(self.next_keys.take());
            }
        }
    }

    /// Moves to the next key phase (RFC 9001, 6), ours or the peer's: both
    /// directions take the next keys, the peer's old key stays for a while
    /// (`prev_remote_until`), for packets it sent before it followed.
    fn update_keys(&mut self) {
        self.make_next_keys();
        self.keys_apart();
        let (Some(next), Some(SpaceKeys::Made(keys))) =
            (self.next_keys.take(), self.keys[2].as_mut())
        else {
            return;
        };
        let old = std::mem::replace(&mut keys.remote.packet, next.remote);
        keys.local.packet = next.local;
        self.prev_remote = Some(old);
        self.prev_remote_until = None;
        self.key_phase = !self.key_phase;
        self.key_updates += 1;
        tell!(debug, self, nth = self.key_updates, "new keys");
        if let Some(raw) = &mut self.raw_keys {
            raw.update();
        }
        self.make_next_keys();
        self.phase_first_sent = None;
        self.phase_acked = false;
        self.phase_sent = 0;
        self.phase_first_received = None;
    }

    fn confirm(&mut self) {
        if !self.confirmed {
            self.confirmed = true;
            // RFC 9001, 4.9.2: Handshake keys go once confirmed.
            self.discard(SpaceId::Initial);
            self.discard(SpaceId::Handshake);
            self.spaces.drop_early();
        }
    }

    fn discard(&mut self, space: SpaceId) {
        let i = sidx(space);
        if !self.discarded[i] {
            self.discarded[i] = true;
            self.keys[i] = None;
            self.hs.discard(space);
            for p in self.spaces[i].discard() {
                if p.in_flight {
                    self.in_flight = self.in_flight.saturating_sub(u64::from(p.size));
                }
                self.retx.remove(&p.token);
            }
            self.probes[i] = 0;
            self.pto_count = 0;
        }
    }

    /// The smaller of the two sides' idle timeouts, where zero is none, at
    /// least three PTOs so that a slow path does not look idle (RFC 9000,
    /// 10.1). A handshake always has one: whoever started it may be gone,
    /// or never was.
    fn idle_timeout(&self) -> Option<Duration> {
        let peer = self.peer_params.as_ref().map_or(0, |p| p.max_idle_timeout);
        let agreed = [self.config.idle_timeout, Duration::from_millis(peer)]
            .into_iter()
            .filter(|t| !t.is_zero())
            .min()
            .or((self.state == State::Handshaking).then_some(HANDSHAKE_TIMEOUT))?;
        Some(agreed.max((self.rtt.pto_base() + self.peer_max_ack_delay()) * 3))
    }

    fn restart_idle_timer(&mut self, now: Instant) {
        let idle = self.idle_timeout().and_then(|t| now.checked_add(t));
        self.idle_deadline = idle.into_iter().chain(self.handshake_until).min();
    }

    /// Three times the current PTO (RFC 9000, 10.2).
    fn drain_time(&self) -> Duration {
        (self.rtt.pto_base() + self.peer_max_ack_delay()) * 3
    }

    /// Checks that a frame may name stream `id`, opening the peer's streams
    /// up to it. `Ok(false)`: the stream was closed and dropped, so the frame
    /// is late (a retransmission) and changes nothing.
    fn known_stream(&mut self, id: StreamId, t: u64) -> Result<bool, TransportError> {
        if self.streams.contains_key(&id) {
            return Ok(true);
        }
        if id.initiator() == self.side {
            // One of ours: not opened yet, or already closed and dropped.
            let limits = if id.dir() == Dir::Bi {
                &self.bidi
            } else {
                &self.uni
            };
            if id.index() >= limits.local_opened {
                return Err(TransportError::new(
                    code::STREAM_STATE_ERROR,
                    t,
                    "stream not opened",
                ));
            }
            return Ok(false);
        }
        self.open_remote(id, t)
    }

    /// Same for frames about the peer's sending half (STREAM,
    /// RESET_STREAM), which our unidirectional streams do not have.
    fn recv_stream(&mut self, id: StreamId, t: u64) -> Result<bool, TransportError> {
        if id.initiator() == self.side && id.dir() == Dir::Uni {
            return Err(TransportError::new(
                code::STREAM_STATE_ERROR,
                t,
                "send-only stream",
            ));
        }
        self.known_stream(id, t)
    }

    /// Same for frames about our sending half (MAX_STREAM_DATA,
    /// STOP_SENDING).
    fn send_stream_frame(&mut self, id: StreamId, t: u64) -> Result<bool, TransportError> {
        if id.initiator() != self.side && id.dir() == Dir::Uni {
            return Err(TransportError::new(
                code::STREAM_STATE_ERROR,
                t,
                "receive-only stream",
            ));
        }
        self.known_stream(id, t)
    }

    /// Opens stream `id` of the peer's and those before it. False if it was
    /// open once and is gone.
    fn open_remote(&mut self, id: StreamId, t: u64) -> Result<bool, TransportError> {
        let peer = self.peer_params.as_ref().ok_or_else(|| {
            TransportError::new(
                code::PROTOCOL_VIOLATION,
                t,
                "stream before transport parameters",
            )
        })?;
        let (limits, send_max) = match id.dir() {
            Dir::Bi => (
                &mut self.bidi,
                Some(peer.initial_max_stream_data_bidi_local),
            ),
            Dir::Uni => (&mut self.uni, None),
        };
        let opened = limits
            .open_remote(id.index())
            .map_err(|e| TransportError::new(e.code, t, e.reason))?;
        let window = match id.dir() {
            Dir::Bi => self.config.stream_window,
            Dir::Uni => self.config.stream_window,
        };
        let new = !opened.is_empty();
        for index in opened {
            let sid = StreamId::new(id.initiator(), id.dir(), index);
            self.streams.insert(
                sid,
                Box::new(StreamState {
                    send: send_max.map(Send::new),
                    recv: Some(Recv::new(window)),
                    early: self.rx_zero_rtt,
                    readable_queued: false,
                    writable_queued: false,
                }),
            );
            self.accept_queue.push_back(sid);
            self.events.push_back(Event::StreamOpened(sid));
        }
        Ok(new)
    }

    /// Tells of the streams that a raised MAX_DATA gives credit to (see
    /// [`Connection::send_credit`]). One held back by its own limit is left
    /// out: told of, it would take the peer to read a stream that it does
    /// not. The driver's writers wait for room ([`Event::WriteRoom`]), not
    /// for this.
    fn wake_writers(&mut self) {
        self.wake_writers = false;
        let writes = |s: &Send| !s.fin && s.reset.is_none() && s.credit() > 0;
        let mut ids: Vec<_> = self
            .streams
            .iter()
            .filter(|(_, s)| s.send.as_ref().is_some_and(writes))
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        for id in ids {
            self.writable(id);
        }
    }

    fn maybe_drop_stream(&mut self, id: StreamId) {
        if self.streams.get(&id).is_some_and(|s| s.is_done()) {
            self.drop_stream(id);
        }
    }

    /// Forgets a stream that is done.
    fn drop_stream(&mut self, id: StreamId) {
        let gone = stream::remove_stream(&mut self.streams, id);
        // Its last packet was full: it holds a place for the next.
        if let Some(send) = gone.as_ref().and_then(|s| s.send.as_ref()) {
            if send.queued {
                self.send_queue.remove(send.priority, id);
            }
        }
        // What the application never read (reset or stopped) counts as
        // read, or the connection's window would shrink for good.
        if let Some(recv) = gone.and_then(|s| s.recv) {
            self.flow.on_consumed(recv.unread());
        }
        if id.initiator() != self.side {
            match id.dir() {
                Dir::Bi => self.bidi.on_remote_closed(),
                Dir::Uni => self.uni.on_remote_closed(),
            }
        }
    }

    // ------------------------------------------------------------ streams

    /// Opens a stream of ours, if the peer's limit allows. A client that
    /// sends early data may before the handshake completes, and a server
    /// as soon as it has its 1-RTT keys (RFC 9001, 5.7).
    pub fn open(&mut self, dir: Dir) -> Option<StreamId> {
        let early = match self.side {
            Initiator::Client => self.zero_rtt.is_some(),
            Initiator::Server => self.keys[2].is_some(),
        };
        if self.state != State::Established && !early {
            return None;
        }
        let peer = self.peer_params.as_ref().or(self.remembered.as_deref())?;
        let (limits, send_max) = match dir {
            Dir::Bi => (&mut self.bidi, peer.initial_max_stream_data_bidi_remote),
            Dir::Uni => (&mut self.uni, peer.initial_max_stream_data_uni),
        };
        let Some(index) = limits.open_local() else {
            self.held_up(Scope::Streams(dir));
            return None;
        };
        let id = StreamId::new(self.side, dir, index);
        let recv = (dir == Dir::Bi).then(|| Recv::new(self.config.stream_window));
        self.streams.insert(
            id,
            Box::new(StreamState {
                send: Some(Send::new(send_max)),
                recv,
                early: false,
                readable_queued: false,
                writable_queued: false,
            }),
        );
        Some(id)
    }

    /// The next stream the peer opened.
    pub fn accept_stream(&mut self) -> Option<StreamId> {
        let id = self.accept_queue.pop_front()?;
        shed!(self.accept_queue);
        Some(id)
    }

    fn send_half(&mut self, id: StreamId) -> Option<&mut Send> {
        self.streams.get_mut(&id)?.send.as_mut()
    }

    /// Queues `data` on a stream. Flow control is the caller's to respect
    /// ([`Connection::send_credit`]); what is queued past it waits.
    pub fn write(&mut self, id: StreamId, data: Bytes) -> bool {
        let send = self.streams.get_mut(&id).and_then(|s| s.send.as_mut());
        match send {
            Some(s) if !s.fin && s.reset.is_none() => {
                self.buffered += data.len() as u64;
                s.buf.push(data);
                self.send_queue.queue(id, s);
                // Held up at once, it gets no turn to find that out.
                if s.buf.next_offset() >= s.max_data || self.flow.credit() == 0 {
                    self.held_at_once(id);
                }
                true
            }
            _ => false,
        }
    }

    /// The application has more to write to a stream than the peer's limit
    /// on it takes ([`Connection::stream_credit`]).
    pub(crate) fn wants_credit(&mut self, id: StreamId) {
        self.held_up(Scope::Stream(id));
    }

    /// Whether the peer is still to be told that a limit holds us up.
    pub(crate) fn tells_of_limits(&self) -> bool {
        !self.blocked_due.is_empty()
    }

    /// [`Connection::held_up`] for what a stream could not send now, if there
    /// is something.
    #[cold]
    fn held_at_once(&mut self, id: StreamId) {
        match self.sending(id).filter(|s| s.buf.has_new()) {
            Some(s) if s.buf.next_offset() >= s.max_data => self.held_up(Scope::Stream(id)),
            Some(_) if self.flow.credit() == 0 => self.held_up(Scope::Connection),
            _ => {}
        }
    }

    /// A limit of the peer's holds something up: it is told, if it was not
    /// (RFC 9000, 4.1 and 4.6).
    #[cold]
    fn held_up(&mut self, scope: Scope) {
        if self.blocked(scope).is_some_and(Blocked::hit) {
            self.blocked_due.push(scope);
        }
    }

    /// What the peer was told of a limit, if it still matters.
    fn blocked(&mut self, scope: Scope) -> Option<&mut Blocked> {
        Some(match scope {
            Scope::Connection => &mut self.flow.blocked,
            Scope::Stream(id) => {
                let send = self.send_half(id).filter(|s| s.reset.is_none())?;
                &mut send.blocked
            }
            Scope::Streams(Dir::Bi) => &mut self.bidi.blocked,
            Scope::Streams(Dir::Uni) => &mut self.uni.blocked,
        })
    }

    /// Bytes [`Connection::write`] may still queue before the connection
    /// holds [`Config::send_buffer`] of them unacknowledged.
    pub fn write_room(&self) -> u64 {
        self.config.send_buffer.saturating_sub(self.buffered)
    }

    /// Asks for [`Event::WriteRoom`] once acknowledgements make room.
    pub fn want_room(&mut self) {
        self.room_wanted = true;
    }

    /// Every contiguous byte that came on a stream, at once; `None` when
    /// none is there (see [`Connection::is_finished`] and
    /// [`Connection::recv_reset`]) or the stream has no receiving half.
    pub fn read_chunk(&mut self, id: StreamId) -> Option<Bytes> {
        match self.read_next(id, false) {
            Next::Chunk(chunk) => Some(chunk),
            _ => None,
        }
    }

    /// [`Connection::read_chunk`], and where there is none, why: one look at
    /// the stream for all the driver asks. With `told`, the reader hears of
    /// a reset, as with [`Connection::take_reset`].
    pub(crate) fn read_next(&mut self, id: StreamId, told: bool) -> Next {
        let Some(st) = self.streams.get_mut(&id) else {
            return Next::Gone;
        };
        let Some(recv) = st.recv.as_mut() else {
            return Next::Gone;
        };
        let due = recv.max_data_due;
        let chunk = recv.read_bytes();
        if recv.max_data_due && !due {
            self.windows_due.push(id);
        }
        let next = match (chunk, recv.reset) {
            (Some(chunk), _) => {
                self.flow.on_consumed(chunk.len() as u64);
                Next::Chunk(chunk)
            }
            (None, Some(code)) => {
                recv.reset_seen |= told;
                Next::Reset(code)
            }
            (None, None) if recv.stopped || recv.is_finished() => Next::End,
            (None, None) => Next::Wait,
        };
        // Also without a chunk: the FIN may have come alone, after the rest
        // was read, and this is where the stream ends for the application.
        if st.is_done() {
            self.drop_stream(id);
        }
        next
    }

    /// A stream's sending half: `None` when it is over and gone, or not
    /// ours to send on.
    pub(crate) fn sending(&self, id: StreamId) -> Option<&Send> {
        self.streams.get(&id)?.send.as_ref()
    }

    /// The error code the peer reset a stream with (RESET_STREAM).
    pub fn recv_reset(&self, id: StreamId) -> Option<u64> {
        self.streams.get(&id)?.recv.as_ref()?.reset
    }

    /// [`Connection::recv_reset`] for the application, which thereby knows
    /// that nothing more comes: the stream may go, and one the peer opened
    /// makes room for another. [`Connection::stop`] does the same.
    pub fn take_reset(&mut self, id: StreamId) -> Option<u64> {
        let recv = self.streams.get_mut(&id)?.recv.as_mut()?;
        let code = recv.reset?;
        recv.reset_seen = true;
        self.maybe_drop_stream(id);
        Some(code)
    }

    /// Whether the application stopped reading a stream.
    pub fn recv_stopped(&self, id: StreamId) -> bool {
        self.streams
            .get(&id)
            .and_then(|s| s.recv.as_ref())
            .is_some_and(|r| r.stopped)
    }

    /// The error code the peer asked a stream to stop with
    /// (STOP_SENDING).
    pub fn stop_requested(&self, id: StreamId) -> Option<u64> {
        self.streams.get(&id)?.send.as_ref()?.stop_requested
    }

    /// Whether a stream's sending half is over: every byte and the FIN
    /// acknowledged, or reset (or the stream is gone).
    pub fn send_done(&self, id: StreamId) -> bool {
        !self
            .streams
            .get(&id)
            .and_then(|s| s.send.as_ref())
            .is_some_and(|s| !s.is_over())
    }

    /// Every stream this side finished or reset is over: its bytes and
    /// FIN, or its RESET_STREAM, acknowledged. Streams still being
    /// written do not count.
    pub fn flushed(&self) -> bool {
        self.streams
            .values()
            .filter_map(|s| s.send.as_ref())
            .all(|s| !(s.fin || s.reset.is_some()) || s.is_over())
    }

    /// Server: the peer opened the stream in 0-RTT data.
    pub fn opened_early(&self, id: StreamId) -> bool {
        self.streams.get(&id).is_some_and(|s| s.early)
    }

    /// Bytes the peer's limit on a stream (MAX_STREAM_DATA) still takes
    /// beyond what was written to it ([`Event::Writable`] says when it
    /// grows); `None` when the stream takes no more writes (finished,
    /// reset, gone, or not ours to send on).
    pub fn stream_credit(&self, id: StreamId) -> Option<u64> {
        let s = self.streams.get(&id)?.send.as_ref()?;
        (!s.fin && s.reset.is_none()).then(|| s.credit())
    }

    /// Room flow control leaves on a stream (and the connection) now.
    pub fn send_credit(&mut self, id: StreamId) -> u64 {
        let conn = self.flow.credit();
        self.send_half(id).map_or(0, |s| s.credit().min(conn))
    }

    /// Ends a stream after what was written to it. `false`, and nothing
    /// changes, when it was finished or reset before, or is gone.
    pub fn finish(&mut self, id: StreamId) -> bool {
        let send = self.streams.get_mut(&id).and_then(|s| s.send.as_mut());
        match send {
            Some(s) if s.fin => false,
            Some(s) if s.reset.is_none() => {
                s.fin = true;
                s.let_go = true;
                self.send_queue.queue(id, s);
                true
            }
            Some(s) => {
                // The peer asked to stop: there is nothing to finish.
                s.let_go = true;
                self.maybe_drop_stream(id);
                false
            }
            None => false,
        }
    }

    /// Hands the next bytes of a stream to `f`. Returns how many, or `None`
    /// for a stream without a receiving half.
    pub fn read(&mut self, id: StreamId, f: impl FnMut(&[u8])) -> Option<usize> {
        let recv = self.streams.get_mut(&id)?.recv.as_mut()?;
        let due = recv.max_data_due;
        let n = recv.read(f);
        if recv.max_data_due && !due {
            self.windows_due.push(id);
        }
        self.flow.on_consumed(n as u64);
        self.maybe_drop_stream(id);
        Some(n)
    }

    /// Whether every byte of the stream up to its FIN was read (or the
    /// stream is gone).
    pub fn is_finished(&self, id: StreamId) -> bool {
        !self
            .streams
            .get(&id)
            .and_then(|s| s.recv.as_ref())
            .is_some_and(|r| !r.is_finished())
    }

    /// Closes the connection with an application error.
    pub fn close(&mut self, now: Instant, code: u64, reason: impl AsRef<[u8]>) {
        self.close_with(
            now,
            Closing {
                app: true,
                code,
                frame_type: 0,
                reason: reason.as_ref().to_vec(),
            },
        );
    }

    fn fail(&mut self, now: Instant, e: TransportError) {
        self.close_with(
            now,
            Closing {
                app: false,
                code: e.code,
                frame_type: e.frame_type,
                reason: e.reason.into_bytes(),
            },
        );
    }

    fn close_with(&mut self, now: Instant, close: Closing) {
        if matches!(self.state, State::Closing | State::Draining | State::Closed) {
            return;
        }
        self.ended(Closed::Local {
            code: close.code,
            app: close.app,
            reason: String::from_utf8_lossy(&close.reason).into_owned(),
        });
        self.close = Some(close);
        self.state = State::Closing;
        // Set here, not when the CONNECTION_CLOSE goes: the limit on what
        // an address not validated gets may hold it back for good.
        self.drain_deadline = Some(now + self.drain_time());
    }

    // ------------------------------------------------------------ timers

    /// When [`Connection::on_timeout`] must be called next.
    pub fn next_timeout(&self) -> Option<Instant> {
        match self.state {
            State::Closed => None,
            State::Draining | State::Closing => self.drain_deadline,
            _ => {
                let c = self.challenge.as_ref();
                let mut first = self.idle_deadline;
                let mut also = |t: Option<Instant>| {
                    if t.is_some_and(|t| first.is_none_or(|f| t < f)) {
                        first = t;
                    }
                };
                also(self.loss_timer().map(|(t, _, _)| t));
                also(c.map(|c| c.deadline));
                also(self.zero_rtt_until);
                // While nothing may be sent, none of what is due to be sent
                // may wake anyone: its time would stay in the past, and a
                // driver that waits for it would never wait.
                if !self.held() {
                    also(self.spaces[2].ack_deadline());
                    also(self.paced_until);
                    also(self.keep_alive_at);
                }
                if self.may_challenge() {
                    also(c.map(|c| c.next_send));
                }
                first
            }
        }
    }

    pub fn on_timeout(&mut self, now: Instant) {
        #[cfg(test)]
        self.nap();
        match self.state {
            State::Closed => {}
            State::Draining | State::Closing => {
                if self.drain_deadline.is_some_and(|d| now >= d) {
                    self.state = State::Closed;
                }
            }
            _ => {
                if self.idle_deadline.is_some_and(|t| now >= t) {
                    self.ended(Closed::Idle);
                    self.state = State::Closed;
                    return;
                }
                if self.challenge.as_ref().is_some_and(|c| now >= c.deadline) {
                    self.on_path_failed();
                    if self.state == State::Closed {
                        return;
                    }
                }
                if self.zero_rtt_until.is_some_and(|t| now >= t) {
                    self.drop_0rtt_keys();
                }
                if self.keep_alive_at.is_some_and(|k| now >= k) {
                    // A probe of one: a PING if nothing else goes. While an
                    // answer is waited for, the probe timeout sends what is
                    // needed: a PING each time as well would be remembered
                    // for good where the peer is gone, and nothing ends the
                    // connection without an idle timeout. A client whose
                    // handshake is not confirmed has no such timeout for
                    // application data, and asks until the window is full.
                    let answered = self.spaces[2].last_eliciting().is_none();
                    if !answered && (self.confirmed || self.window_full()) {
                        self.keep_alive_at = self.config.keep_alive.map(|k| now + k);
                    } else {
                        self.keep_alive_at = None;
                        self.probes[2] = self.probes[2].max(1);
                    }
                }
                if let Some((t, space, loss)) = self.loss_timer() {
                    if now >= t {
                        if loss {
                            self.detect_lost(now, space);
                        } else {
                            self.on_pto(space);
                        }
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ send

    /// Writes the next datagram into `out` and returns its length, or
    /// `None` when there is nothing to send now. Packets of several spaces
    /// are coalesced into one datagram. It goes out Not-ECT: a socket that
    /// can set the ECN field uses [`Connection::poll_transmit_ecn`].
    pub fn poll_transmit(&mut self, now: Instant, out: &mut [u8]) -> Option<usize> {
        self.poll_transmit_ecn(now, out).map(|(n, _)| n)
    }

    /// [`Connection::poll_transmit`], with the ECN codepoint to send the
    /// datagram with.
    pub fn poll_transmit_ecn(
        &mut self,
        now: Instant,
        out: &mut [u8],
    ) -> Option<(usize, Option<EcnCodepoint>)> {
        self.poll_transmit_to(now, out).map(|t| (t.len, t.ecn))
    }

    /// [`Connection::poll_transmit_ecn`], with where the datagram goes:
    /// the endpoint of a connection fed by [`Connection::handle_from`]
    /// sends with this, as PATH_RESPONSEs may go to other addresses than
    /// the path's.
    pub fn poll_transmit_to(&mut self, now: Instant, out: &mut [u8]) -> Option<Transmit> {
        #[cfg(test)]
        self.nap();
        let Some(t) = self.next_transmit(now, out) else {
            self.shed();
            return None;
        };
        self.stats.sent_datagrams += 1;
        self.stats.sent_bytes += t.len as u64;
        Some(t)
    }

    /// Gives back the room of a burst that is over in what is kept for each
    /// packet, at the end of a turn: what came was handled and what may go
    /// is gone, so that a transfer that goes on keeps what it uses.
    fn shed(&mut self) {
        let spare = self.retx.len().max(RETX_SPARE_QUIET);
        self.retx_spare.truncate(spare);
        shed!(self.retx, self.retx_spare);
        self.spaces[2].shed();
    }

    /// What a connection counted, with its path's round-trip time,
    /// congestion window and MTU now.
    pub fn stats(&self) -> Stats {
        Stats {
            rtt: self.rtt.smoothed,
            congestion_window: self.cc.window(),
            lost_packets: self.lost_packets,
            mtu: self.mtu.current(),
            ..self.stats
        }
    }

    fn next_transmit(&mut self, now: Instant, out: &mut [u8]) -> Option<Transmit> {
        if self.challenge.is_some()
            || self.old_path.is_some()
            || !self.off_path_responses.is_empty()
            || !self.path_response.is_empty()
        {
            if let Some(t) = self.poll_path(now, out) {
                return Some(t);
            }
        }
        self.tx_ecn = false;
        self.tx_eliciting = false;
        let n = self.transmit(now, out)?;
        let ecn = if self.tx_ecn {
            self.ecn.on_datagram_marked(self.tx_eliciting);
            Some(EcnCodepoint::Ect0)
        } else {
            None
        };
        self.tx_ecn = false;
        Some(Transmit {
            len: n,
            ecn,
            to: self.remote,
        })
    }

    /// A packet of path frames alone in its datagram, when one is owed: a
    /// PATH_RESPONSE to another address, the path's PATH_CHALLENGE, or a
    /// PATH_RESPONSE on the path; a server's on the path has an ACK too.
    /// All are padded to 1,200 bytes so that they also check the path
    /// carries that much (RFC 9000, 8.2.1 and 8.2.2), if the
    /// anti-amplification limit allows; a challenge is as short as it can be
    /// if not. A peer that gets its response in a smaller datagram may keep
    /// the path unvalidated: quiche challenges again, and sends only what the
    /// anti-amplification limit lets it, until the connection idles out.
    #[cold]
    fn poll_path(&mut self, now: Instant, out: &mut [u8]) -> Option<Transmit> {
        if self.keys[2].is_none() || !(self.state == State::Established || self.early_answer()) {
            return None;
        }
        if let Some((to, data, len, _, probe)) = self.off_path_responses.pop() {
            let size = MIN_INITIAL.min(3 * len).min(out.len());
            // One ID goes to one address (RFC 9000, 9.5), so a probe is
            // answered to the ID `switch_remote_cid` takes if the peer
            // moves there. With none to spare it is the one in use.
            let spare = probe.then(|| self.take_spare_cid(to)).flatten();
            let frames = PathFrames {
                response: Some(data),
                off_path: true,
                dcid: spare,
                ..PathFrames::default()
            };
            return self.build_path(now, &mut out[..size], frames, Some(to));
        }
        let size = MIN_INITIAL.min(out.len());
        let due = self.challenge.as_ref().filter(|c| now >= c.next_send);
        let due = due.map(|c| c.data).filter(|_| self.may_challenge());
        if let Some(old) = self.old_path.take_if(|_| due.is_none()) {
            // The path the peer seems to have left was validated, so no
            // limit holds there. If the peer is still on it, it answers
            // with more than a probe and is followed back (RFC 9000,
            // 9.3.3).
            let size = size.min(old.room);
            let frames = PathFrames {
                challenge: Some(old.data),
                off_path: true,
                dcid: Some(old.dcid),
                short: size < MIN_INITIAL,
                ..PathFrames::default()
            };
            let t = self.build_path(now, &mut out[..size], frames, Some(old.to));
            if let (Some(t), Some(g)) = (t, &mut self.path_given_up) {
                g.room = g.room.saturating_sub(t.len);
            }
            return t;
        }
        let size = size.min(self.allowance());
        let Some(data) = due else {
            // The peer's challenge alone. Its answer elicits an ACK and
            // counts against the congestion window like any other packet
            // (RFC 9002, 7): with the window full it waits, the newest few
            // of them, for the window to open or for the next probe. A
            // peer that acknowledges nothing and keeps asking would
            // otherwise get a full-size datagram for each small packet,
            // and have every one of them tracked until it acknowledges.
            //
            // One goes at once where a probe timeout found nothing
            // acknowledged: what fills the window is probably lost, the
            // next probe is a backoff away, by now perhaps longer than the
            // peer waits before it gives the path up, and only the ACK of
            // something new opens the window again.
            let probing = self.probes.iter().any(|p| *p > 0);
            if self.window_full() && !probing {
                if self.pto_count == 0 || self.answered_past_window {
                    return None;
                }
                self.answered_past_window = true;
            }
            let frames = PathFrames {
                response: Some(*self.path_response.front()?),
                // A server that asks on the path in use may have seen a
                // copy of a packet of this client's come from elsewhere,
                // and gone there: this brings it back (RFC 9000, 9.3.3).
                ping: self.side == Initiator::Client,
                ..PathFrames::default()
            };
            let t = self.build_path(now, &mut out[..size], frames, self.remote)?;
            self.path_response.pop_front();
            self.bytes_out += t.len as u64;
            self.last_sent = now;
            return Some(t);
        };
        let answer = self.path_response.front().copied();
        let answer = answer.filter(|_| size >= CHALLENGE_ROOM + PATH_FRAME);
        let frames = PathFrames {
            challenge: Some(data),
            response: answer,
            // Below 1,200 bytes it proves the address alone, and what is
            // left is for the next one, if this gets lost.
            short: size < MIN_INITIAL,
            ..PathFrames::default()
        };
        let t = self.build_path(now, &mut out[..size], frames, self.remote)?;
        if answer.is_some() {
            self.path_response.pop_front();
        }
        let pto = self.pto();
        if let Some(c) = &mut self.challenge {
            c.on_sent(now, t.len >= MIN_INITIAL, pto);
        }
        self.bytes_out += t.len as u64;
        self.last_sent = now;
        Some(t)
    }

    /// Whether a server may answer a challenge that came in early data with
    /// the handshake still going on (RFC 9000, 8.2.2: it does not wait).
    /// The handshake goes first, and what may be sent to an address not
    /// validated yet is left to it unless there is room for all 1,200 bytes.
    fn early_answer(&self) -> bool {
        self.state == State::Handshaking
            && self.side == Initiator::Server
            && self.allowance() >= MIN_INITIAL
            && [SpaceId::Initial, SpaceId::Handshake]
                .into_iter()
                .all(|s| self.probes[sidx(s)] == 0 && !self.hs_send_pending(s))
    }

    fn build_path(
        &mut self,
        now: Instant,
        out: &mut [u8],
        frames: PathFrames,
        to: Option<SocketAddr>,
    ) -> Option<Transmit> {
        let least = if frames.short {
            CHALLENGE_ROOM
        } else {
            SMALLEST_ROOM
        };
        if out.len() < least {
            return None;
        }
        self.path_only = Some(frames);
        let min = if frames.short { 0 } else { out.len() };
        let dcid = frames.dcid.unwrap_or(self.remote_cid);
        let in_use = std::mem::replace(&mut self.remote_cid, dcid);
        let built = self.build_packet(now, SpaceId::Data, out, min);
        self.remote_cid = in_use;
        self.path_only = None;
        let (len, _) = built?;
        Some(Transmit { len, ecn: None, to })
    }

    /// Whether one more datagram would go past the congestion window (RFC
    /// 9002, 7).
    fn window_full(&self) -> bool {
        !self.resend_now && self.in_flight + self.mtu.current() as u64 > self.cc.window()
    }

    fn transmit(&mut self, now: Instant, out: &mut [u8]) -> Option<usize> {
        match self.state {
            State::Draining | State::Closed => return None,
            State::Closing => {
                // Nothing in the datagrams that draw a close is read, so
                // the limit holds here above all (RFC 9000, 10.2.1).
                let room = out.len().min(self.allowance());
                if room < SMALLEST_ROOM {
                    return None;
                }
                let n = self.send_close(now, &mut out[..room])?;
                self.bytes_out += n as u64;
                if self.given_up {
                    self.drain_deadline = Some(now);
                }
                return Some(n);
            }
            _ => {}
        }
        if let Some(n) = self.poll_mtu_probe(now, out) {
            self.bytes_out += n as u64;
            self.last_sent = now;
            return Some(n);
        }
        // Congestion control: with the window full, only ACKs and probes go
        // out (RFC 9002, 7).
        let probing = self.probes.iter().any(|p| *p > 0);
        if probing && !self.confirmed {
            self.probe_along();
        }
        self.paced_until = None;
        // Probes ask what became of the packets before them: they go in
        // datagrams every path carries, not in ones of a size that may be
        // the very reason nothing came back.
        let most = if probing {
            self.config.max_datagram
        } else {
            self.mtu.current()
        };
        let room = out.len().min(most).min(self.room());
        if room < SMALLEST_ROOM {
            return None;
        }
        self.ack_only = self.window_full() && !probing;
        if !self.ack_only && !probing && self.config.pacing {
            if let Some(t) = self.pacer.delay(
                now,
                self.mtu.current() as u64,
                self.cc.window(),
                self.rtt.smoothed,
                self.mtu.current() as u64,
            ) {
                // Held by the pacer: ACKs may go, the rest waits for `t`
                // (on the timer only if there is something to send).
                self.ack_only = true;
                self.paced_until = Some(t);
            }
        }
        // A 1-RTT packet never follows an Initial in one datagram: it goes
        // in the next one. RFC 9000 (12.2) allows it, but packet traces
        // (Wireshark) take a short header after an Initial for padding,
        // so the frames in it, NEW_CONNECTION_ID among them, are lost to
        // them, and so is every later packet to the IDs those frames
        // gave. It costs one datagram, once per handshake.
        let short_alone = self.keys[2].is_some();
        let wants = SPACES.map(|s| self.has_to_send(now, s));
        let after_initial =
            |s: SpaceId| short_alone && s == SpaceId::Data && wants[sidx(SpaceId::Initial)];
        let Some(last) = SPACES
            .into_iter()
            .rev()
            .find(|s| wants[sidx(*s)] && !after_initial(*s))
        else {
            // Nothing may go: held back by the window or the pacer, or out
            // of data. Either says whether the window may grow.
            if self.ack_only {
                self.note_limited(now);
            } else {
                self.app_limited = true;
                self.cc.on_out_of_data(now);
            }
            self.resend_now &= self.paced_until.is_some();
            return None;
        };
        // Marked from the first packet (RFC 9000, 13.4.2), so the peer's
        // first ACKs already validate the path, whichever side then only
        // acknowledges. A path that drops marked packets costs one PTO:
        // testing stops on it (`on_pto`).
        self.tx_ecn = self.ecn.may_mark();
        let mut len = 0;
        let mut initial_eliciting = false;
        let mut has_initial = false;
        for space in SPACES.into_iter().filter(|s| wants[sidx(*s)]) {
            if has_initial && short_alone && space == SpaceId::Data {
                break;
            }
            let pad_to = if space == last {
                // Whether a lone Initial needs it, `build_packet` sees.
                let pad = space == SpaceId::Initial
                    || has_initial && (self.side == Initiator::Client || initial_eliciting);
                if pad {
                    MIN_INITIAL.min(room)
                } else {
                    0
                }
            } else {
                0
            };
            let Some((n, eliciting)) =
                self.build_packet(now, space, &mut out[len..room], pad_to.saturating_sub(len))
            else {
                continue;
            };
            if space == SpaceId::Initial {
                has_initial = true;
                initial_eliciting = eliciting;
            }
            len += n;
            // A client's first Handshake packet ends its use of Initial keys
            // (RFC 9001, 4.9.1).
            if space == SpaceId::Handshake && self.side == Initiator::Client {
                self.discard(SpaceId::Initial);
            }
        }
        self.note_limited(now);
        if len == 0 {
            return None;
        }
        debug_assert!(
            !has_initial
                || len >= MIN_INITIAL.min(room)
                || (self.side == Initiator::Server && !initial_eliciting),
            "a datagram of {len} bytes with an Initial in it"
        );
        self.bytes_out += len as u64;
        self.last_sent = now;
        Some(len)
    }

    /// A path MTU probe, when one is due and the window and the pacer
    /// leave room for it: a PING padded to the size tried, alone in its
    /// datagram.
    fn poll_mtu_probe(&mut self, now: Instant, out: &mut [u8]) -> Option<usize> {
        // An address not validated yet gets no more than three times what
        // it sent, least of all a probe.
        if self.state != State::Established || !self.confirmed || !self.path_validated() {
            return None;
        }
        // A client holds its Handshake keys until HANDSHAKE_DONE comes,
        // which goes out as soon as it can (RFC 9001, 4.1.2).
        if self.handshake_done_due {
            return None;
        }
        let size = self.mtu.next_probe(now)?;
        if size > out.len()
            || self.probes.iter().any(|p| *p > 0)
            || self.in_flight + size as u64 > self.cc.window()
        {
            return None;
        }
        if self.config.pacing
            && self
                .pacer
                .delay(
                    now,
                    size as u64,
                    self.cc.window(),
                    self.rtt.smoothed,
                    self.mtu.current() as u64,
                )
                .is_some()
        {
            return None;
        }
        self.ack_only = true;
        self.probe_only = true;
        let built = self.build_packet(now, SpaceId::Data, &mut out[..size], size);
        self.ack_only = false;
        self.probe_only = false;
        let (n, _) = built?;
        self.mtu.on_probe_sent(size);
        Some(n)
    }

    /// A packet's emptied record list back, for the next packets.
    fn recycle(&mut self, mut records: Vec<Retx>) {
        records.clear();
        if records.capacity() > 0 && self.retx_spare.len() < RETX_SPARE {
            self.retx_spare.push(records);
        }
    }

    /// After a transmit: held back by the window or the pacer, the
    /// sender uses all it may; free to send and out of data, it is
    /// application limited, and its window does not grow (RFC 9002, 7.8).
    fn note_limited(&mut self, now: Instant) {
        let paced = self.ack_only && self.paced_until.is_some();
        let blocked = self.ack_only;
        self.ack_only = false;
        let more = SPACES.into_iter().any(|s| self.has_to_send(now, s));
        if blocked && !(paced && !more) {
            self.app_limited = false;
            self.cc.on_window_used(now);
            if !paced {
                self.window_filled = self.spaces[2].next_pn();
            }
        } else if !more {
            self.app_limited = true;
            self.cc.on_out_of_data(now);
        }
        if paced && !more {
            self.paced_until = None;
        }
    }

    /// The connection does not wait for the socket. If the peer has all there
    /// was to send, what comes next is counted anew.
    pub(crate) fn rest(&mut self) {
        if self.in_flight == 0 && self.app_limited {
            self.burst = 0;
        }
    }

    /// It goes on after it has `waited` for the socket: that time counts for
    /// the pacer, too.
    pub(crate) fn waited(&mut self, waited: Duration) {
        self.pacer
            .waited(waited, self.cc.window(), self.rtt.smoothed);
    }

    /// The socket has no room for what the connection has to send.
    pub(crate) fn hold_back(&mut self) {
        self.held_back = self.spaces[2].next_pn();
    }

    fn has_to_send(&self, now: Instant, space: SpaceId) -> bool {
        let i = sidx(space);
        if self.keys[i].is_none() && !(space == SpaceId::Data && self.sends_0rtt()) {
            return false;
        }
        let sp = &self.spaces[i];
        if sp.ack_due(now) {
            return true;
        }
        if self.ack_only {
            return false;
        }
        self.probes[i] > 0 || self.has_frames(space)
    }

    /// Whether anything but an ACK waits to be sent in `space`.
    fn has_frames(&self, space: SpaceId) -> bool {
        if self.hs_send_pending(space) {
            return true;
        }
        space == SpaceId::Data && self.data_to_send()
    }

    /// Whether a 1-RTT packet has frames to carry besides an ACK or a probe.
    fn data_to_send(&self) -> bool {
        self.frames_to_send() || (!self.datagrams_out.is_empty() && self.keys[2].is_some())
    }

    /// The same without DATAGRAM frames. They go out in probes too, but say
    /// nothing of what is in flight, and may be too long for a probe.
    fn frames_to_send(&self) -> bool {
        self.handshake_done_due
            || !self.new_tokens_due.is_empty()
            || self.flow.max_data_due
            || self.bidi.max_streams_due
            || self.uni.max_streams_due
            || !self.resets_due.is_empty()
            || !self.stops_due.is_empty()
            || !self.windows_due.is_empty()
            || !self.blocked_due.is_empty()
            || self.send_queue.any(|id| {
                self.streams
                    .get(&id)
                    .and_then(|s| s.send.as_ref())
                    .is_some_and(|x| self.stream_has_data(x))
            })
            || (!(self.new_cids_due.is_empty() && self.retires_due.is_empty())
                && self.keys[2].is_some())
    }

    fn hs_send_pending(&self, space: SpaceId) -> bool {
        self.hs.has_crypto(space)
    }

    fn stream_has_data(&self, s: &Send) -> bool {
        if s.reset.is_some() {
            return false;
        }
        let new_ok = s.buf.has_new() && s.buf.next_offset() < s.max_data && self.flow.credit() > 0;
        s.buf.has_lost() || new_ok || (s.fin && !s.fin_sent && !s.buf.has_new())
    }

    /// Resets our sending half of a stream (RESET_STREAM).
    pub fn reset(&mut self, id: StreamId, error: u64) -> bool {
        let Some(s) = self.send_half(id) else {
            return false;
        };
        s.let_go = true;
        let Some(held) = s.abandon(error) else {
            self.maybe_drop_stream(id);
            return false;
        };
        let size = s.buf.next_offset();
        self.resets_due.push((id, error, size));
        self.release(held);
        true
    }

    /// Asks the peer to stop sending on a stream (STOP_SENDING).
    /// What came and was not read is thrown away, and so is what comes
    /// after: the half is done once its final size is known.
    pub fn stop(&mut self, id: StreamId, error: u64) -> bool {
        let Some(recv) = self.streams.get_mut(&id).and_then(|s| s.recv.as_mut()) else {
            return false;
        };
        if !recv.stopped {
            recv.stopped = true;
            let n = recv.read(|_| {});
            let ask = !recv.is_over();
            self.flow.on_consumed(n as u64);
            if ask {
                self.stops_due.push((id, error));
            }
        }
        self.maybe_drop_stream(id);
        true
    }

    fn send_close(&mut self, now: Instant, out: &mut [u8]) -> Option<usize> {
        if self.close_sent {
            return None;
        }
        // Before the handshake is confirmed the peer may not have the
        // keys of our newest space yet: the close goes in every space we
        // have keys for, coalesced, so that it can read one of them (RFC
        // 9000, 10.2.3). After it, 1-RTT alone.
        let spaces: Vec<SpaceId> = if self.confirmed {
            vec![SpaceId::Data]
        } else {
            SPACES
                .into_iter()
                .filter(|s| self.keys[sidx(*s)].is_some())
                .collect()
        };
        let room = out.len().min(self.config.max_datagram);
        // A client's datagram with an Initial in it is padded to the
        // minimum (RFC 9000, 14.1), by its last packet.
        let min = if self.side == Initiator::Client && spaces.first() == Some(&SpaceId::Initial) {
            MIN_INITIAL.min(room)
        } else {
            0
        };
        let mut w = 0;
        let mut last = None;
        for (k, &space) in spaces.iter().enumerate() {
            let pad = if k == spaces.len() - 1 {
                min.saturating_sub(w)
            } else {
                0
            };
            if let Some((n, _)) = self.build_packet(now, space, &mut out[w..room], pad) {
                last = Some((w, space));
                w += n;
            }
        }
        let (at, space) = last?;
        if w < min {
            // The last space wrote nothing: the packet before it is built
            // again, padded (under a new number, as a gap is allowed).
            let old = out[at..w].to_vec();
            match self.build_packet(now, space, &mut out[at..room], min - at) {
                Some((n, _)) => w = at + n,
                None => out[at..w].copy_from_slice(&old),
            }
        }
        self.close_sent = true;
        Some(w)
    }

    /// Builds one packet of `space` at the front of `out`, at least
    /// `min_len` bytes long. Returns its length and whether it is
    /// ack-eliciting.
    fn build_packet(
        &mut self,
        now: Instant,
        space: SpaceId,
        out: &mut [u8],
        min_len: usize,
    ) -> Option<(usize, bool)> {
        let i = sidx(space);
        let zero = space == SpaceId::Data && self.sends_0rtt();
        if self.keys[i].is_none() && !zero {
            return None;
        }
        #[cfg(test)]
        if self.no_packets_in == Some(space) {
            return None;
        }
        if space == SpaceId::Data && self.state != State::Closing && !zero {
            if self.phase_sent >= self.key_update_threshold() {
                self.initiate_key_update();
            }
            if self.phase_sent.saturating_add(CLOSES) >= self.aead_limits.0 {
                // No update possible and the key is used up (RFC 9001,
                // 6.6) but for what closing the connection takes.
                self.fail(
                    now,
                    TransportError::new(
                        code::AEAD_LIMIT_REACHED,
                        0,
                        "confidentiality limit reached without a key update",
                    ),
                );
                return None;
            }
        }
        let tag = 16;
        let pn = self.spaces[i].next_pn();
        let pn_len = packet::pn_len(pn, self.spaces[i].largest_acked());
        let kind = match space {
            SpaceId::Initial => Kind::Initial,
            SpaceId::Handshake => Kind::Handshake,
            SpaceId::Data if zero => Kind::ZeroRtt,
            SpaceId::Data => Kind::Short,
        };
        let header_len = if kind == Kind::Short {
            1 + self.remote_cid.len() + pn_len
        } else {
            packet::long_header_len(
                kind,
                self.remote_cid.len(),
                self.local_cid.len(),
                self.token.len(),
                pn_len,
            )
        };
        if out.len() < header_len + tag + 8 {
            return None;
        }
        let end = out.len() - tag;
        let mut w = header_len;
        let mut records = self.retx_spare.pop().unwrap_or_default();
        let mut eliciting = false;
        let mut ack_sent = false;

        if self.state == State::Closing {
            let c = self.close.clone()?;
            // An application close before 1-RTT keys goes out as the
            // transport error APPLICATION_ERROR (RFC 9000, 10.2.3).
            let mut c = if c.app && space == SpaceId::Data {
                Close {
                    error: c.code,
                    frame_type: None,
                    reason: &c.reason[..],
                }
            } else if c.app {
                Close {
                    error: code::APPLICATION_ERROR,
                    frame_type: Some(0),
                    reason: b"",
                }
            } else {
                Close {
                    error: c.code,
                    frame_type: Some(c.frame_type),
                    reason: &c.reason[..],
                }
            };
            // As much of the reason as fits.
            let over = Frame::ConnectionClose(c).len().saturating_sub(end - w);
            c.reason = cut(c.reason, c.reason.len().saturating_sub(over));
            w += Frame::ConnectionClose(c).encode(&mut out[w..end])?;
        } else if let Some(pf) = self.path_only {
            for f in [
                pf.challenge.map(Frame::PathChallenge),
                pf.response.map(Frame::PathResponse),
                pf.ping.then_some(Frame::Ping),
            ]
            .into_iter()
            .flatten()
            {
                w += f.encode(&mut out[w..end])?;
                eliciting = true;
            }
            // The padding may take all that a server may send to an address
            // not validated yet, and a client with a full window answers
            // nothing before it gets an ACK. (A client's own challenge stays
            // a probe: RFC 9000, 9.1.)
            if self.side == Initiator::Server && !pf.off_path {
                let n = self.write_ack(now, space, &mut out[w..end], &mut records);
                w += n;
                ack_sent = n > 0;
            }
        } else {
            // ACK first, when something new came since the last. Not with
            // an MTU probe, which is likely to be lost.
            if !self.probe_only {
                let n = self.write_ack(now, space, &mut out[w..end], &mut records);
                w += n;
                ack_sent = n > 0;
            }
            // A probe with nothing left to send brings what the one before
            // it did, for the same reason.
            if space == SpaceId::Data && self.probes[i] > 0 && !self.ack_only && !self.probe_only {
                self.data_again();
            }
            if space == SpaceId::Data && !self.ack_only {
                w = self.write_control(&mut out[..end], w, &mut records, &mut eliciting);
                if !self.blocked_due.is_empty() {
                    w = self.write_blocked(&mut out[..end], w, &mut records, &mut eliciting);
                }
            }
            // A handshake probe with nothing new to send carries the
            // unacknowledged CRYPTO data again, so both probes of a PTO bring
            // it, not one and a PING (RFC 9002, 6.2.4): under loss the
            // ClientHello gets through twice as often, and msquic's server,
            // when only the PING arrives, answers from the client's own
            // Destination Connection ID before its ServerHello from another.
            if space != SpaceId::Data
                && self.probes[i] > 0
                && !self.ack_only
                && !self.probe_only
                && !self.hs.has_crypto(space)
            {
                self.crypto_again(space);
            }
            // CRYPTO.
            loop {
                let avail = end - w;
                if self.ack_only || avail < LEAST_CRYPTO || !self.hs.has_crypto(space) {
                    break;
                }
                let send = self.hs.crypto_send(space);
                let Some((offset, data)) = send.and_then(|s| s.next_piece(avail - 11)) else {
                    break;
                };
                let f = Frame::Crypto { offset, data };
                w += f.encode(&mut out[w..end]).expect("sized above");
                records.push(Retx::Crypto(space, offset..offset + data.len() as u64));
                eliciting = true;
            }
            if space == SpaceId::Data && !self.ack_only && !zero {
                w = self.write_datagrams(&mut out[..end], w, &mut eliciting);
            }
            if space == SpaceId::Data && !self.ack_only {
                w = self.write_streams(&mut out[..end], w, &mut records, &mut eliciting);
                // What the streams ran into just now.
                if !self.blocked_due.is_empty() {
                    w = self.write_blocked(&mut out[..end], w, &mut records, &mut eliciting);
                }
            }
            // A probe must elicit an ACK: PING when nothing else does. So,
            // now and then, must an ACK alone.
            let ask = self.probes[i] > 0
                || self.probe_only
                || (ack_sent && !self.ack_only && self.spaces[i].wants_ack_of_ack());
            if ask && !eliciting && end > w {
                w += Frame::Ping.encode(&mut out[w..end]).expect("room checked");
                eliciting = true;
            }
            if self.probe_only {
                records.push(Retx::MtuProbe(out.len()));
            }
        }
        if w == header_len {
            return None;
        }
        // A datagram with an Initial in it goes in 1,200 bytes, a server's
        // where the Initial asks for an answer (RFC 9000, 14.1). What comes
        // after the Initial fills it up; where that would not fit any more
        // (a ClientHello or ServerHello with post-quantum keys ends just
        // there), the Initial does.
        let whole = MIN_INITIAL.min(out.len());
        let min_len = if kind != Kind::Initial || self.state == State::Closing {
            min_len
        } else if self.side == Initiator::Server && !eliciting {
            0
        } else if whole.saturating_sub(w + tag) < NEXT_PACKET {
            whole
        } else {
            min_len
        };
        // Header protection samples 16 bytes from 4 bytes after the start
        // of the packet number; pad short payloads, and up to `min_len`.
        let min_payload = 4usize.saturating_sub(pn_len);
        // A stateless reset is shorter than what it answers, and has to be
        // long enough to pass for a packet to one of our IDs (RFC 9000,
        // 10.3). An ACK alone, a byte or two too short where the peer has
        // no IDs, stays as it is: padded, it would be in flight, and
        // nothing would tell when it no longer is.
        let min_len = if kind == Kind::Short && eliciting {
            min_len.max(self.local_cid.len() + RESET_ROOM)
        } else {
            min_len
        };
        let want = (header_len + min_payload)
            .max(min_len.saturating_sub(tag))
            .min(end);
        let padded = want > w;
        if padded {
            out[w..want].fill(0);
            w = want;
        }
        let payload_len = w - header_len;
        let (h, pn_offset) = if kind == Kind::Short {
            packet::write_short(out, &self.remote_cid, self.key_phase, pn, pn_len)?
        } else {
            packet::write_long(
                out,
                kind,
                self.version,
                &self.remote_cid,
                &self.local_cid,
                &self.token,
                pn,
                pn_len,
                payload_len,
                tag,
            )?
        };
        debug_assert_eq!(h, header_len);
        let noise = noise();
        if self.peer_params.as_ref().is_some_and(|p| p.grease_quic_bit) {
            // Either value, so that nothing on the path comes to rely on
            // one (RFC 9287, 3.1).
            out[0] ^= noise & 0x40;
        }
        if kind == Kind::Short {
            // The spin bit, which is not spun here (RFC 9000, 17.4).
            out[0] |= noise & 0x20;
        }
        #[cfg(test)]
        if self.reserved_out > 0 {
            self.reserved_out -= 1;
            // Reserved in long headers (0x0c) and short ones (0x18) alike.
            out[0] |= 0x08;
        }
        let total = w + tag;
        let keys = if zero {
            keys::pair(self.zero_rtt.as_ref()?)
        } else {
            self.keys[i].as_ref()?.local()
        };
        packet::seal(&mut out[..total], pn_offset, pn, keys).ok()?;
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1);
        if !eliciting {
            // Not tracked: nobody would take them out again.
            records.clear();
        }
        if records.is_empty() {
            self.recycle(records);
        } else {
            self.retx.insert(token, records);
        }
        // Packets to another address are outside the path's congestion
        // control: their loss says nothing about it. They are not tracked
        // either: nothing in them is sent again, an ACK of one would time
        // another path, and a peer that acknowledges nothing could have
        // any number of them remembered, one for each PATH_CHALLENGE it
        // sends from a second address.
        let off_path = self.path_only.is_some_and(|p| p.off_path);
        let in_flight = (eliciting || padded) && !off_path;
        if kind == Kind::Short {
            self.phase_first_sent.get_or_insert(pn);
            self.phase_sent += 1;
        }
        if self.tx_ecn {
            self.ecn.on_packet_marked(i);
        }
        self.tx_eliciting |= eliciting;
        let tracked = eliciting && !off_path;
        self.spaces[i].on_sent(now, total as u16, tracked, in_flight, token, self.tx_ecn);
        self.stats.sent_packets += 1;
        if in_flight {
            self.resend_now = false;
            self.burst += total as u64;
            self.in_flight += total as u64;
            self.pacer.on_sent(total as u64);
        }
        if eliciting {
            if std::mem::take(&mut self.idle_restart) {
                self.restart_idle_timer(now);
            }
            self.probes[i] = self.probes[i].saturating_sub(1);
            if kind == Kind::Short {
                self.keep_alive_at = self.config.keep_alive.map(|k| now + k);
            }
        }
        if ack_sent {
            self.spaces[i].on_ack_sent(eliciting);
        }
        Some((total, eliciting))
    }

    /// An ACK at the front of `out`, if one is wanted and fits: its length.
    fn write_ack(
        &self,
        now: Instant,
        space: SpaceId,
        out: &mut [u8],
        records: &mut Vec<Retx>,
    ) -> usize {
        let sp = &self.spaces[sidx(space)];
        if !sp.ack_wanted(now) {
            return 0;
        }
        let (mut ranges, delay) = sp.ack_frame(now);
        // One range, where nothing is missing: no list for it.
        let (one, many): ([_; 1], Vec<_>);
        let ranges = match (ranges.next(), ranges.next()) {
            (Some(first), None) => {
                one = [first];
                &one[..]
            }
            (first, second) => {
                many = first.into_iter().chain(second).chain(ranges).collect();
                &many[..]
            }
        };
        let delay = (delay.as_micros() as u64) >> ACK_DELAY_EXPONENT;
        let Some((n, _)) = frame::write_ack(out, ranges, delay, sp.ecn_counts()) else {
            return 0;
        };
        if space == SpaceId::Data && ranges.len() > 1 {
            records.push(Retx::Ack(*ranges[0].end()));
        }
        n
    }

    /// HANDSHAKE_DONE, flow control and stream control frames, as many as
    /// fit. A PATH_RESPONSE is not among them: it goes in a datagram of
    /// 1,200 bytes (RFC 9000, 8.2.2), by [`Connection::poll_path`].
    fn write_control(
        &mut self,
        out: &mut [u8],
        mut w: usize,
        records: &mut Vec<Retx>,
        eliciting: &mut bool,
    ) -> usize {
        let mut put = |w: &mut usize, f: Frame<'_>| -> bool {
            match f.encode(&mut out[*w..]) {
                Some(n) => {
                    *w += n;
                    *eliciting = true;
                    true
                }
                None => false,
            }
        };
        if self.handshake_done_due && put(&mut w, Frame::HandshakeDone) {
            self.handshake_done_due = false;
            records.push(Retx::HandshakeDone);
        }
        while let Some(token) = self.new_tokens_due.last() {
            if !put(&mut w, Frame::NewToken(token)) {
                break;
            }
            if let Some(token) = self.new_tokens_due.pop() {
                if !self.new_tokens.contains(&token) {
                    self.new_tokens.push(token.clone());
                }
                records.push(Retx::NewToken(token));
            }
        }
        if self.flow.max_data_due && put(&mut w, Frame::MaxData(self.flow.recv_max)) {
            self.flow.max_data_due = false;
            records.push(Retx::MaxData);
        }
        if self.bidi.max_streams_due
            && put(
                &mut w,
                Frame::MaxStreams {
                    dir: frame::Dir::Bi,
                    max: self.bidi.remote_max,
                },
            )
        {
            self.bidi.max_streams_due = false;
            records.push(Retx::MaxStreams(Dir::Bi));
        }
        if self.uni.max_streams_due
            && put(
                &mut w,
                Frame::MaxStreams {
                    dir: frame::Dir::Uni,
                    max: self.uni.remote_max,
                },
            )
        {
            self.uni.max_streams_due = false;
            records.push(Retx::MaxStreams(Dir::Uni));
        }
        while let Some(&id) = self.windows_due.last() {
            if let Some(r) = self.streams.get_mut(&id).and_then(|s| s.recv.as_mut()) {
                if r.max_data_due {
                    if !put(
                        &mut w,
                        Frame::MaxStreamData {
                            id: id.0,
                            max: r.max_data,
                        },
                    ) {
                        break;
                    }
                    r.max_data_due = false;
                    records.push(Retx::MaxStreamData(id));
                }
            }
            self.windows_due.pop();
            shed!(self.windows_due);
        }
        while let Some(&(id, error, final_size)) = self.resets_due.last() {
            if !self.streams.contains_key(&id) {
                // Another copy was acknowledged meanwhile.
                self.resets_due.pop();
                continue;
            }
            if !put(
                &mut w,
                Frame::ResetStream {
                    id: id.0,
                    error,
                    final_size,
                },
            ) {
                break;
            }
            self.resets_due.pop();
            shed!(self.resets_due);
            records.push(Retx::ResetStream(id, error, final_size));
        }
        while let Some(&(id, error)) = self.stops_due.last() {
            if !put(&mut w, Frame::StopSending { id: id.0, error }) {
                break;
            }
            self.stops_due.pop();
            shed!(self.stops_due);
            records.push(Retx::StopSending(id, error));
        }
        if !(self.new_cids_due.is_empty() && self.retires_due.is_empty()) && self.keys[2].is_some()
        {
            while let Some(&seq) = self.new_cids_due.last() {
                let Some((cid, token)) = self.local_cids.get(seq) else {
                    self.new_cids_due.pop();
                    continue;
                };
                let f = Frame::NewConnectionId {
                    seq,
                    retire_prior_to: 0,
                    cid: &cid,
                    reset_token: &token,
                };
                if !put(&mut w, f) {
                    break;
                }
                self.new_cids_due.pop();
                records.push(Retx::NewCid(seq));
            }
            while let Some(&seq) = self.retires_due.last() {
                if !put(&mut w, Frame::RetireConnectionId(seq)) {
                    break;
                }
                self.retires_due.pop();
                records.push(Retx::RetireCid(seq));
            }
        }
        w
    }

    /// DATA_BLOCKED, STREAM_DATA_BLOCKED and STREAMS_BLOCKED, for limits
    /// that hold something up and were not told of yet, as many as fit.
    #[cold]
    fn write_blocked(
        &mut self,
        out: &mut [u8],
        mut w: usize,
        records: &mut Vec<Retx>,
        eliciting: &mut bool,
    ) -> usize {
        while let Some(&scope) = self.blocked_due.last() {
            // Not due any more if the limit went up, or the stream is gone.
            if self.blocked(scope).is_some_and(|b| *b == Blocked::Due) {
                let frame = match scope {
                    Scope::Connection => Frame::DataBlocked(self.flow.send_max),
                    Scope::Stream(id) => Frame::StreamDataBlocked {
                        id: id.0,
                        limit: self.sending(id).map_or(0, |s| s.max_data),
                    },
                    Scope::Streams(Dir::Bi) => Frame::StreamsBlocked {
                        dir: frame::Dir::Bi,
                        limit: self.bidi.local_max,
                    },
                    Scope::Streams(Dir::Uni) => Frame::StreamsBlocked {
                        dir: frame::Dir::Uni,
                        limit: self.uni.local_max,
                    },
                };
                let Some(n) = frame.encode(&mut out[w..]) else {
                    break;
                };
                w += n;
                *eliciting = true;
                records.push(Retx::Blocked(scope));
                if let Some(b) = self.blocked(scope) {
                    *b = Blocked::Told;
                }
            }
            self.blocked_due.pop();
        }
        w
    }

    /// DATAGRAM frames, oldest first, as many as fit: ack-eliciting and in
    /// flight, but with nothing to send again. One the path does not carry
    /// any more is dropped.
    fn write_datagrams(&mut self, out: &mut [u8], mut w: usize, eliciting: &mut bool) -> usize {
        while let Some(d) = self.datagrams_out.front() {
            if let Some(n) = Frame::Datagram(d).encode(&mut out[w..]) {
                w += n;
                *eliciting = true;
            } else if self.max_datagram_size().is_some_and(|most| d.len() > most) {
                self.datagrams_dropped += 1;
            } else {
                break;
            }
            self.datagrams_out_bytes -= queued_size(d);
            self.datagrams_out.pop_front();
            shed!(self.datagrams_out);
        }
        w
    }

    /// Queues a stream that may have something to send now.
    fn queue_send(&mut self, id: StreamId) {
        if let Some(s) = self.streams.get_mut(&id).and_then(|s| s.send.as_mut()) {
            self.send_queue.queue(id, s);
        }
    }

    /// Sets a stream's priority: of the streams with something to send,
    /// those with the highest go first, and those of one priority take
    /// turns, a packet each. False without a sending half, or once it is
    /// over.
    pub fn set_priority(&mut self, id: StreamId, priority: i32) -> bool {
        let send = self.streams.get_mut(&id).and_then(|s| s.send.as_mut());
        let Some(s) = send.filter(|s| !s.is_done()) else {
            return false;
        };
        if s.priority != priority {
            let was = std::mem::replace(&mut s.priority, priority);
            if s.queued {
                self.send_queue.remove(was, id);
                self.send_queue.push_back(priority, id);
            }
        }
        true
    }

    /// Stream frames from the queued streams, the highest priority first:
    /// each stream fills what it can of the packet, then goes to the back
    /// of its priority's queue if it has more, so that streams of one
    /// priority share the connection a packet at a time.
    ///
    /// A packet they fill is padded over the last bytes no frame fits in: a
    /// full datagram that arrives a little smaller than those a queue
    /// dropped would tell the MTU search that the path got narrower.
    fn write_streams(
        &mut self,
        out: &mut [u8],
        mut w: usize,
        records: &mut Vec<Retx>,
        eliciting: &mut bool,
    ) -> usize {
        let start = w;
        let mut level = 0;
        while level < self.send_queue.levels() {
            // Each stream queued now gets one turn: those that go to the
            // back have their next in the next packet.
            for _ in 0..self.send_queue.len_at(level) {
                let Some((priority, id)) = self.send_queue.pop_at(level) else {
                    break;
                };
                let before = w;
                match self.write_stream(id, out, &mut w, records, eliciting) {
                    // Out of the queue, and marked so.
                    Turn::Over => {}
                    Turn::Waiting => self.send_queue.push_back(priority, id),
                    Turn::Full => {
                        if w == before {
                            self.send_queue.push_front(priority, id);
                        } else {
                            self.send_queue.push_back(priority, id);
                        }
                        if w > start {
                            out[w..].fill(0);
                            w = out.len();
                        }
                        return w;
                    }
                }
            }
            level += 1;
        }
        w
    }

    /// One stream's frames, as many as fit.
    fn write_stream(
        &mut self,
        id: StreamId,
        out: &mut [u8],
        w: &mut usize,
        records: &mut Vec<Retx>,
        eliciting: &mut bool,
    ) -> Turn {
        let Some(send) = self.streams.get_mut(&id).and_then(|s| s.send.as_mut()) else {
            return Turn::Over;
        };
        if send.reset.is_some() {
            send.queued = false;
            return Turn::Over;
        }
        loop {
            let avail = out.len() - *w;
            // Type, ID, offset and length at their largest, plus a byte.
            let worst = 1 + 8 + 8 + 2;
            let credit = self.flow.credit();
            let was_next = send.buf.next_offset();
            let limit = send.max_data.min(was_next + credit);
            let fin_alone = send.fin && !send.fin_sent && !send.buf.has_new();
            if !send.buf.has_lost() && was_next >= limit.min(send.buf.end()) && !fin_alone {
                // New data the connection's limit holds back: the
                // stream waits its turn for MAX_DATA. One its own
                // limit holds back comes back with MAX_STREAM_DATA.
                let held = send.buf.has_new() && was_next < send.max_data;
                if held && credit == 0 {
                    self.held_up(Scope::Connection);
                    return Turn::Waiting;
                }
                send.queued = false;
                if send.buf.has_new() {
                    self.wants_credit(id);
                }
                return Turn::Over;
            }
            if avail <= worst {
                return Turn::Full;
            }
            // To the last byte: datagrams of one size go out in one batch.
            let start = send.buf.next_start();
            let max = avail - frame::stream_header_len(id.0, start, avail, true);
            let range = match send.buf.next_range(max as u64, limit) {
                Some(range) => range,
                None => send.buf.end()..send.buf.end(),
            };
            let len = (range.end - range.start) as usize;
            if range.start >= was_next {
                self.flow.sent += len as u64;
            }
            let fin = send.fin && range.end == send.buf.end();
            *w += frame::write_stream_header(&mut out[*w..], id.0, range.start, len, true, fin)
                .expect("room checked");
            if len > 0 {
                for piece in send.buf.slices(range.clone()) {
                    out[*w..*w + piece.len()].copy_from_slice(piece);
                    *w += piece.len();
                }
            }
            if fin {
                send.fin_sent = true;
            }
            // Mostly the packet's only one: a list of four, the least a `Vec`
            // grows to, would be a tenth of what is in flight.
            if records.capacity() == 0 {
                records.reserve_exact(1);
            }
            records.push(Retx::Stream { id, range, fin });
            *eliciting = true;
        }
    }
}

/// What a reader of a stream gets next.
pub(crate) enum Next {
    Chunk(Bytes),
    /// The peer reset it, with this code.
    Reset(u64),
    /// It was read to its end, or stopped.
    End,
    /// Nothing is there yet.
    Wait,
    /// The connection knows no such stream any more.
    Gone,
}

/// How a stream's turn in [`Connection::write_streams`] ended.
enum Turn {
    /// Nothing more to send until something new queues it again.
    Over,
    /// Held back by the connection's flow control.
    Waiting,
    /// The packet is full.
    Full,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::native::tls::tests::configs;

    pub(crate) mod attacks;
    mod audit;
    mod bulk;
    mod handshake;
    mod hostile;
    mod hostile_server;
    mod limits;
    mod loss;
    mod memory;
    mod reorder;
    mod rest;
    mod rfc;
    mod rfc9000;
    pub(crate) mod strangers;
    mod streams_paths;

    struct Pair {
        client: Connection,
        server: Connection,
        now: Instant,
        /// Datagrams each way, and the largest.
        sent: [usize; 2],
        largest: usize,
    }

    fn cid(b: u8) -> ConnectionId {
        ConnectionId::new(&[b; 8]).unwrap()
    }

    fn pair(config: Config) -> Pair {
        let (sc, cc) = configs();
        pair_with(config, sc, cc)
    }

    fn pair_with(
        config: Config,
        sc: Arc<rustls::ServerConfig>,
        cc: Arc<rustls::ClientConfig>,
    ) -> Pair {
        let now = Instant::now();
        let mut client = Connection::connect(
            cc,
            config.clone(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap();
        let mut buf = vec![0; 65536];
        let (n, ecn) = client.poll_transmit_ecn(now, &mut buf).unwrap();
        assert!(n >= MIN_INITIAL, "client Initial datagram of {n} bytes");
        let h = packet::parse(&buf[..n], 8).unwrap();
        let (dcid, scid) = (
            ConnectionId::new(h.dcid).unwrap(),
            ConnectionId::new(h.scid).unwrap(),
        );
        let mut server = Connection::accept(sc, config, cid(2), dcid, scid, now).unwrap();
        server.handle_ecn(now, &mut buf[..n], ecn);
        Pair {
            client,
            server,
            now,
            sent: [1, 0],
            largest: n,
        }
    }

    /// Like [`pair_with`], through a server that answers the first Initial
    /// with a Retry and accepts the one that comes back with its token.
    fn pair_retried(config: Config) -> Pair {
        let (sc, cc) = configs();
        let now = Instant::now();
        let mut client = Connection::connect(
            cc,
            config.clone(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap();
        let key = crate::native::token::TokenKey::random();
        let peer = [127, 0, 0, 1, 0x1f, 0x90];
        let mut buf = vec![0; 65536];
        let n = client.poll_transmit(now, &mut buf).unwrap();
        let h = packet::parse(&buf[..n], 8).unwrap();
        assert!(h.token.is_empty());
        let odcid = ConnectionId::new(h.dcid).unwrap();
        let token = key.retry_token(&peer, &odcid, 100);
        let mut retry = [0; 256];
        let r = packet::write_retry(&mut retry, h.scid, &cid(9), &odcid, &token).unwrap();
        client.handle(now, &mut retry[..r]);
        let (n, ecn) = client.poll_transmit_ecn(now, &mut buf).unwrap();
        let h = packet::parse(&buf[..n], 8).unwrap();
        assert_eq!(h.dcid, &cid(9)[..]);
        let original = key.validate_retry(h.token, &peer, 101, 10).unwrap();
        assert_eq!(original, odcid);
        let mut server = Connection::accept_retried(
            sc,
            config,
            cid(2),
            ConnectionId::new(h.dcid).unwrap(),
            ConnectionId::new(h.scid).unwrap(),
            original,
            now,
        )
        .unwrap();
        server.handle_ecn(now, &mut buf[..n], ecn);
        Pair {
            client,
            server,
            now,
            sent: [2, 0],
            largest: n,
        }
    }

    impl Pair {
        /// Moves datagrams both ways until neither side has anything to
        /// send; delayed ACKs are let fall due. `app` runs between rounds.
        fn run(&mut self, mut app: impl FnMut(&mut Connection, &mut Connection)) {
            let mut buf = vec![0; 65536];
            let mut quiet = 0;
            for _ in 0..100_000 {
                let mut moved = false;
                while let Some(n) = self.client.poll_transmit(self.now, &mut buf) {
                    self.largest = self.largest.max(n);
                    self.sent[0] += 1;
                    self.server.handle(self.now, &mut buf[..n]);
                    moved = true;
                }
                while let Some(n) = self.server.poll_transmit(self.now, &mut buf) {
                    self.largest = self.largest.max(n);
                    self.sent[1] += 1;
                    self.client.handle(self.now, &mut buf[..n]);
                    moved = true;
                }
                app(&mut self.client, &mut self.server);
                if moved {
                    quiet = 0;
                } else {
                    quiet += 1;
                    if quiet > 3 {
                        return;
                    }
                    // Let delayed ACKs fall due.
                    self.now += Duration::from_millis(30);
                    self.client.on_timeout(self.now);
                    self.server.on_timeout(self.now);
                }
            }
            panic!("no quiet after 100000 rounds");
        }
    }

    /// A path that loses, reorders or delays datagrams: `fate(dir, n)` for
    /// the n-th datagram from the client (`dir` 0) or the server (1).
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Fate {
        Deliver,
        Drop,
        /// Held back until the next datagram the same way has gone.
        Hold,
        /// Delivered with this ECN codepoint, whatever it was sent with.
        Mark(Option<EcnCodepoint>),
        /// Delivered marked CE if it was sent ECT, as a congested router
        /// does.
        Ce,
        /// Dropped if it was sent ECT, as a faulty middlebox does.
        DropMarked,
    }

    impl Pair {
        /// Runs until `app` says it is done, letting timers fire on virtual
        /// time when nothing moves. Panics after `limit` of virtual time.
        fn run_lossy(
            &mut self,
            limit: Duration,
            mut fate: impl FnMut(usize, usize, usize) -> Fate,
            mut app: impl FnMut(&mut Connection, &mut Connection) -> bool,
        ) {
            let start = self.now;
            let mut buf = vec![0; 65536];
            let mut held: [Option<(Vec<u8>, Option<EcnCodepoint>)>; 2] = [None, None];
            loop {
                let mut moved = false;
                for (dir, slot) in held.iter_mut().enumerate() {
                    loop {
                        let (from, to) = if dir == 0 {
                            (&mut self.client, &mut self.server)
                        } else {
                            (&mut self.server, &mut self.client)
                        };
                        let Some((n, ecn)) = from.poll_transmit_ecn(self.now, &mut buf) else {
                            break;
                        };
                        moved = true;
                        self.largest = self.largest.max(n);
                        let k = self.sent[dir];
                        self.sent[dir] += 1;
                        let ecn = match fate(dir, k, n) {
                            Fate::Drop => continue,
                            Fate::Hold if slot.is_none() => {
                                *slot = Some((buf[..n].to_vec(), ecn));
                                continue;
                            }
                            Fate::Mark(m) => m,
                            Fate::Ce => ecn.map(|_| EcnCodepoint::Ce),
                            Fate::DropMarked if ecn.is_some() => continue,
                            Fate::DropMarked => None,
                            Fate::Deliver | Fate::Hold => ecn,
                        };
                        to.handle_ecn(self.now, &mut buf[..n], ecn);
                        if let Some((mut d, e)) = slot.take() {
                            to.handle_ecn(self.now, &mut d, e);
                        }
                    }
                }
                if app(&mut self.client, &mut self.server) {
                    return;
                }
                if !moved {
                    let t = [self.client.next_timeout(), self.server.next_timeout()]
                        .into_iter()
                        .flatten()
                        .min()
                        .unwrap_or_else(|| {
                            panic!(
                                "no timer: client {:?}, server {:?}, after {:?}",
                                events(&mut self.client),
                                events(&mut self.server),
                                self.now - start
                            )
                        });
                    self.now = self.now.max(t);
                    self.client.on_timeout(self.now);
                    self.server.on_timeout(self.now);
                }
                assert!(
                    self.now - start < limit,
                    "stuck: {:?} of virtual time",
                    self.now - start
                );
            }
        }
    }

    fn events(c: &mut Connection) -> Vec<Event> {
        std::iter::from_fn(|| c.poll_event()).collect()
    }

    /// A client and what it sends first, undelivered, and a server for it.
    fn unstarted(
        sc: Arc<rustls::ServerConfig>,
        cc: Arc<rustls::ClientConfig>,
    ) -> (Pair, Vec<Vec<u8>>) {
        let now = Instant::now();
        let config = Config::default();
        let mut client = Connection::connect(
            cc,
            config.clone(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap();
        let mut buf = vec![0; 65536];
        let mut flight = Vec::new();
        while let Some(n) = client.poll_transmit(now, &mut buf) {
            flight.push(buf[..n].to_vec());
        }
        let h = packet::parse(&flight[0], 8).unwrap();
        let (dcid, scid) = (
            ConnectionId::new(h.dcid).unwrap(),
            ConnectionId::new(h.scid).unwrap(),
        );
        let server = Connection::accept(sc, config, cid(2), dcid, scid, now).unwrap();
        let pair = Pair {
            client,
            server,
            now,
            sent: [flight.len(), 0],
            largest: flight.iter().map(Vec::len).max().unwrap(),
        };
        (pair, flight)
    }

    /// How many times the client has to send before both ends have the
    /// connection, on a path that loses nothing: the client's flights, each
    /// answered by everything the server may send.
    fn client_flights(sc: Arc<rustls::ServerConfig>, cc: Arc<rustls::ClientConfig>) -> usize {
        let (mut p, flight) = unstarted(sc, cc);
        for mut datagram in flight {
            p.server.handle(p.now, &mut datagram);
        }
        let mut buf = vec![0; 65536];
        let mut flights = 1;
        while !(p.client.is_established() && p.server.is_established()) {
            let mut answered = false;
            while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
                p.client.handle(p.now, &mut buf[..n]);
                answered = true;
            }
            let mut sent = false;
            while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
                p.server.handle(p.now, &mut buf[..n]);
                sent = true;
            }
            assert!(answered || sent, "stuck after {flights} flights");
            flights += usize::from(sent);
            assert!(flights < 10, "{flights} flights and no connection");
        }
        flights
    }

    /// With X25519MLKEM768 the ClientHello is some 1,400 bytes: two Initial
    /// datagrams, each a full one, and the handshake agrees on the group.
    #[test]
    fn a_client_hello_of_two_datagrams_completes_the_handshake() {
        use crate::native::tls::tests::post_quantum_configs;

        let (sc, cc) = post_quantum_configs();
        let (mut p, flight) = unstarted(sc, cc);
        assert_eq!(flight.len(), 2, "the ClientHello's datagrams");
        for datagram in &flight {
            assert!(datagram.len() >= MIN_INITIAL, "{}", datagram.len());
        }
        let mut flight = flight.into_iter();
        // Half a ClientHello: nothing for TLS yet, and no answer that
        // would need one.
        let mut first = flight.next().unwrap();
        p.server.handle(p.now, &mut first);
        assert!(!p.server.is_established() && !p.server.is_closed());
        let mut second = flight.next().unwrap();
        p.server.handle(p.now, &mut second);
        p.run(|_, _| {});
        assert!(p.client.is_established() && p.server.is_established());
        assert!(p.client.confirmed && p.server.confirmed);
        for c in [&p.client, &p.server] {
            assert_eq!(c.key_exchange(), Some(rustls::NamedGroup::X25519MLKEM768));
        }
        assert!(p.largest <= Config::default().max_mtu, "{}", p.largest);
    }

    /// The halves of a ClientHello arrive in the other order, and each a
    /// second time.
    #[test]
    fn the_halves_of_a_client_hello_arrive_in_any_order_and_twice() {
        use crate::native::tls::tests::post_quantum_configs;

        let (sc, cc) = post_quantum_configs();
        let (mut p, flight) = unstarted(sc, cc);
        for i in [1, 1, 0, 1, 0] {
            let mut datagram = flight[i].clone();
            p.server.handle(p.now, &mut datagram);
        }
        p.run(|_, _| {});
        assert!(p.client.is_established() && p.server.is_established());
        assert_eq!(
            p.server.key_exchange(),
            Some(rustls::NamedGroup::X25519MLKEM768)
        );
    }

    /// Both probes of a client's PTO carry the ClientHello, not one and a
    /// PING: msquic's server, given only the PING, answered from the
    /// client's own Destination Connection ID before its ServerHello from
    /// another, and the interop runner counted two handshakes.
    #[test]
    fn both_probes_of_a_client_pto_carry_the_client_hello() {
        let (sc, cc) = configs();
        let now = Instant::now();
        let mut client = Connection::connect(
            cc,
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap();
        let mut buf = vec![0; 65536];
        let n = client.poll_transmit(now, &mut buf).unwrap();
        let h = packet::parse(&buf[..n], 8).unwrap();
        let (dcid, scid) = (
            ConnectionId::new(h.dcid).unwrap(),
            ConnectionId::new(h.scid).unwrap(),
        );
        // The first flight is lost.
        while client.poll_transmit(now, &mut buf).is_some() {}
        let t = client.next_timeout().unwrap();
        client.on_timeout(t);
        let mut probes = Vec::new();
        while let Some(n) = client.poll_transmit(t, &mut buf) {
            probes.push(buf[..n].to_vec());
        }
        assert_eq!(probes.len(), 2);
        for mut d in probes {
            let mut s =
                Connection::accept(sc.clone(), Config::default(), cid(2), dcid, scid, t).unwrap();
            s.handle(t, &mut d);
            assert!(s.hs.crypto_received(SpaceId::Initial) > 0);
        }
    }

    /// Either half of the ClientHello lost: the client's probe timeout
    /// brings it back.
    #[test]
    fn a_lost_half_of_a_client_hello_comes_back() {
        use crate::native::tls::tests::post_quantum_configs;

        for lost in 0..2 {
            let (sc, cc) = post_quantum_configs();
            let (mut p, mut flight) = unstarted(sc, cc);
            p.server.handle(p.now, &mut flight[1 - lost]);
            p.run_lossy(
                Duration::from_secs(60),
                |_, _, _| Fate::Deliver,
                |c, s| c.is_established() && s.is_established(),
            );
            assert_eq!(
                p.server.key_exchange(),
                Some(rustls::NamedGroup::X25519MLKEM768),
                "half {lost} lost"
            );
        }
    }

    /// The longer ClientHello costs no round trip: two flights from the
    /// client, as with X25519. And it buys one where the server's
    /// certificate is long: a server may send three times what it has
    /// received before the client's address is known to be its own
    /// (RFC 9000, section 8.1), and two datagrams allow twice as much.
    #[test]
    fn a_post_quantum_handshake_takes_no_more_round_trips() {
        use crate::native::tls::tests::{configs_with, post_quantum_provider};

        let classical = || Arc::new(crate::config::ring_provider());
        let short = ["localhost".to_string()];
        let (sc, cc) = configs_with(classical(), &short);
        assert_eq!(client_flights(sc, cc), 2);
        let (sc, cc) = configs_with(post_quantum_provider(), &short);
        assert_eq!(client_flights(sc, cc), 2);

        // A certificate of some 4,500 bytes: with the rest of the server's
        // flight, more than three times one datagram of 1,200.
        let mut long = short.to_vec();
        long.extend((0..100).map(|i| format!("a-long-name-of-a-host-{i:04}.example.com")));
        let (sc, cc) = configs_with(classical(), &long);
        assert_eq!(client_flights(sc, cc), 3, "X25519, long certificate");
        let (sc, cc) = configs_with(post_quantum_provider(), &long);
        assert_eq!(
            client_flights(sc, cc),
            2,
            "X25519MLKEM768, long certificate"
        );
    }

    #[test]
    fn our_client_and_server_complete_a_handshake() {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        assert!(p.client.is_established() && p.server.is_established());
        assert!(events(&mut p.client).contains(&Event::Connected));
        assert!(events(&mut p.server).contains(&Event::Connected));
        assert!(p.client.confirmed && p.server.confirmed);
        assert_eq!(p.client.alpn(), Some(&b"giong"[..]));
        // Initial and Handshake keys are gone on both sides.
        for c in [&p.client, &p.server] {
            assert!(c.keys[0].is_none() && c.keys[1].is_none() && c.keys[2].is_some());
            // And so is the memory of those packet number spaces.
            assert!(!c.spaces.has_early());
        }
        assert!(p.largest <= Config::default().max_mtu, "{}", p.largest);
    }

    /// How long an ACK was held back is told in the unit announced for it
    /// (RFC 9000, section 19.3), so the peer does not take it for the path's.
    #[test]
    fn a_delayed_ack_does_not_lengthen_the_measured_round_trip() {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        // The whole delay counts, also past what the server announced.
        p.client.peer_params.as_mut().unwrap().max_ack_delay = 1000;
        // A packet is acknowledged at once if a number is missing in front of
        // it: that may be so for the first, not for the second.
        p.client.spaces[2].skip_none();
        for _ in 0..2 {
            p.client.rtt.smoothed = Duration::ZERO;
            let id = p.client.open(Dir::Uni).unwrap();
            assert!(p.client.write(id, Bytes::from_static(b"one packet")));
            p.run(|_, _| {});
        }
        // The path itself takes no time here, and the ACK timer 25 ms.
        assert!(p.client.rtt.latest >= Duration::from_millis(25));
        assert!(
            p.client.rtt.smoothed < Duration::from_micros(10),
            "{:?}",
            p.client.rtt.smoothed
        );
    }

    /// 3 MiB up and back on one stream: three times the stream window, so
    /// MAX_STREAM_DATA has to keep the data moving.
    #[test]
    fn a_stream_echoes_three_mebibytes() {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        let msg: Vec<u8> = (0..3u32 << 20).map(|i| (i % 251) as u8).collect();
        let id = p.client.open(Dir::Bi).unwrap();
        assert_eq!(id, StreamId(0));
        p.client.write(id, Bytes::from(msg.clone()));
        p.client.finish(id);
        let mut at_server = Vec::new();
        let mut back = Vec::new();
        let mut echoed = false;
        p.run(|c, s| {
            while let Some(sid) = s.accept_stream() {
                assert_eq!(sid, id);
            }
            s.read(id, |b| at_server.extend_from_slice(b));
            if !echoed && s.is_finished(id) && at_server.len() == msg.len() {
                s.write(id, Bytes::from(at_server.clone()));
                s.finish(id);
                echoed = true;
            }
            c.read(id, |b| back.extend_from_slice(b));
        });
        assert_eq!(at_server.len(), msg.len());
        assert!(at_server == msg);
        assert!(back == msg, "{} of {} bytes back", back.len(), msg.len());
        assert!(p.client.is_finished(id));
        // About 1,350 stream bytes per 1,452-byte datagram each way, once
        // path MTU discovery found the in-memory path carries them.
        assert!(p.sent[0] > 2_200 && p.sent[1] > 2_200, "{:?}", p.sent);
        assert_eq!(p.client.mtu.current(), 1452);
        // Both halves done: the stream is gone on both sides.
        assert!(p.client.streams.is_empty() && p.server.streams.is_empty());
        assert!(p.largest <= Config::default().max_mtu, "{}", p.largest);
    }

    /// The 1 MiB echo through paths that lose datagrams: every lost
    /// packet's data goes again, by the packet threshold, the time
    /// threshold or the probe timeout.
    fn echo_through(fate: impl FnMut(usize, usize, usize) -> Fate) -> Pair {
        echo_through_with(Config::default(), fate)
    }

    fn echo_through_with(config: Config, fate: impl FnMut(usize, usize, usize) -> Fate) -> Pair {
        let mut p = pair(config);
        let msg: Vec<u8> = (0..1u32 << 20).map(|i| (i % 251) as u8).collect();
        let mut id = None;
        let mut at_server = Vec::new();
        let mut back = Vec::new();
        let mut echoed = false;
        p.run_lossy(Duration::from_secs(600), fate, |c, s| {
            if id.is_none() && c.is_established() {
                let i = c.open(Dir::Bi).unwrap();
                c.write(i, Bytes::from(msg.clone()));
                c.finish(i);
                id = Some(i);
            }
            let Some(id) = id else {
                return false;
            };
            while s.accept_stream().is_some() {}
            s.read(id, |b| at_server.extend_from_slice(b));
            if !echoed && s.is_finished(id) && at_server.len() == msg.len() {
                s.write(id, Bytes::from(at_server.clone()));
                s.finish(id);
                echoed = true;
            }
            c.read(id, |b| back.extend_from_slice(b));
            c.is_finished(id) && back.len() == msg.len()
        });
        assert!(at_server == msg);
        assert!(back == msg);
        assert!(p.largest <= Config::default().max_mtu, "{}", p.largest);
        p
    }

    #[test]
    fn an_echo_survives_one_datagram_in_ten_lost() {
        let p = echo_through(|_, n, _| {
            if n % 10 == 7 {
                Fate::Drop
            } else {
                Fate::Deliver
            }
        });
        assert!(p.client.lost_packets > 0 && p.server.lost_packets > 0);
    }

    #[test]
    fn an_echo_survives_bursts_of_loss() {
        // Eight datagrams in a row lost each way, every 300: the tail of a
        // flight gone, probes included, found again by the probe timeout.
        // (A side that only answers probes sends one ACK per PTO, so a
        // burst of n of its datagrams costs 2^n PTOs: ten would come
        // close to the 30 s idle timeout.)
        let p = echo_through(|_, n, _| {
            if n % 300 >= 292 {
                Fate::Drop
            } else {
                Fate::Deliver
            }
        });
        assert!(p.client.lost_packets > 0 && p.server.lost_packets > 0);
    }

    #[test]
    fn an_echo_survives_reordering() {
        // Every fifth datagram arrives after the next one.
        let p = echo_through(|_, n, _| {
            if n % 5 == 2 {
                Fate::Hold
            } else {
                Fate::Deliver
            }
        });
        // Reordering by one is under the packet threshold: nothing is lost.
        assert_eq!((p.client.lost_packets, p.server.lost_packets), (0, 0));
    }

    #[test]
    fn the_handshake_survives_its_first_flights_lost() {
        // The client's first Initial, then the server's first two
        // datagrams: the probe timeouts on both sides bring them back.
        let mut p = pair(Config::default());
        // pair() already handed the first Initial to the server; lose the
        // server's whole first flight instead, then the client's next one.
        p.run_lossy(
            Duration::from_secs(60),
            |dir, n, _| {
                if (dir == 1 && n < 2) || (dir == 0 && n == 1) {
                    Fate::Drop
                } else {
                    Fate::Deliver
                }
            },
            |c, s| c.is_established() && s.is_established(),
        );
    }

    #[test]
    fn path_mtu_discovery_finds_a_narrower_path() {
        // A path that drops datagrams over 1,400 bytes, both ways: the
        // probes find it, the echo goes on meanwhile, and a lost probe is
        // not taken for congestion.
        let p = echo_through(|_, _, len| {
            if len > 1400 {
                Fate::Drop
            } else {
                Fate::Deliver
            }
        });
        for c in [&p.client, &p.server] {
            let mtu = c.mtu.current();
            assert!((1381..=1400).contains(&mtu), "{mtu}");
            assert_eq!(c.lost_packets, 0, "probes counted as lost packets");
        }
        // Turned off: datagrams stay at 1,200 bytes.
        let mut p = pair(Config {
            max_mtu: MIN_INITIAL,
            ..Config::default()
        });
        p.run(|_, _| {});
        assert_eq!(p.largest, MIN_INITIAL);
        assert_eq!(p.client.mtu.current(), MIN_INITIAL);
    }

    #[test]
    fn ecn_validates_where_the_path_passes_marks() {
        let p = echo_through(|_, _, _| Fate::Deliver);
        assert!(p.client.ecn_capable() && p.server.ecn_capable());
        assert_eq!((p.client.ce_events, p.server.ce_events), (0, 0));
        // Turned off: never marked, so never validated.
        let mut p = pair(Config {
            ecn: false,
            ..Config::default()
        });
        p.run(|_, _| {});
        assert!(!p.client.ecn_capable() && !p.server.ecn_capable());
    }

    #[test]
    fn a_client_that_only_asks_validates_ecn_too() {
        // A download: the client sends one small request, then ACKs only,
        // which draw no ACK back. Marking only once the handshake was
        // confirmed, it never saw an ACK of a marked packet, so the
        // server never sent ECN counts (the interop runner's ecn case).
        let mut p = pair(Config::default());
        let mut id = None;
        let mut got = 0;
        p.run_lossy(
            Duration::from_secs(60),
            |_, _, _| Fate::Deliver,
            |c, s| {
                if id.is_none() && c.is_established() {
                    let i = c.open(Dir::Bi).unwrap();
                    c.write(i, Bytes::from_static(b"GET /"));
                    c.finish(i);
                    id = Some(i);
                }
                let Some(id) = id else {
                    return false;
                };
                if s.accept_stream().is_some() {
                    s.write(id, Bytes::from(vec![0; 100_000]));
                    s.finish(id);
                }
                s.read(id, |_| {});
                c.read(id, |b| got += b.len());
                c.is_finished(id)
            },
        );
        assert_eq!(got, 100_000);
        assert!(p.client.ecn_capable(), "the server never counted marks");
        assert!(p.server.ecn_capable());
    }

    #[test]
    fn a_short_packet_never_follows_an_initial() {
        // Wireshark reads a short header after an Initial as padding, and
        // the frames in it, NEW_CONNECTION_ID among them, would be lost to
        // packet traces (the interop runner's rebind and keyupdate cases).
        let mut p = pair(Config::default());
        let mut buf = vec![0; 65536];
        let mut shorts = 0;
        let mut next_cid = 30;
        for _ in 0..20 {
            for dir in 0..2 {
                let (from, to) = if dir == 0 {
                    (&mut p.client, &mut p.server)
                } else {
                    (&mut p.server, &mut p.client)
                };
                while let Some((n, ecn)) = from.poll_transmit_ecn(p.now, &mut buf) {
                    let mut kinds = Vec::new();
                    let mut at = 0;
                    while at < n {
                        let h = packet::parse(&buf[at..n], 8).unwrap();
                        kinds.push(h.kind);
                        if h.kind == Kind::Short {
                            shorts += 1;
                            break;
                        }
                        at += h.len;
                    }
                    assert!(
                        !(kinds.first() == Some(&Kind::Initial) && kinds.contains(&Kind::Short)),
                        "a datagram of {kinds:?}"
                    );
                    to.handle_ecn(p.now, &mut buf[..n], ecn);
                    // As the endpoint does: new IDs as soon as the
                    // connection is up, before its next datagram.
                    while to.cids_wanted() > 0 {
                        next_cid += 1;
                        assert!(to.add_cid(cid(next_cid)));
                    }
                }
            }
            p.now += Duration::from_millis(30);
            p.client.on_timeout(p.now);
            p.server.on_timeout(p.now);
        }
        assert!(p.client.is_established() && p.server.is_established());
        assert!(shorts > 0);
    }

    #[test]
    fn a_client_takes_long_packets_only_from_the_first_server_id() {
        // msquic's server in the interop runner's handshakeloss case: a
        // copy of the ClientHello set up a second server connection, whose
        // ServerHello the client took after the first one's Initial; its
        // transport parameters then named the other ID ("initial_source_
        // connection_id does not match"). RFC 9000, 7.2: after the first
        // Initial, packets from another Source Connection ID are dropped.
        let (sc, cc) = configs();
        let now = Instant::now();
        let mut client = Connection::connect(
            cc,
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap();
        let mut buf = vec![0; 65536];
        let n = client.poll_transmit(now, &mut buf).unwrap();
        let first = buf[..n].to_vec();
        let h = packet::parse(&first, 8).unwrap();
        let (dcid, scid) = (
            ConnectionId::new(h.dcid).unwrap(),
            ConnectionId::new(h.scid).unwrap(),
        );
        let accept = |local: u8| {
            let mut s =
                Connection::accept(sc.clone(), Config::default(), cid(local), dcid, scid, now)
                    .unwrap();
            s.handle(now, &mut first.clone());
            s
        };
        let (mut a, mut b) = (accept(2), accept(3));
        // A's Initial comes first: the client takes A's ID.
        let n = a.poll_transmit(now, &mut buf).unwrap();
        let mut held = Vec::new();
        let at = packet::parse(&buf[..n], 8).unwrap().len;
        client.handle(now, &mut buf[..at]);
        held.push(buf[at..n].to_vec());
        while let Some(n) = a.poll_transmit(now, &mut buf) {
            held.push(buf[..n].to_vec());
        }
        assert_eq!(client.remote_cid, cid(2));
        // B's datagrams are not read at all.
        let opened = client.opened;
        while let Some(n) = b.poll_transmit(now, &mut buf) {
            client.handle(now, &mut buf[..n]);
        }
        assert_eq!(client.opened, opened);
        assert!(!client.has_ended());
        // The handshake completes with A.
        for mut d in held {
            client.handle(now, &mut d);
        }
        let mut t = now;
        for _ in 0..400 {
            while let Some(n) = client.poll_transmit(t, &mut buf) {
                a.handle(t, &mut buf[..n]);
            }
            while let Some(n) = a.poll_transmit(t, &mut buf) {
                client.handle(t, &mut buf[..n]);
            }
            if client.is_established() && a.is_established() {
                break;
            }
            t += Duration::from_millis(25);
            client.on_timeout(t);
            a.on_timeout(t);
        }
        assert!(client.is_established() && a.is_established());
        assert_eq!(client.remote_cid, cid(2));
    }

    #[test]
    fn a_client_follows_the_server_id_until_handshake_data_comes() {
        // msquic's server in the interop runner's handshakeloss case: it
        // ACKs a ClientHello it cannot read yet in an Initial from the
        // client's own Destination Connection ID, then sends its ServerHello
        // from another ID. The client must follow it to that one.
        let (sc, cc) = configs();
        let now = Instant::now();
        let mut client = Connection::connect(
            cc,
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap();
        let mut buf = vec![0; 65536];
        let n = client.poll_transmit(now, &mut buf).unwrap();
        let first = buf[..n].to_vec();
        let h = packet::parse(&first, 8).unwrap();
        let (dcid, scid) = (
            ConnectionId::new(h.dcid).unwrap(),
            ConnectionId::new(h.scid).unwrap(),
        );
        // An ACK-only Initial from the client's own DCID.
        let mut ack = vec![0u8; 1200];
        let keys = initial_keys(dcid.as_slice(), rustls::Side::Server);
        let tag = keys.local.packet.tag_len();
        let head = packet::long_header_len(Kind::Initial, 8, 8, 0, 1);
        let (end, pn_offset) = packet::write_long(
            &mut ack,
            Kind::Initial,
            1,
            scid.as_slice(),
            dcid.as_slice(),
            &[],
            0,
            1,
            1200 - head - tag,
            tag,
        )
        .unwrap();
        ack[end..end + 5].copy_from_slice(&[ty::ACK as u8, 0, 0, 0, 0]);
        packet::seal(&mut ack, pn_offset, 0, keys::pair(&keys.local)).unwrap();
        let opened = client.opened;
        client.handle(now, &mut ack);
        assert_eq!(client.opened, opened + 1);
        assert_eq!(client.remote_cid, dcid);
        // The ServerHello from another ID: the client takes it and moves.
        let mut a = Connection::accept(sc, Config::default(), cid(2), dcid, scid, now).unwrap();
        a.handle(now, &mut first.clone());
        let mut t = now;
        for _ in 0..400 {
            while let Some(n) = a.poll_transmit(t, &mut buf) {
                client.handle(t, &mut buf[..n]);
            }
            while let Some(n) = client.poll_transmit(t, &mut buf) {
                a.handle(t, &mut buf[..n]);
            }
            if client.is_established() && a.is_established() {
                break;
            }
            t += Duration::from_millis(25);
            client.on_timeout(t);
            a.on_timeout(t);
        }
        assert!(client.is_established() && a.is_established());
        assert_eq!(client.remote_cid, cid(2));
    }

    #[test]
    fn a_server_reads_no_short_packet_before_its_handshake_completes() {
        // msquic's client in the interop runner's handshakeloss case: its
        // Finished was lost, its request in a 1-RTT packet was not. A server
        // that acknowledged the request confirmed the handshake for the
        // client (RFC 9001, 4.1.2), which dropped its Handshake keys and
        // never sent its Finished again; the server waited for it until
        // the idle timeout.
        let mut p = pair(Config::default());
        let mut buf = vec![0; 65536];
        while let Some((n, ecn)) = p.server.poll_transmit_ecn(p.now, &mut buf) {
            p.client.handle_ecn(p.now, &mut buf[..n], ecn);
        }
        assert!(p.client.is_established());
        let id = p.client.open(Dir::Bi).unwrap();
        p.client.write(id, Bytes::from_static(b"GET /\r\n"));
        p.client.finish(id);
        // The client's Handshake packets are held back; its 1-RTT ones go.
        let mut held = Vec::new();
        let mut shorts = 0;
        while let Some((n, ecn)) = p.client.poll_transmit_ecn(p.now, &mut buf) {
            let mut at = 0;
            while at < n {
                let h = packet::parse(&buf[at..n], 8).unwrap();
                if h.kind == Kind::Short {
                    p.server.handle_ecn(p.now, &mut buf[at..n], ecn);
                    shorts += 1;
                    break;
                }
                at += h.len;
            }
            if at > 0 {
                held.push(buf[..at.min(n)].to_vec());
            }
        }
        assert!(shorts > 0 && !held.is_empty());
        assert!(!p.server.is_established());
        // The server has read none of them, so nothing it sends, its
        // delayed ACKs included, acknowledges one (a peer would take that
        // as confirmation).
        for _ in 0..4 {
            while let Some((n, ecn)) = p.server.poll_transmit_ecn(p.now, &mut buf) {
                p.client.handle_ecn(p.now, &mut buf[..n], ecn);
            }
            p.now += Duration::from_millis(30);
            p.server.on_timeout(p.now);
        }
        assert_eq!(
            p.server.spaces[sidx(SpaceId::Data)].largest_received(),
            None
        );
        assert_eq!(p.client.spaces[sidx(SpaceId::Data)].largest_acked(), None);
        // The Finished arrives: the request that waited is read, with no
        // new packet from the client.
        for mut d in held {
            p.server.handle(p.now, &mut d);
        }
        assert!(p.server.is_established());
        assert_eq!(p.server.accept_stream(), Some(id));
        let mut got = Vec::new();
        p.server.read(id, |b| got.extend_from_slice(b));
        assert_eq!(got, b"GET /\r\n");
        p.run(|_, _| {});
        assert!(p.client.confirmed);
    }

    #[test]
    fn requests_get_through_thirty_percent_loss() {
        // The interop runner's handshakeloss case: connections that each
        // fetch a small file through 30% loss both ways, here 2000 of them
        // on seeded loss with the interop endpoint's 60 s idle timeout.
        // Three stalled for good before handshake retransmissions went
        // ahead of the PTO and a PTO stopped resending the same old
        // packets (seeds 742, 1294 and 1576).
        let config = Config {
            idle_timeout: Duration::from_secs(60),
            ..Config::default()
        };
        let mut times = Vec::new();
        for seed in 0..2000u64 {
            let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut p = pair(config.clone());
            let start = p.now;
            let mut id = None;
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                p.run_lossy(
                    Duration::from_secs(300),
                    |_, _, _| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        if x % 100 < 30 {
                            Fate::Drop
                        } else {
                            Fate::Deliver
                        }
                    },
                    |c, s| {
                        if id.is_none() && c.is_established() {
                            let i = c.open(Dir::Bi).unwrap();
                            c.write(i, Bytes::from_static(b"GET /"));
                            c.finish(i);
                            id = Some(i);
                        }
                        let Some(id) = id else {
                            return false;
                        };
                        if s.accept_stream().is_some() {
                            s.write(id, Bytes::from(vec![0; 1000]));
                            s.finish(id);
                        }
                        s.read(id, |_| {});
                        c.read(id, |_| {});
                        c.is_finished(id)
                    },
                );
                p.now - start
            }));
            match r {
                Ok(t) => times.push(t),
                Err(_) => panic!("seed {seed}: the request never got through"),
            }
        }
        times.sort();
        // Measured: p50 27 ms, p99 5 s, slowest 27 s of virtual time (p99 8 s
        // and slowest 88 s with one probe of a PTO a bare PING; 15.4 s before).
        assert!(times[times.len() * 99 / 100] < Duration::from_secs(10));
    }

    #[test]
    fn a_path_that_drops_marked_packets_costs_each_side_one_pto() {
        // Each side marks until its first PTO: then testing stops and the
        // probes go unmarked and get through. Nothing marked is answered,
        // so neither side marks again.
        let (sc, cc) = configs();
        let start = Instant::now();
        let mut client = Connection::connect(
            cc,
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            start,
        )
        .unwrap();
        let mut buf = vec![0; 65536];
        // The first Initial, marked, is dropped; its probe is not.
        let (_, ecn) = client.poll_transmit_ecn(start, &mut buf).unwrap();
        assert_eq!(ecn, Some(EcnCodepoint::Ect0));
        let now = client.next_timeout().unwrap();
        client.on_timeout(now);
        let (n, ecn) = client.poll_transmit_ecn(now, &mut buf).unwrap();
        assert_eq!(ecn, None);
        let h = packet::parse(&buf[..n], 8).unwrap();
        let (dcid, scid) = (
            ConnectionId::new(h.dcid).unwrap(),
            ConnectionId::new(h.scid).unwrap(),
        );
        let mut server =
            Connection::accept(sc, Config::default(), cid(2), dcid, scid, now).unwrap();
        server.handle_ecn(now, &mut buf[..n], ecn);
        let mut p = Pair {
            client,
            server,
            now,
            sent: [2, 0],
            largest: n,
        };
        let mut id = None;
        let mut got = 0;
        p.run_lossy(
            Duration::from_secs(60),
            |_, _, _| Fate::DropMarked,
            |c, s| {
                if id.is_none() && c.is_established() {
                    let i = c.open(Dir::Bi).unwrap();
                    c.write(i, Bytes::from_static(b"GET /"));
                    c.finish(i);
                    id = Some(i);
                }
                let Some(id) = id else {
                    return false;
                };
                if s.accept_stream().is_some() {
                    s.write(id, Bytes::from(vec![0; 100_000]));
                    s.finish(id);
                }
                s.read(id, |_| {});
                c.read(id, |b| got += b.len());
                c.is_finished(id)
            },
        );
        assert_eq!(got, 100_000);
        let took = p.now - start;
        assert!(took < Duration::from_secs(3), "{took:?}");
        assert!(!p.client.ecn.may_mark() && !p.server.ecn.may_mark());
        assert!(!p.client.ecn_capable() && !p.server.ecn_capable());
    }

    #[test]
    fn ecn_turns_off_where_marks_are_bleached_or_remarked() {
        for mark in [None, Some(EcnCodepoint::Ect1)] {
            let p = echo_through(|_, _, _| Fate::Mark(mark));
            for c in [&p.client, &p.server] {
                assert!(!c.ecn_capable() && c.ecn.is_failed(), "{mark:?}");
            }
        }
    }

    #[test]
    fn ce_marks_slow_the_sender_without_a_loss() {
        // One datagram in 40 from the client marked CE by the path.
        let p = echo_through(|dir, n, _| {
            if dir == 0 && n % 40 == 39 {
                Fate::Ce
            } else {
                Fate::Deliver
            }
        });
        assert!(p.client.ecn_capable());
        assert!(p.client.ce_events > 0);
        assert_eq!(p.client.lost_packets, 0);
        assert_eq!(p.server.ce_events, 0);
    }

    #[test]
    fn our_key_updates_are_followed_through_loss_and_reordering() {
        let config = Config {
            key_update_after: Some(50),
            ..Config::default()
        };
        let p = echo_through_with(config, |_, n, _| match n % 10 {
            3 => Fate::Drop,
            6 => Fate::Hold,
            _ => Fate::Deliver,
        });
        for c in [&p.client, &p.server] {
            assert!(c.own_key_updates > 5, "{} updates", c.own_key_updates);
            assert!(c.lost_packets > 0);
        }
    }

    #[test]
    fn a_key_update_waits_for_an_ack_of_the_current_phase() {
        let mut p = pair(Config::default());
        assert!(!p.client.initiate_key_update(), "before confirmation");
        p.run(|_, _| {});
        let id = p.client.open(Dir::Bi).unwrap();
        p.client.write(id, Bytes::from(vec![1; 5000]));
        p.run(|_, _| {});
        // A number that was sent: some are left out.
        let last = p.client.spaces[2].largest_acked().unwrap();
        assert!(p.client.initiate_key_update());
        assert!(!p.client.initiate_key_update(), "nothing acked yet");
        p.client.write(id, Bytes::from(vec![2; 5000]));
        let mut buf = vec![0; 65536];
        let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
        // One of the last phase's packets, acknowledged late.
        assert!(last < p.client.phase_first_sent.unwrap());
        let ack = [0x02, 0x40 | (last >> 8) as u8, last as u8, 0, 0, 0];
        p.client
            .handle_payload(p.now, SpaceId::Data, Kind::Short, 0, &ack)
            .unwrap();
        assert!(!p.client.initiate_key_update(), "an ACK of the last phase");
        p.server.handle(p.now, &mut buf[..n]);
        p.run(|_, _| {});
        assert!(p.client.initiate_key_update());
        p.client.write(id, Bytes::from(vec![3; 5000]));
        p.client.finish(id);
        p.run(|_, _| {});
        // The server followed both and the data came through.
        assert_eq!((p.client.own_key_updates, p.server.key_updates), (2, 2));
        let mut got = Vec::new();
        p.server.accept_stream();
        p.server.read(id, |b| got.extend_from_slice(b));
        assert_eq!(got.len(), 15_000);
        assert!(p.server.is_finished(id));
    }

    /// The keys of the next phase are as much work as the first, and most of
    /// what a short connection holds: they are made once it lasts, and a
    /// peer that updates before that is followed all the same.
    #[test]
    fn the_next_keys_wait_until_a_connection_lasts() {
        for soon in [true, false] {
            let mut p = pair(Config::default());
            p.run(|_, _| {});
            let id = p.client.open(Dir::Bi).unwrap();
            p.client.write(id, Bytes::from(vec![1; 100]));
            p.run(|_, _| {});
            assert!(p.client.is_established() && p.server.is_established());
            assert!(p.client.next_keys.is_none() && p.server.next_keys.is_none());
            if soon {
                assert!(p.client.initiate_key_update());
                p.client.write(id, Bytes::from(vec![1; 100]));
                p.run(|_, _| {});
                assert_eq!((p.server.key_updates, p.server.own_key_updates), (1, 0));
                assert!(p.client.keys[2].is_some() && p.client.phase_acked);
            } else {
                p.client.write(id, Bytes::from(vec![1; 40 * 1200]));
                p.run(|_, _| {});
                assert!(p.server.next_keys.is_some());
            }
        }
    }

    #[test]
    fn too_many_forged_packets_close_the_connection() {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        p.server.aead_limits.1 = 3;
        let mut buf = vec![0; 2048];
        let id = p.client.open(Dir::Bi).unwrap();
        for k in 0..4 {
            p.client.write(id, Bytes::from(vec![k; 100]));
            let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
            buf[n - 1] ^= 1;
            assert!(!p.server.is_closed());
            p.server.handle(p.now, &mut buf[..n]);
        }
        let closed = events(&mut p.server).into_iter().any(|e| {
            matches!(
                e,
                Event::Closed(Closed::Local {
                    code: code::AEAD_LIMIT_REACHED,
                    ..
                })
            )
        });
        assert!(closed);
    }

    #[test]
    fn a_retry_sends_the_client_back_with_its_token() {
        let mut p = pair_retried(Config::default());
        p.run(|_, _| {});
        assert!(p.client.is_established() && p.server.is_established());
        assert_eq!(p.client.retry_scid, Some(cid(9)));
        let id = p.client.open(Dir::Bi).unwrap();
        p.client.write(id, Bytes::from(vec![5; 100_000]));
        p.client.finish(id);
        p.run(|_, _| {});
        let mut got = 0;
        p.server.accept_stream();
        p.server.read(id, |b| got += b.len());
        assert_eq!(got, 100_000);
    }

    /// A token from an earlier connection goes in the client's Initial
    /// packets until a Retry brings another, and once the server has
    /// answered it is too late to set one.
    #[test]
    fn a_token_set_before_the_first_packet_goes_in_the_initial() {
        let (sc, cc) = configs();
        let (mut p, _) = unstarted(sc, cc.clone());
        // Too late: the first flight is out.
        let mut c = Connection::connect(
            cc,
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            p.now,
        )
        .unwrap();
        c.set_token(b"from last time".to_vec());
        let mut buf = vec![0; 2048];
        let n = c.poll_transmit(p.now, &mut buf).unwrap();
        assert_eq!(
            packet::parse(&buf[..n], 8).unwrap().token,
            b"from last time"
        );
        // A Retry's token takes its place.
        let mut retry = [0; 256];
        let r = packet::write_retry(&mut retry, &cid(1), &cid(9), &cid(7), b"retry").unwrap();
        c.handle(p.now, &mut retry[..r]);
        c.set_token(b"again".to_vec());
        let n = c.poll_transmit(p.now, &mut buf).unwrap();
        assert_eq!(packet::parse(&buf[..n], 8).unwrap().token, b"retry");
        // A server has no use for one.
        p.server.set_token(b"x".to_vec());
        assert!(p.server.token.is_empty());
    }

    /// NEW_TOKEN frames reach the client as events, each token once, also
    /// when the packet that carried them is lost; a client's is refused.
    #[test]
    fn new_tokens_reach_the_client_through_loss() {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        events(&mut p.client);
        p.server.send_new_token(b"one".to_vec());
        p.server.send_new_token(b"two".to_vec());
        p.server.send_new_token(Vec::new());
        p.client.send_new_token(b"not a client's to give".to_vec());
        assert!(p.client.new_tokens_due.is_empty());
        let from = p.sent[1];
        let mut got = Vec::new();
        p.run_lossy(
            Duration::from_secs(60),
            // The first packet with the tokens is lost.
            |dir, k, _| {
                if dir == 1 && k == from {
                    Fate::Drop
                } else {
                    Fate::Deliver
                }
            },
            |c, _| {
                got.extend(events(c).into_iter().filter_map(|e| match e {
                    Event::NewToken(t) => Some(t),
                    _ => None,
                }));
                got.len() >= 2
            },
        );
        got.sort();
        assert_eq!(got, [b"one".to_vec(), b"two".to_vec()]);
        p.run(|_, _| {});
        assert!(!events(&mut p.client)
            .iter()
            .any(|e| matches!(e, Event::NewToken(_))));
        assert!(p.server.new_tokens_due.is_empty());
        // Acknowledged, they make room for the next.
        assert_eq!(p.server.tokens_outstanding(), 0);
    }

    #[test]
    fn a_retry_is_taken_once_and_only_if_it_is_right() {
        let (_, cc) = configs();
        let now = Instant::now();
        let connect = || {
            Connection::connect(
                cc.clone(),
                Config::default(),
                "localhost".try_into().unwrap(),
                cid(1),
                cid(7),
                now,
            )
            .unwrap()
        };
        let mut buf = vec![0; 2048];
        let mut retry = [0; 256];
        // A wrong tag (made for another first Destination Connection ID),
        // an empty token, a Source Connection ID equal to the first
        // Destination one, one for another client: all dropped.
        for (odcid, token, scid, dcid) in [
            (cid(8), &b"tok"[..], cid(9), cid(1)),
            (cid(7), &b""[..], cid(9), cid(1)),
            (cid(7), &b"tok"[..], cid(7), cid(1)),
            (cid(7), &b"tok"[..], cid(9), cid(3)),
        ] {
            let mut c = connect();
            c.poll_transmit(now, &mut buf).unwrap();
            let r = packet::write_retry(&mut retry, &dcid, &scid, &odcid, token).unwrap();
            c.handle(now, &mut retry[..r]);
            assert_eq!(c.retry_scid, None);
        }
        // A second Retry changes nothing.
        let mut c = connect();
        c.poll_transmit(now, &mut buf).unwrap();
        let r = packet::write_retry(&mut retry, &cid(1), &cid(9), &cid(7), b"one").unwrap();
        c.handle(now, &mut retry[..r]);
        let r = packet::write_retry(&mut retry, &cid(1), &cid(5), &cid(7), b"two").unwrap();
        c.handle(now, &mut retry[..r]);
        assert_eq!((c.retry_scid, &c.token[..]), (Some(cid(9)), &b"one"[..]));
        // The resent Initial carries the whole ClientHello again, padded.
        let n = c.poll_transmit(now, &mut buf).unwrap();
        assert!(n >= MIN_INITIAL);
        assert_eq!(packet::parse(&buf[..n], 8).unwrap().token, b"one");
    }

    #[test]
    fn a_server_that_did_not_retry_cannot_claim_it() {
        // The client got no Retry, the server says it sent one: refused.
        let (sc, cc) = configs();
        let now = Instant::now();
        let mut client = Connection::connect(
            cc,
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap();
        let mut buf = vec![0; 65536];
        let n = client.poll_transmit(now, &mut buf).unwrap();
        let mut server =
            Connection::accept_retried(sc, Config::default(), cid(2), cid(7), cid(1), cid(7), now)
                .unwrap();
        server.handle(now, &mut buf[..n]);
        let mut p = Pair {
            client,
            server,
            now,
            sent: [1, 0],
            largest: n,
        };
        p.run(|_, _| {});
        let refused = events(&mut p.client).into_iter().any(|e| {
            matches!(
                e,
                Event::Closed(Closed::Local {
                    code: code::TRANSPORT_PARAMETER_ERROR,
                    ..
                })
            )
        });
        assert!(refused);
    }

    #[test]
    fn version_negotiation_ends_the_attempt_only_when_it_should() {
        let (_, cc) = configs();
        let now = Instant::now();
        let connect = || {
            Connection::connect(
                cc.clone(),
                Config::default(),
                "localhost".try_into().unwrap(),
                cid(1),
                cid(7),
                now,
            )
            .unwrap()
        };
        let mut buf = vec![0; 2048];
        let mut vn = [0; 64];
        // Our version listed, or the wrong IDs: dropped.
        for (dcid, scid, versions) in [
            (cid(7), cid(1), &[0x0a0a_0a0a, packet::V1][..]),
            (cid(8), cid(1), &[0x0a0a_0a0a][..]),
            (cid(7), cid(2), &[0x0a0a_0a0a][..]),
        ] {
            let mut c = connect();
            c.poll_transmit(now, &mut buf).unwrap();
            // Answering a packet from `scid` to `dcid`.
            let n = packet::write_version_negotiation(&mut vn, &dcid, &scid, versions, 3).unwrap();
            c.handle(now, &mut vn[..n]);
            assert!(!c.is_closed());
        }
        // Not ours: the attempt ends.
        let mut c = connect();
        c.poll_transmit(now, &mut buf).unwrap();
        let n = packet::write_version_negotiation(&mut vn, &cid(7), &cid(1), &[0x0a0a_0a0a, 2], 3)
            .unwrap();
        c.handle(now, &mut vn[..n]);
        assert!(c.is_closed());
        assert!(c.poll_transmit(now, &mut buf).is_none());
        assert!(
            events(&mut c).contains(&Event::Closed(Closed::VersionMismatch(vec![
                0x0a0a_0a0a,
                2
            ])))
        );
    }

    /// Configurations for early data, and a first connection that leaves
    /// the client a ticket.
    fn early_configs(server_early: bool) -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
        let (sc, cc) = configs();
        let mut sc = (*sc).clone();
        sc.max_early_data_size = u32::MAX;
        let mut cc = (*cc).clone();
        cc.enable_early_data = true;
        let (sc, cc) = (Arc::new(sc), Arc::new(cc));
        let mut p = pair_with(Config::default(), sc.clone(), cc.clone());
        p.run(|_, _| {});
        assert!(p.client.is_established() && !p.client.has_0rtt());
        let mut later = (*sc).clone();
        if !server_early {
            later.max_early_data_size = 0;
        }
        (Arc::new(later), cc)
    }

    /// A client that sends `data` on a stream in 0-RTT, and the server its
    /// first datagram reached.
    fn early_pair(
        sc: Arc<rustls::ServerConfig>,
        cc: Arc<rustls::ClientConfig>,
        data: &'static [u8],
    ) -> (Pair, StreamId) {
        let now = Instant::now();
        let mut client = Connection::connect(
            cc,
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap();
        assert!(client.has_0rtt(), "resuming with early data");
        let id = client.open(Dir::Bi).unwrap();
        client.write(id, Bytes::from_static(data));
        client.finish(id);
        let mut buf = vec![0; 65536];
        let n = client.poll_transmit(now, &mut buf).unwrap();
        let h = packet::parse(&buf[..n], 8).unwrap();
        let (dcid, scid) = (
            ConnectionId::new(h.dcid).unwrap(),
            ConnectionId::new(h.scid).unwrap(),
        );
        let mut server =
            Connection::accept(sc, Config::default(), cid(2), dcid, scid, now).unwrap();
        server.handle(now, &mut buf[..n]);
        let p = Pair {
            client,
            server,
            now,
            sent: [1, 0],
            largest: n,
        };
        (p, id)
    }

    #[test]
    fn early_data_arrives_with_the_first_flight() {
        let (sc, cc) = early_configs(true);
        let (mut p, id) = early_pair(sc, cc, b"early");
        // Before any answer, the server has the stream and its data.
        assert!(p.server.has_0rtt() && !p.server.is_established());
        assert_eq!(p.server.accept_stream(), Some(id));
        let mut got = Vec::new();
        p.server.read(id, |b| got.extend_from_slice(b));
        assert_eq!(got, b"early");
        assert!(p.server.is_finished(id));
        p.server.write(id, Bytes::from_static(b"answer"));
        p.server.finish(id);
        let mut back = Vec::new();
        p.run(|c, _| {
            c.read(id, |b| back.extend_from_slice(b));
        });
        assert!(p.client.is_established() && p.client.accepted_0rtt());
        assert_eq!(back, b"answer");
        assert!(!events(&mut p.client).contains(&Event::ZeroRttRejected));
    }

    /// RFC 9001, 4.9.3: a server's 0-RTT keys go a while after the first
    /// 1-RTT packet, whether or not anything more comes.
    #[test]
    fn the_keys_of_early_data_go_by_themselves() {
        let (sc, cc) = early_configs(true);
        let (mut p, _) = early_pair(sc, cc, b"early");
        let mut buf = vec![0; 65536];
        for _ in 0..5 {
            while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
                p.client.handle(p.now, &mut buf[..n]);
            }
            while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
                p.server.handle(p.now, &mut buf[..n]);
            }
        }
        assert!(p.server.zero_rtt.is_some());
        let until = p.server.zero_rtt_until.expect("1-RTT packets came");
        assert!(until <= p.now + p.server.drain_time());
        assert!(p.server.next_timeout().unwrap() <= until);
        p.server.on_timeout(until);
        assert!(p.server.zero_rtt.is_none());
    }

    #[test]
    fn refused_early_data_starts_the_streams_again() {
        let (sc, cc) = early_configs(false);
        let (mut p, id) = early_pair(sc, cc, b"early");
        assert!(!p.server.has_0rtt());
        assert_eq!(p.server.accept_stream(), None);
        p.run(|_, _| {});
        assert!(p.client.is_established() && !p.client.accepted_0rtt());
        assert!(events(&mut p.client).contains(&Event::ZeroRttRejected));
        // Nothing of it is counted as under way or held any longer.
        p.client.audit().unwrap();
        assert_eq!(p.client.write_room(), p.client.config.send_buffer);
        // The stream is gone, and its number comes round again.
        assert!(!p.client.write(id, Bytes::from_static(b"x")));
        assert_eq!(p.client.open(Dir::Bi), Some(id));
        p.client.write(id, Bytes::from_static(b"again"));
        p.client.finish(id);
        let mut got = Vec::new();
        p.run(|_, s| {
            while s.accept_stream().is_some() {}
            s.read(id, |b| got.extend_from_slice(b));
        });
        assert_eq!(got, b"again");
    }

    #[test]
    fn datagrams_go_both_ways_once_negotiated() {
        let with = Config {
            datagram_frame_size: Some(65_535),
            ..Config::default()
        };
        let mut p = pair(with.clone());
        p.run(|_, _| {});
        let max = p.client.max_datagram_size().unwrap();
        assert!(max > 1100 && max < 1452, "{max}");
        for i in 0..20u8 {
            p.client.send_datagram(Bytes::from(vec![i; 1000])).unwrap();
        }
        assert_eq!(
            p.client.send_datagram(Bytes::from(vec![0; max + 1])),
            Err(DatagramError::TooLarge { max })
        );
        p.server.send_datagram(Bytes::from_static(b"pong")).unwrap();
        p.run(|_, _| {});
        assert!(events(&mut p.server).contains(&Event::Datagrams));
        let got: Vec<Bytes> = std::iter::from_fn(|| p.server.recv_datagram()).collect();
        assert_eq!(got.len(), 20);
        assert!(got
            .iter()
            .enumerate()
            .all(|(i, d)| d[..] == [i as u8; 1000][..]));
        assert_eq!(p.client.recv_datagram().as_deref(), Some(&b"pong"[..]));
        // A peer that takes none: refused before anything is sent.
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        assert_eq!(
            p.client.send_datagram(Bytes::from_static(b"x")),
            Err(DatagramError::NotNegotiated)
        );
    }

    #[test]
    fn lost_datagrams_stay_lost_and_a_full_queue_drops_the_oldest() {
        let with = Config {
            datagram_frame_size: Some(65_535),
            // Room for ten of 1,000 bytes, each with its place in the queue.
            datagram_buffer: 10 * queued_size(&Bytes::from(vec![0; 1000])),
            ..Config::default()
        };
        let mut p = pair(with);
        p.run(|_, _| {});
        for i in 0..10u8 {
            p.client.send_datagram(Bytes::from(vec![i; 1000])).unwrap();
        }
        // One datagram in three lost: never sent again.
        p.run_lossy(
            Duration::from_secs(10),
            |dir, n, _| {
                if dir == 0 && n % 3 == 0 {
                    Fate::Drop
                } else {
                    Fate::Deliver
                }
            },
            |_, s| s.datagrams_in.len() >= 6,
        );
        p.run(|_, _| {});
        let got = std::iter::from_fn(|| p.server.recv_datagram()).count();
        assert!((5..10).contains(&got), "{got}");
        // Eleven queued against room for ten: the first goes.
        for i in 0..11u8 {
            p.client.send_datagram(Bytes::from(vec![i; 1000])).unwrap();
        }
        assert_eq!(p.client.datagrams_dropped, 1);
        assert_eq!(p.client.datagrams_out.front().map(|d| d[0]), Some(1));
    }

    fn new_cid_frame<'a>(seq: u64, rpt: u64, cid: &'a [u8], token: &'a [u8; 16]) -> Frame<'a> {
        Frame::NewConnectionId {
            seq,
            retire_prior_to: rpt,
            cid,
            reset_token: token,
        }
    }

    #[test]
    fn spare_connection_ids_go_out_and_retired_ones_come_back() {
        let mut p = pair(Config {
            active_cid_limit: 4,
            ..Config::default()
        });
        // None for a client that may never finish.
        assert!(p.server.peer_params.is_some() && !p.server.is_established());
        assert_eq!(p.server.cids_wanted(), 0);
        p.run(|_, _| {});
        // Our limit is 4 each way: the handshake's ID and three more.
        assert_eq!(p.server.cids_wanted(), 3);
        // However many the peer would keep, a few are enough.
        let limit = |c: &mut Connection, n| {
            let p = c.peer_params.as_mut().unwrap();
            std::mem::replace(&mut p.active_connection_id_limit, n)
        };
        let was = limit(&mut p.server, crate::native::varint::MAX);
        assert_eq!(p.server.cids_wanted() as u64, MAX_LOCAL_CIDS - 1);
        limit(&mut p.server, was);
        assert!(!p.server.add_cid(ConnectionId::new(&[3; 9]).unwrap()));
        assert!(!p.server.add_cid(cid(2)));
        for (s, c) in [(20, 30), (21, 31), (22, 32)] {
            assert!(p.server.add_cid(cid(s)));
            assert!(p.client.add_cid(cid(c)));
        }
        assert_eq!(p.server.cids_wanted(), 0);
        p.run(|_, _| {});
        assert_eq!(p.client.remote_cids.len(), 4);
        assert_eq!(p.server.remote_cids.len(), 4);
        // The server asks for everything below sequence number 2 back (as
        // a NEW_CONNECTION_ID for 3 again, retire_prior_to raised): the
        // client moves to the server's ID 2 and retires 0 and 1.
        let (c3, t3) = p.client.remote_cids.get(3).unwrap();
        p.client
            .handle_frame(p.now, SpaceId::Data, new_cid_frame(3, 2, &c3, &t3.unwrap()))
            .unwrap();
        assert_eq!(p.client.remote_cid, cid(21));
        p.run(|_, _| {});
        let retired: Vec<_> = events(&mut p.server)
            .into_iter()
            .filter_map(|e| match e {
                Event::CidRetired(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(retired, [cid(20), cid(2)]);
        assert_eq!(p.server.rx_dcid, cid(21));
        assert_eq!(p.server.local_cids().count(), 2);
        // What it calls itself is one of them.
        p.server.audit().unwrap();
        assert_eq!(p.server.state, State::Established);
        assert_eq!(p.client.state, State::Established);
        // Two more to fill the client's limit again.
        assert_eq!(p.server.cids_wanted(), 2);
        assert!(p.server.add_cid(cid(23)));
        assert!(p.server.add_cid(cid(24)));
        p.run(|_, _| {});
        let seqs: Vec<u64> = p.client.remote_cids.iter().map(|x| x.0).collect();
        assert_eq!(seqs, [2, 3, 4, 5]);
        // A stream still echoes over the new IDs.
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"ping")));
        assert!(p.client.finish(id));
        p.run(|_, _| {});
        let mut got = Vec::new();
        p.server.read(id, |b| got.extend_from_slice(b)).unwrap();
        assert_eq!(got, b"ping");
    }

    #[test]
    fn connection_id_frames_that_break_the_rules_close_the_connection() {
        let mut p = pair(Config {
            active_cid_limit: 4,
            ..Config::default()
        });
        p.run(|_, _| {});
        let now = p.now;
        let c = &mut p.client;
        let code_of = |r: Result<(), TransportError>| r.unwrap_err().code;
        // Up to the limit of 4, then refused.
        for seq in 1..4u8 {
            c.handle_frame(
                now,
                SpaceId::Data,
                new_cid_frame(seq.into(), 0, &[40 + seq; 8], &[seq; 16]),
            )
            .unwrap();
        }
        // The same frame again is fine; the same number for another ID is
        // not.
        c.handle_frame(now, SpaceId::Data, new_cid_frame(3, 0, &[43; 8], &[3; 16]))
            .unwrap();
        assert_eq!(
            code_of(c.handle_frame(now, SpaceId::Data, new_cid_frame(3, 0, &[49; 8], &[3; 16]))),
            code::PROTOCOL_VIOLATION
        );
        assert_eq!(
            code_of(c.handle_frame(now, SpaceId::Data, new_cid_frame(3, 0, &[43; 8], &[9; 16]))),
            code::PROTOCOL_VIOLATION
        );
        // Nor is the same ID under another number.
        assert_eq!(
            code_of(c.handle_frame(now, SpaceId::Data, new_cid_frame(4, 0, &[43; 8], &[3; 16]))),
            code::PROTOCOL_VIOLATION
        );
        assert_eq!(
            code_of(c.handle_frame(now, SpaceId::Data, new_cid_frame(4, 0, &[44; 8], &[4; 16]))),
            code::CONNECTION_ID_LIMIT_ERROR
        );
        // Retiring through 4 makes room; an ID below retire_prior_to that
        // arrives late goes straight back.
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        let c = &mut p.client;
        c.handle_frame(now, SpaceId::Data, new_cid_frame(5, 5, &[45; 8], &[5; 16]))
            .unwrap();
        assert_eq!(c.remote_cid, ConnectionId::new(&[45; 8]).unwrap());
        assert_eq!(c.retires_due, [0]);
        c.handle_frame(now, SpaceId::Data, new_cid_frame(2, 0, &[42; 8], &[2; 16]))
            .unwrap();
        assert_eq!(c.retires_due, [0, 2]);
        assert_eq!(c.remote_cids.len(), 1);
        // RETIRE_CONNECTION_ID for an ID never issued, or for the one the
        // packet came to.
        let s = &mut p.server;
        assert_eq!(
            code_of(s.handle_frame(now, SpaceId::Data, Frame::RetireConnectionId(1))),
            code::PROTOCOL_VIOLATION
        );
        assert_eq!(s.rx_dcid, cid(2));
        assert_eq!(
            code_of(s.handle_frame(now, SpaceId::Data, Frame::RetireConnectionId(0))),
            code::PROTOCOL_VIOLATION
        );
    }

    #[test]
    fn a_stateless_reset_closes_the_connection_and_nothing_else_does() {
        let key = Arc::new(crate::native::token::ResetKey::random());
        let config = Config {
            reset_key: Some(key.clone()),
            ..Config::default()
        };
        let mut p = pair(config);
        p.run(|_, _| {});
        events(&mut p.client);
        let token = key.token(&cid(2));
        let random = [0x5a; 64];
        let mut out = [0; 64];
        // Too short or the wrong token: ignored.
        let mut bad = [0; 20];
        bad[4..].copy_from_slice(&token);
        bad[0] = 0x40;
        p.client.handle(p.now, &mut bad);
        let n = packet::write_stateless_reset(&mut out, 40, &[7; 16], &random).unwrap();
        p.client.handle(p.now, &mut out[..n]);
        assert!(events(&mut p.client).is_empty());
        assert_eq!(p.client.state, State::Established);
        // The server's: the client stops at once.
        let n = packet::write_stateless_reset(&mut out, 40, &token, &random).unwrap();
        p.client.handle(p.now, &mut out[..n]);
        assert_eq!(events(&mut p.client), [Event::Closed(Closed::Reset)]);
        assert_eq!(p.client.state, State::Draining);
        assert!(p.client.poll_transmit(p.now, &mut out).is_none());
        // And is gone after three PTOs (RFC 9000, 10.2.2).
        let gone = p.client.next_timeout().expect("an end of the draining");
        p.client.on_timeout(gone);
        assert!(p.client.is_closed());
    }

    const SERVER_AT: &str = "192.0.2.1:443";
    const CLIENT_AT: &str = "198.51.100.7:50000";

    fn at(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    impl Pair {
        /// Moves datagrams with addresses: the client's come from
        /// `client_at()` as it is when they go, the server's reach the
        /// client only if sent to it then (an old address is gone). Timers
        /// fire on virtual time when nothing moves; `app` runs between
        /// rounds and says when it is done.
        fn run_at(
            &mut self,
            limit: Duration,
            mut client_at: impl FnMut(&Connection) -> SocketAddr,
            mut app: impl FnMut(&mut Connection, &mut Connection) -> bool,
        ) {
            let start = self.now;
            let mut buf = vec![0; 65536];
            loop {
                let mut moved = false;
                while let Some(t) = self.client.poll_transmit_to(self.now, &mut buf) {
                    moved = true;
                    let from = client_at(&self.client);
                    self.server
                        .handle_from(self.now, from, &mut buf[..t.len], t.ecn);
                }
                while let Some(t) = self.server.poll_transmit_to(self.now, &mut buf) {
                    moved = true;
                    if t.to == Some(client_at(&self.client)) {
                        self.client
                            .handle_from(self.now, at(SERVER_AT), &mut buf[..t.len], t.ecn);
                    }
                }
                if app(&mut self.client, &mut self.server) {
                    return;
                }
                if !moved {
                    let t = [self.client.next_timeout(), self.server.next_timeout()]
                        .into_iter()
                        .flatten()
                        .min()
                        .expect("a timer");
                    self.now = self.now.max(t);
                    self.client.on_timeout(self.now);
                    self.server.on_timeout(self.now);
                }
                assert!(self.now - start < limit, "stuck");
            }
        }
    }

    /// A pair with addresses, established, each side holding three spare
    /// IDs of the other's.
    fn addressed_pair() -> Pair {
        addressed_pair_with(Config::default())
    }

    fn addressed_pair_with(config: Config) -> Pair {
        let mut p = pair(config);
        let client = p.client.local_cid;
        let mut first = true;
        // The server learns the client's address from its next datagram.
        p.server.remote = Some(at(CLIENT_AT));
        p.client.remote = Some(at(SERVER_AT));
        p.run_at(
            Duration::from_secs(5),
            |_| at(CLIENT_AT),
            |c, s| {
                if first && c.confirmed && s.confirmed {
                    first = false;
                    for b in 0..3 {
                        assert!(s.add_cid(cid(20 + b)));
                        assert!(c.add_cid(cid(30 + b)));
                    }
                }
                !first && c.remote_cids.len() == 4 && s.remote_cids.len() == 4
            },
        );
        assert_eq!(p.client.local_cid, client);
        p
    }

    /// Writes `n` bytes on a new client stream and runs until the server
    /// read them all, with the client at `client_at`.
    fn send_at(
        p: &mut Pair,
        n: usize,
        client_at: impl FnMut(&Connection) -> SocketAddr,
        mut midway: impl FnMut(&mut Connection, &mut Connection, usize),
    ) {
        let id = p.client.open(Dir::Uni).unwrap();
        assert!(p.client.write(id, Bytes::from(vec![7; n])));
        assert!(p.client.finish(id));
        let mut got = 0;
        p.run_at(Duration::from_secs(30), client_at, |c, s| {
            while s.accept_stream().is_some() {}
            s.read(id, |b| got += b.len());
            midway(c, s, got);
            got == n && s.is_finished(id)
        });
    }

    #[test]
    fn a_server_follows_its_client_through_a_nat_rebinding() {
        let mut p = addressed_pair();
        let window = p.server.cc.window();
        let old_cid = p.server.remote_cid;
        // A NAT gives another port to a datagram that goes out: from the first
        // the client sends after 300,000 bytes on. Until then the server's
        // reach it at the old one.
        let moves = std::cell::Cell::new(u64::MAX);
        send_at(
            &mut p,
            1 << 20,
            |c| {
                if c.spaces[2].next_pn() > moves.get() {
                    at("198.51.100.7:61000")
                } else {
                    at(CLIENT_AT)
                }
            },
            |c, _, got| {
                if got > 300_000 && moves.get() == u64::MAX {
                    moves.set(c.spaces[2].next_pn());
                }
            },
        );
        assert_eq!(p.server.remote_addr(), Some(at("198.51.100.7:61000")));
        assert!(p.server.path_validated());
        // Same host: the congestion window was kept, not reset to the
        // initial one. The client kept its ID of the server's, so the
        // server keeps its ID of the client's (RFC 9000, 9.5).
        assert!(p.server.cc.window() >= window);
        assert_eq!(p.server.remote_cid, old_cid);
    }

    #[test]
    fn a_client_that_moves_takes_its_connection_along() {
        let mut p = addressed_pair();
        let old_cid = p.client.remote_cid;
        send_at(&mut p, 100_000, |_| at(CLIENT_AT), |_, _, _| {});
        let server_old_cid = p.server.remote_cid;
        // Not a client's thing: a server cannot.
        assert!(!p.server.migrate(p.now));
        assert!(p.client.migrate(p.now));
        assert_ne!(p.client.remote_cid, old_cid);
        assert!(!p.client.path_validated());
        send_at(&mut p, 1 << 20, |_| at("203.0.113.9:4433"), |_, _, _| {});
        assert_eq!(p.server.remote_addr(), Some(at("203.0.113.9:4433")));
        // The client came with a new ID, and got one back (RFC 9000, 9.5).
        assert_ne!(p.server.remote_cid, server_old_cid);
        assert!(p.server.path_validated());
        assert!(p.client.path_validated());
        assert_eq!(p.server.state, State::Established);
        assert_eq!(p.client.state, State::Established);
    }

    #[test]
    fn probes_from_elsewhere_are_answered_there_and_move_nothing() {
        let mut p = addressed_pair();
        assert!(p.client.migrate(p.now));
        // The client's first datagram on the new path: PATH_CHALLENGE
        // alone, padded.
        let mut buf = vec![0; 65536];
        let t = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
        assert!(t.len >= MIN_INITIAL);
        let elsewhere = at("203.0.113.9:4433");
        p.server
            .handle_from(p.now, elsewhere, &mut buf[..t.len], t.ecn);
        assert_eq!(p.server.remote_addr(), Some(at(CLIENT_AT)));
        let r = p.server.poll_transmit_to(p.now, &mut buf).unwrap();
        assert_eq!(r.to, Some(elsewhere));
        assert!(r.len >= MIN_INITIAL);
        p.client
            .handle_from(p.now, at(SERVER_AT), &mut buf[..r.len], r.ecn);
        assert!(p.client.path_validated());
        // A client ignores datagrams from anywhere but the server.
        let n = p.server.poll_transmit(p.now, &mut buf);
        assert!(
            n.is_none() || {
                let before = p.client.bytes_in;
                p.client
                    .handle_from(p.now, at("192.0.2.99:443"), &mut buf[..n.unwrap()], None);
                p.client.bytes_in == before
            }
        );
    }

    #[test]
    fn a_path_response_goes_in_a_full_size_datagram() {
        // RFC 9000, 8.2.2: the datagram with a PATH_RESPONSE is padded to
        // 1,200 bytes. quiche keeps a path whose response came smaller
        // unvalidated, and the transfer stalls (interop rebind cases).
        let mut p = addressed_pair();
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"hello")));
        let mut buf = vec![0; 65536];
        let t = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
        // A NAT rebinding: the server sees the client elsewhere and
        // challenges the new address.
        let rebound = at("198.51.100.7:61000");
        p.server
            .handle_from(p.now, rebound, &mut buf[..t.len], t.ecn);
        assert_eq!(p.server.remote_addr(), Some(rebound));
        assert_eq!(p.server.validated_addr(), Some(at(CLIENT_AT)));
        let c = p.server.poll_transmit_to(p.now, &mut buf).unwrap();
        assert_eq!(c.to, Some(rebound));
        p.client
            .handle_from(p.now, at(SERVER_AT), &mut buf[..c.len], c.ecn);
        let r = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
        assert!(r.len >= MIN_INITIAL, "PATH_RESPONSE in {} bytes", r.len);
        p.server
            .handle_from(p.now, rebound, &mut buf[..r.len], r.ecn);
        assert!(p.server.path_validated());
        assert_eq!(p.server.validated_addr(), Some(rebound));
    }

    #[test]
    fn every_path_challenge_gets_its_response() {
        // ngtcp2 sends two PATH_CHALLENGEs at once on a new path; the
        // interop runner's rebind check wants a PATH_RESPONSE for each.
        // Only the last one was answered.
        let mut p = addressed_pair();
        let mut buf = vec![0; 65536];
        let mut sent = Vec::new();
        for _ in 0..2 {
            let id = p.client.open(Dir::Bi).unwrap();
            assert!(p.client.write(id, Bytes::from_static(b"hello")));
            let t = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
            sent.push((buf[..t.len].to_vec(), t.ecn));
        }
        // The client moves twice before any challenge reaches it.
        let mut challenges = Vec::new();
        let mut held = Vec::new();
        for ((mut d, ecn), to) in sent
            .into_iter()
            .zip(["198.51.100.7:61000", "198.51.100.7:61001"])
        {
            p.server.handle_from(p.now, at(to), &mut d, ecn);
            challenges.push(p.server.challenge.as_ref().unwrap().data);
            while let Some(c) = p.server.poll_transmit_to(p.now, &mut buf) {
                // The client is not where it was before any more.
                if c.to != Some(at(CLIENT_AT)) {
                    held.push((buf[..c.len].to_vec(), c.ecn));
                }
            }
        }
        for (mut d, ecn) in held {
            p.client.handle_from(p.now, at(SERVER_AT), &mut d, ecn);
        }
        assert_ne!(challenges[0], challenges[1]);
        assert_eq!(Vec::from(p.client.path_response.clone()), challenges);
        let mut full = 0;
        while let Some(t) = p.client.poll_transmit_to(p.now, &mut buf) {
            full += usize::from(t.len >= MIN_INITIAL);
        }
        assert!(p.client.path_response.is_empty());
        assert!(full >= 2, "{full} full-size datagrams");
    }

    #[test]
    fn a_path_that_fails_validation_is_left_for_the_last_good_one() {
        let mut p = addressed_pair();
        // An attacker forwards a copy of the client's next datagram from
        // elsewhere, ahead of the original: the server moves there and
        // challenges it, the original then counts as old.
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"hello")));
        let mut buf = vec![0; 65536];
        let t = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
        let mut copy = buf[..t.len].to_vec();
        let attacker = at("203.0.113.66:9999");
        p.server.handle_from(p.now, attacker, &mut copy, None);
        assert_eq!(p.server.remote_addr(), Some(attacker));
        assert!(!p.server.path_validated());
        assert_eq!(p.server.validated_addr(), Some(at(CLIENT_AT)));
        p.server
            .handle_from(p.now, at(CLIENT_AT), &mut buf[..t.len], None);
        assert_eq!(p.server.remote_addr(), Some(attacker));
        // Nothing answers there: three PTOs (at least three seconds) later
        // the server is back with the client.
        let deadline = p.server.challenge.as_ref().unwrap().deadline;
        while p.server.poll_transmit_to(p.now, &mut buf).is_some() {}
        p.now = deadline;
        p.server.on_timeout(p.now);
        assert_eq!(p.server.remote_addr(), Some(at(CLIENT_AT)));
        assert!(p.server.path_validated());
        assert_eq!(p.server.state, State::Established);
    }

    #[test]
    fn priorities_go_first_and_equals_take_turns() {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        let n = 200 * 1024;
        let ids: Vec<_> = (0..3).map(|_| p.client.open(Dir::Bi).unwrap()).collect();
        // The last opened goes first; the other two share.
        assert!(p.client.set_priority(ids[2], 1));
        for &id in &ids {
            assert!(p.client.write(id, Bytes::from(vec![7; n])));
            assert!(p.client.finish(id));
        }
        let mut got = [0usize; 3];
        // What the others had when each one was complete.
        let mut at_end: [Option<[usize; 3]>; 3] = [None; 3];
        p.run(|_, server| {
            while server.accept_stream().is_some() {}
            // All read first: a round can carry much of a window.
            for (i, &id) in ids.iter().enumerate() {
                server.read(id, |b| got[i] += b.len());
            }
            for i in 0..3 {
                if got[i] == n && at_end[i].is_none() {
                    at_end[i] = Some(got);
                }
            }
        });
        assert_eq!(got, [n; 3]);
        let first = at_end[2].unwrap();
        assert!(
            first[0] + first[1] < n / 4,
            "the high priority stream shared: {first:?}"
        );
        let a = at_end[0].unwrap();
        let b = at_end[1].unwrap();
        // Whichever ended first, the other was nearly there.
        let other = if a[0] == n && a[1] < n { a[1] } else { b[0] };
        assert!(
            other > n * 3 / 4,
            "equal priorities took no turns: {a:?} {b:?}"
        );
        // A stream with no sending half has no priority.
        let uni = p.server.open(Dir::Uni).unwrap();
        assert!(p.server.write(uni, Bytes::from_static(b"x")));
        p.run(|_, _| {});
        assert_eq!(p.client.accept_stream(), Some(uni));
        assert!(!p.client.set_priority(uni, 3));
    }

    #[test]
    fn keep_alive_holds_an_idle_connection_open() {
        for keep_alive in [None, Some(Duration::from_secs(4))] {
            let mut p = pair(Config {
                idle_timeout: Duration::from_secs(10),
                keep_alive,
                ..Config::default()
            });
            p.run(|_, _| {});
            for _ in 0..60 {
                p.now += Duration::from_secs(1);
                p.client.on_timeout(p.now);
                p.server.on_timeout(p.now);
                p.run(|_, _| {});
            }
            assert_eq!(p.client.has_ended(), keep_alive.is_none());
            assert_eq!(p.server.has_ended(), keep_alive.is_none());
        }
    }

    #[test]
    fn a_raised_stream_limit_is_told_and_resets_are_flushed() {
        let mut p = pair(Config {
            max_streams_bidi: 1,
            ..Config::default()
        });
        p.run(|_, _| {});
        let a = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.open(Dir::Bi).is_none());
        assert!(p.client.write(a, Bytes::from_static(b"hi")));
        assert!(p.client.finish(a));
        // Not flushed until the peer acknowledged the stream's end.
        assert!(!p.client.flushed());
        p.run(|_, server| {
            while server.accept_stream().is_some() {}
            server.read(a, |_| {});
            if server.is_finished(a) {
                server.finish(a);
            }
        });
        assert!(p.client.flushed());
        p.client.read(a, |_| {});
        assert!(events(&mut p.client).contains(&Event::StreamsAvailable));
        let b = p.client.open(Dir::Bi).unwrap();
        // A reset counts until it is acknowledged, even after the stream
        // is gone (the peer stops and resets its half too).
        assert!(p.client.write(b, Bytes::from_static(b"x")));
        assert!(p.client.reset(b, 9));
        assert!(!p.client.send_done(b));
        assert!(!p.client.flushed());
        p.run(|_, _| {});
        assert!(p.client.send_done(b));
        assert!(p.client.flushed());
        assert!(events(&mut p.client).contains(&Event::Writable(b)));
    }

    /// A connection's window grows for all its streams; a writer that its
    /// stream's own limit holds back would be woken to wait again.
    #[test]
    fn a_raised_connection_window_wakes_no_writer_its_stream_holds_back() {
        let mut p = pair(Config {
            stream_window: 1000,
            conn_window: 2000,
            ..Config::default()
        });
        p.run(|_, _| {});
        let full = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(full, Bytes::from(vec![1; 1000])));
        let read = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(read, Bytes::from(vec![1; 600])));
        p.run(|_, _| {});
        assert_eq!(p.client.stream_credit(full), Some(0));
        events(&mut p.client);
        let before = p.client.flow.credit();
        while p.server.accept_stream().is_some() {}
        assert_eq!(p.server.read_chunk(read).unwrap().len(), 600);
        p.run(|_, _| {});
        assert!(p.client.flow.credit() > before);
        let events = events(&mut p.client);
        assert!(events.contains(&Event::Writable(read)), "{events:?}");
        assert!(!events.contains(&Event::Writable(full)), "{events:?}");
    }

    #[test]
    fn a_stream_goes_when_its_reset_is_acknowledged_and_the_application_done() {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"x")));
        p.run(|_, _| {});
        while p.server.accept_stream().is_some() {}
        // The server resets its half and stops ours: the client's stream
        // is over on both halves, while its RESET_STREAM (sent for the
        // STOP_SENDING) is lost once.
        assert!(p.server.reset(id, 1));
        assert!(p.server.stop(id, 2));
        let mut buf = vec![0; 65536];
        let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
        p.client.handle(p.now, &mut buf[..n]);
        assert!(p.client.poll_transmit(p.now, &mut buf).is_some());
        // The application is told of both and done with it.
        assert!(events(&mut p.client).contains(&Event::StreamReset(id, 1)));
        assert_eq!(p.client.recv_reset(id), Some(1));
        assert_eq!(p.client.take_reset(id), Some(1));
        assert_eq!(p.client.stop_requested(id), Some(2));
        assert!(!p.client.reset(id, 0), "reset already");
        assert!(!p.client.send_done(id) && !p.client.flushed());
        // Lost; the PTO sends it again.
        for _ in 0..20 {
            p.now += Duration::from_millis(100);
            p.client.on_timeout(p.now);
            p.server.on_timeout(p.now);
            p.run(|_, _| {});
            if p.client.send_done(id) {
                break;
            }
        }
        assert!(p.client.send_done(id) && p.client.flushed());
        assert!(!p.client.streams.contains_key(&id));
        assert!(p.server.send_done(id));
        assert!(!p.server.streams.contains_key(&id));
    }

    /// What a peer makes of streams nobody takes: opened, reset and asked
    /// to stop, again and again, without acknowledging anything. They count
    /// against its limit until the application took them and let go, so it
    /// runs into the limit, not into this side's memory.
    #[test]
    fn streams_opened_and_reset_count_until_the_application_lets_go() {
        let config = Config {
            max_streams_bidi: 20,
            max_streams_uni: 20,
            ..Config::default()
        };
        for (dir, acks) in [(Dir::Bi, true), (Dir::Bi, false), (Dir::Uni, true)] {
            let mut p = pair(config.clone());
            p.run(|_, _| {});
            let mut opened = Vec::new();
            for _ in 0..100 {
                while let Some(id) = p.client.open(dir) {
                    p.client.write(id, Bytes::from_static(b"x"));
                    opened.push(id);
                }
                for &id in &opened {
                    p.client.reset(id, 1);
                    p.client.stop(id, 2);
                }
                if acks {
                    p.run(|_, _| {});
                } else {
                    let mut buf = vec![0; 2048];
                    while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
                        p.server.handle(p.now, &mut buf[..n]);
                    }
                }
            }
            assert_eq!(opened.len(), 20, "{dir:?}, acks {acks}");
            assert_eq!(p.server.accept_queue.len(), 20);
            assert!(p.server.resets_due.len() <= 20);
            // The application takes them: each it lets go of makes room.
            while let Some(id) = p.server.accept_stream() {
                assert_eq!(p.server.take_reset(id), Some(1));
                if dir == Dir::Bi {
                    p.server.reset(id, 0);
                }
            }
            p.run(|_, _| {});
            if acks {
                assert_eq!(p.server.streams.len(), 0);
                assert!(p.client.open(dir).is_some());
            }
        }
    }

    /// A FIN in a frame of its own, after everything was read: the stream
    /// goes, and the peer gets its credit back.
    #[test]
    fn a_fin_alone_ends_the_stream() {
        let config = Config {
            max_streams_uni: 10,
            ..Config::default()
        };
        let mut p = pair(config);
        p.run(|_, _| {});
        for i in 0..100 {
            let id = p.client.open(Dir::Uni).unwrap_or_else(|| {
                panic!("no credit for stream {i}");
            });
            p.client.write(id, Bytes::from_static(b"data"));
            p.run(|_, _| {});
            assert_eq!(p.server.accept_stream(), Some(id));
            assert_eq!(p.server.read_chunk(id).unwrap(), "data");
            assert_eq!(p.server.read_chunk(id), None);
            assert!(!p.server.is_finished(id));
            p.client.finish(id);
            p.run(|_, _| {});
            assert_eq!(p.server.read_chunk(id), None);
            assert!(p.server.is_finished(id));
            assert_eq!(p.server.streams.len(), 0);
            p.run(|_, _| {});
        }
    }

    /// A reset that comes after the whole stream was read changes nothing
    /// (RFC 9000, 3.2), and does not keep the stream.
    #[test]
    fn a_reset_after_the_end_was_read_is_too_late() {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        let id = p.client.open(Dir::Bi).unwrap();
        p.client.write(id, Bytes::from_static(b"GET /"));
        p.client.finish(id);
        p.run(|_, _| {});
        assert_eq!(p.server.accept_stream(), Some(id));
        assert_eq!(p.server.read_chunk(id).unwrap(), "GET /");
        assert_eq!(p.server.read_chunk(id), None);
        assert!(p.server.is_finished(id));
        events(&mut p.server);
        // A client that gives up its request says both.
        let reset = Frame::ResetStream {
            id: id.0,
            error: 7,
            final_size: 5,
        };
        p.server.handle_frame(p.now, SpaceId::Data, reset).unwrap();
        assert_eq!(events(&mut p.server), []);
        assert!(p.server.is_finished(id));
        assert_eq!(p.server.recv_reset(id), None);
        p.server.reset(id, 0);
        p.run(|_, _| {});
        assert_eq!(p.server.streams.len(), 0);
    }

    /// Whatever empties the send buffer tells who waits for room in it.
    #[test]
    fn room_made_by_a_reset_or_a_stop_is_told() {
        for stop in [false, true] {
            let mut p = pair(Config {
                send_buffer: 64 * 1024,
                ..Config::default()
            });
            p.run(|_, _| {});
            let id = p.client.open(Dir::Bi).unwrap();
            // Past the peer's window, so that it stays.
            p.client.write(id, Bytes::from(vec![7; 2 << 20]));
            p.run(|_, _| {});
            assert_eq!(p.client.write_room(), 0);
            p.client.want_room();
            events(&mut p.client);
            if stop {
                p.server.accept_stream();
                p.server.stop(id, 1);
                p.run(|_, _| {});
            } else {
                p.client.reset(id, 1);
            }
            assert!(events(&mut p.client).contains(&Event::WriteRoom), "{stop}");
            assert_eq!(p.client.write_room(), 64 * 1024);
            // And the bytes are gone, though the other half is open.
            let send = p.client.streams[&id].send.as_ref().unwrap();
            assert_eq!(send.buf.unacked(), 0);
        }
    }

    /// The unread bytes of a stream the peer reset, and those that will
    /// never come, are back in the connection's window at once, though the
    /// answer on the other half goes on.
    #[test]
    fn a_reset_gives_the_window_back_while_the_answer_goes_on() {
        let config = Config {
            stream_window: 64 * 1024,
            conn_window: 128 * 1024,
            ..Config::default()
        };
        let mut p = pair(config);
        p.run(|_, _| {});
        for i in 0..10 {
            let id = p.client.open(Dir::Bi).unwrap();
            assert!(p.client.write(id, Bytes::from(vec![7; 60 * 1024])));
            p.run(|_, _| {});
            assert_eq!(p.server.accept_stream(), Some(id));
            let recv = p.server.streams[&id].recv.as_ref().unwrap();
            assert_eq!(recv.highest(), 60 * 1024, "stream {i} held back");
            p.server.write(id, Bytes::from_static(b"on it"));
            p.client.reset(id, 1);
            p.run(|_, _| {});
        }
        assert_eq!(p.server.streams.len(), 10);
    }

    #[test]
    fn what_a_driver_asks_of_streams() {
        let config = Config {
            send_buffer: 64 * 1024,
            ..Config::default()
        };
        let mut p = pair(config);
        p.run(|_, _| {});
        let id = p.client.open(Dir::Bi).unwrap();
        // The send buffer bounds what may be queued, and room comes back
        // with acknowledgements.
        assert_eq!(p.client.write_room(), 64 * 1024);
        assert!(p.client.write(id, Bytes::from(vec![1; 64 * 1024])));
        assert_eq!(p.client.write_room(), 0);
        p.client.want_room();
        assert!(!p.client.send_done(id));
        p.run(|_, _| {});
        let evs = events(&mut p.client);
        assert!(evs.contains(&Event::WriteRoom));
        assert_eq!(p.client.write_room(), 64 * 1024);
        // The server reads it in one chunk, then nothing until more comes.
        while p.server.accept_stream().is_some() {}
        let chunk = p.server.read_chunk(id).unwrap();
        assert_eq!(chunk.len(), 64 * 1024);
        assert!(p.server.read_chunk(id).is_none());
        assert!(!p.server.is_finished(id));
        assert!(!p.server.opened_early(id));
        // FIN acknowledged: the sending half is done, and the writer told.
        assert!(p.client.finish(id));
        p.run(|_, _| {});
        assert!(p.client.send_done(id));
        assert!(events(&mut p.client).contains(&Event::Writable(id)));
        // STOP_SENDING and RESET_STREAM codes, as the peer sent them.
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"x")));
        p.run(|_, _| {});
        while p.server.accept_stream().is_some() {}
        assert!(p.server.stop(id, 77));
        assert!(p.server.reset(id, 78));
        // The stream is gone as soon as both came (its sending half reset,
        // its receiving half reset): the codes come with the events.
        p.run(|_, _| {});
        let evs = events(&mut p.client);
        assert!(evs.contains(&Event::StreamStopped(id, 77)));
        assert!(evs.contains(&Event::StreamReset(id, 78)));
        assert!(p.client.send_done(id));
        assert_eq!(p.client.write_room(), 64 * 1024);
        let st = p.client.stats();
        assert!(st.sent_packets > 0 && st.sent_datagrams > 0 && st.received_datagrams > 0);
        assert!(st.sent_bytes > 64 * 1024 && st.mtu >= MIN_INITIAL);
        assert!(st.rtt < Duration::from_secs(1) && st.congestion_window > 0);
    }

    #[test]
    fn congestion_control_holds_the_window() {
        // Without acknowledgements (all the server's datagrams lost after
        // the handshake), the client sends at most a window, then probes.
        // Pacing off, so the window goes in one burst.
        let mut p = pair(Config {
            pacing: false,
            ..Config::default()
        });
        p.run(|_, _| {});
        let id = p.client.open(Dir::Bi).unwrap();
        p.client.write(id, Bytes::from(vec![7; 1 << 20]));
        let mut buf = vec![0; 2048];
        let mut sent = 0;
        while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            sent += n;
        }
        let window = p.client.cc.window() as usize;
        assert_eq!(window, 12_000);
        assert!(sent <= window, "{sent} bytes past a window of {window}");
        assert!(
            sent >= window - MIN_INITIAL,
            "{sent} bytes, window {window}"
        );
        // The PTO fires and lets two probes out, no more.
        let t = p.client.next_timeout().unwrap();
        p.client.on_timeout(t);
        let mut probes = 0;
        while p.client.poll_transmit(t, &mut buf).is_some() {
            probes += 1;
        }
        assert_eq!(probes, 2);
    }

    /// Losses early on leave no trace in the ACKs of a long download: the
    /// receiver, which has nothing of its own to send, asks for an
    /// acknowledgement of its ACKs and forgets the ranges they reported
    /// (RFC 9000, 13.2.4). Kept, every ACK carried 64 of them for good.
    #[test]
    fn ack_ranges_do_not_pile_up_after_losses() {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        let id = p.client.open(Dir::Uni).unwrap();
        let data = Bytes::from(vec![7; 4 << 20]);
        p.client.write(id, data.clone());
        p.client.finish(id);
        let mut got = 0;
        let (mut most, mut last) = (0, 0);
        p.run_lossy(
            Duration::from_secs(300),
            |dir, n, _| {
                // One in twenty, in the first half.
                if dir == 0 && n < 1500 && n % 20 == 7 {
                    Fate::Drop
                } else {
                    Fate::Deliver
                }
            },
            |_, s| {
                last = s.spaces[2].ack_frame(Instant::now()).0.count();
                most = most.max(last);
                s.read(id, |b| got += b.len());
                s.is_finished(id)
            },
        );
        assert_eq!(got, data.len());
        assert!(most <= 20 && last <= 4, "{most} ranges, {last} at the end");
    }

    #[test]
    fn a_sender_held_by_the_window_grows_it() {
        // The window full and nothing else due, a transmit sends nothing:
        // the sender is held by the window, not application limited, so
        // the acknowledgements that come back grow the window (it once
        // stayed at the initial 12,000 bytes for a whole bulk transfer).
        let mut p = pair(Config {
            pacing: false,
            ..Config::default()
        });
        p.run(|_, _| {});
        let id = p.client.open(Dir::Bi).unwrap();
        p.client.write(id, Bytes::from(vec![7; 4 << 20]));
        let mut buf = vec![0; 2048];
        while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            p.server.handle(p.now, &mut buf[..n]);
        }
        assert!(!p.client.app_limited, "held by the window, not limited");
        p.run(|_, s| {
            s.read(id, |_| {});
        });
        let window = p.client.cc.window();
        assert!(
            window > 12_000 * 4,
            "window {window} after 4 MiB: {:?}",
            p.client.stats()
        );
    }

    /// What is acknowledged grows the window if it was full, even when the
    /// socket was too, and not when only the socket held the connection
    /// back.
    #[test]
    fn a_window_that_a_full_socket_leaves_unused_does_not_grow() {
        let mut p = pair(Config {
            pacing: false,
            ..Config::default()
        });
        p.run(|_, _| {});
        let id = p.client.open(Dir::Bi).unwrap();
        p.client.write(id, Bytes::from(vec![7; 4 << 20]));
        let mut buf = vec![0; 2048];
        let mut acknowledged = |datagrams: usize| {
            for _ in 0..datagrams {
                let Some(n) = p.client.poll_transmit(p.now, &mut buf) else {
                    break;
                };
                p.server.handle(p.now, &mut buf[..n]);
            }
            p.client.hold_back();
            while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
                p.client.handle(p.now, &mut buf[..n]);
            }
            p.client.cc.window()
        };
        let before = acknowledged(0);
        let grown = acknowledged(usize::MAX);
        assert!(grown > before, "{before} and {grown}");
        assert_eq!(acknowledged(4), grown);
        assert!(acknowledged(usize::MAX) > grown);
    }

    /// A flight that filled the window grows it by all that is acknowledged
    /// of it, though the socket is full before the second ACK comes. What
    /// has been sent counts until the peer has all there was.
    #[test]
    fn a_full_window_grows_for_each_ack_while_the_socket_is_full() {
        let mut p = pair(Config {
            pacing: false,
            ..Config::default()
        });
        p.run(|_, _| {});
        p.client.rest();
        assert_eq!(p.client.burst, 0);
        let id = p.client.open(Dir::Bi).unwrap();
        p.client.write(id, Bytes::from(vec![7; 100_000]));
        let (mut buf, mut acks, mut sent) = (vec![0; 2048], Vec::new(), 0);
        while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            sent += n as u64;
            p.server.handle(p.now, &mut buf[..n]);
            while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
                acks.push(buf[..n].to_vec());
            }
        }
        let before = p.client.cc.window();
        assert!(acks.len() > 2 && sent < 100_000);
        for mut ack in acks {
            p.client.hold_back();
            p.client.handle(p.now, &mut ack);
            p.client.rest();
        }
        let grown = p.client.cc.window() - before;
        assert!(grown * 10 > sent * 7, "{grown} of {sent}");
        assert!(p.client.burst >= sent);
        p.run(|_, _| {});
        p.client.rest();
        assert_eq!(p.client.burst, 0);
    }

    #[test]
    fn many_streams_open_past_the_limit_as_others_close() {
        let config = Config {
            max_streams_bidi: 4,
            ..Config::default()
        };
        let mut p = pair(config);
        p.run(|_, _| {});
        let mut done = 0;
        let mut opened = 0;
        for _ in 0..20 {
            while opened < 40 {
                let Some(id) = p.client.open(Dir::Bi) else {
                    break;
                };
                opened += 1;
                p.client.write(id, Bytes::from_static(b"ping"));
                p.client.finish(id);
            }
            p.run(|c, s| {
                while let Some(id) = s.accept_stream() {
                    s.write(id, Bytes::from_static(b"pong"));
                    s.finish(id);
                }
                let ids: Vec<_> = s.streams.keys().copied().collect();
                for id in ids {
                    s.read(id, |_| {});
                }
                let ids: Vec<_> = c.streams.keys().copied().collect();
                for id in ids {
                    let mut got = Vec::new();
                    c.read(id, |b| got.extend_from_slice(b));
                    if c.is_finished(id) && !c.streams.contains_key(&id) {
                        done += 1;
                    }
                }
            });
            if opened == 40 {
                break;
            }
        }
        assert_eq!(opened, 40, "MAX_STREAMS should have let all 40 open");
        assert!(p.client.streams.is_empty(), "{:?}", p.client.streams.keys());
        let _ = done;
    }

    #[test]
    fn cancelled_requests_give_their_streams_and_credit_back() {
        // A client opens all the streams it may, sends a request on each,
        // then cancels them while the server is answering: with
        // RESET_STREAM and STOP_SENDING, or STOP_SENDING alone. The
        // server's handlers go away without reading (what dropping a
        // stream's halves does). Each stream's credit, and the connection
        // window its unread request took, must come back: once they did
        // not, and the client could open no stream after the first 100.
        let config = Config {
            max_streams_bidi: 4,
            conn_window: 64 * 1024,
            stream_window: 64 * 1024,
            ..Config::default()
        };
        let mut p = pair(config);
        p.run(|_, _| {});
        for round in 0..20 {
            let mut ids = Vec::new();
            for i in 0..4 {
                let id = p
                    .client
                    .open(Dir::Bi)
                    .unwrap_or_else(|| panic!("round {round}, stream {i}: no stream credit"));
                assert!(p.client.write(id, Bytes::from(vec![1; 10_000])));
                assert!(p.client.finish(id));
                ids.push(id);
            }
            p.run(|_, s| {
                while let Some(id) = s.accept_stream() {
                    s.write(id, Bytes::from_static(b"partial"));
                }
            });
            for &id in &ids {
                if round % 2 == 0 {
                    p.client.reset(id, 0x10c);
                }
                p.client.stop(id, 0x10c);
            }
            p.run(|_, _| {});
            for &id in &ids {
                p.server.stop(id, 0);
                p.server.reset(id, 0);
            }
            p.run(|_, _| {});
            assert!(
                p.server.streams.is_empty(),
                "round {round}: server keeps {:?}",
                p.server.streams.keys()
            );
        }
        assert!(p.client.streams.is_empty(), "{:?}", p.client.streams.keys());
    }

    /// A second connection with the same configurations resumes the TLS
    /// session (a PSK, no certificate) and completes all the same.
    #[test]
    fn a_resumed_session_completes() {
        let (sc, cc) = configs();
        for round in 0..3 {
            let mut p = pair_with(Config::default(), sc.clone(), cc.clone());
            p.run(|_, _| {});
            assert!(
                p.client.is_established() && p.server.is_established(),
                "round {round}"
            );
            let id = p.client.open(Dir::Bi).unwrap();
            p.client.write(id, Bytes::from_static(b"hi"));
            p.client.finish(id);
            let mut got = Vec::new();
            p.run(|_, s| {
                while s.accept_stream().is_some() {}
                s.read(id, |b| got.extend_from_slice(b));
            });
            assert_eq!(got, b"hi", "round {round}");
        }
    }

    /// Found by the `conn` fuzz target: a peer's late STREAM or
    /// RESET_STREAM (a retransmission) for a stream already closed and
    /// dropped is ignored, where it used to panic.
    #[test]
    fn late_frames_for_a_dropped_stream_change_nothing() {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        let id = p.client.open(Dir::Bi).unwrap();
        p.client.write(id, Bytes::from_static(b"ping"));
        p.client.finish(id);
        let mut echoed = false;
        let mut back = Vec::new();
        p.run(|c, s| {
            while s.accept_stream().is_some() {}
            let mut got = Vec::new();
            s.read(id, |b| got.extend_from_slice(b));
            if !echoed && s.is_finished(id) {
                s.write(id, Bytes::from_static(b"pong"));
                s.finish(id);
                echoed = true;
            }
            c.read(id, |b| back.extend_from_slice(b));
        });
        assert_eq!(back, b"pong");
        assert!(!p.server.streams.contains_key(&id), "server kept stream 0");
        let frames = [
            Frame::Stream(frame::Stream {
                id: id.0,
                offset: 0,
                data: b"ping",
                fin: true,
            }),
            Frame::ResetStream {
                id: id.0,
                error: 1,
                final_size: 4,
            },
            Frame::StopSending { id: id.0, error: 1 },
            Frame::MaxStreamData {
                id: id.0,
                max: 1 << 20,
            },
        ];
        for (pn, f) in frames.iter().enumerate() {
            let mut buf = [0; 64];
            let n = f.encode(&mut buf).unwrap();
            let pn = 1_000 + pn as u64;
            p.server
                .handle_payload(p.now, SpaceId::Data, Kind::Short, pn, &buf[..n])
                .unwrap();
        }
        assert!(!p.server.is_closed());
        assert!(!p.server.streams.contains_key(&id));
    }

    #[test]
    fn closing_tells_the_peer() {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        events(&mut p.server);
        p.client.close(p.now, 42, "bye");
        p.run(|_, _| {});
        assert!(events(&mut p.server).contains(&Event::Closed(Closed::Peer {
            code: 42,
            app: true,
            reason: b"bye".to_vec(),
        })));
        // Both drain, then are closed.
        p.now += Duration::from_secs(4);
        p.client.on_timeout(p.now);
        p.server.on_timeout(p.now);
        assert!(p.client.is_closed() && p.server.is_closed());
    }

    #[test]
    fn a_server_sends_at_most_three_times_what_it_received() {
        let (sc, cc) = configs();
        let now = Instant::now();
        let mut client = Connection::connect(
            cc,
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap();
        let mut buf = vec![0; 65536];
        let n = client.poll_transmit(now, &mut buf).unwrap();
        let mut server =
            Connection::accept(sc, Config::default(), cid(2), cid(7), cid(1), now).unwrap();
        server.handle(now, &mut buf[..n]);
        let mut out = 0;
        while let Some(m) = server.poll_transmit(now, &mut buf) {
            out += m;
        }
        assert!(out > 0 && out <= 3 * n, "{out} bytes for {n} received");
    }

    #[test]
    fn idle_connections_time_out() {
        let config = Config {
            idle_timeout: Duration::from_secs(5),
            ..Config::default()
        };
        let mut p = pair(config);
        p.run(|_, _| {});
        let t = p.client.next_timeout().unwrap();
        assert!(t <= p.now + Duration::from_secs(5));
        p.client.on_timeout(t);
        assert!(p.client.is_closed());
        assert!(events(&mut p.client).contains(&Event::Closed(Closed::Idle)));
    }

    fn closed_with(c: &mut Connection, want: u64) -> bool {
        events(c)
            .into_iter()
            .any(|e| matches!(e, Event::Closed(Closed::Local { code, .. }) if code == want))
    }

    #[test]
    fn reserved_header_bits_are_a_protocol_violation() {
        // In a short header, once the connection is up.
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"x")));
        p.client.reserved_out = 1;
        let mut buf = vec![0; 65536];
        let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
        p.server.handle(p.now, &mut buf[..n]);
        assert!(closed_with(&mut p.server, code::PROTOCOL_VIOLATION));
        // In long headers, during the handshake: the client's answer to
        // the server's first flight.
        let mut p = pair(Config::default());
        p.client.reserved_out = u32::MAX;
        p.run(|_, _| {});
        assert!(!p.server.is_established());
        assert!(closed_with(&mut p.server, code::PROTOCOL_VIOLATION));
    }

    #[test]
    fn a_failed_handshake_does_not_complete_on_a_later_packet() {
        // The server fails after its first flight; the client's Finished
        // that comes next is not read (h3spec: CRYPTO in 0-RTT got a TLS
        // alert from a handshake that went on after the violation).
        let mut p = pair(Config::default());
        let mut buf = vec![0; 65536];
        while !p.client.is_established() {
            let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
            p.client.handle(p.now, &mut buf[..n]);
        }
        p.server.fail(
            p.now,
            TransportError::new(code::PROTOCOL_VIOLATION, 0, "test"),
        );
        while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            p.server.handle(p.now, &mut buf[..n]);
        }
        assert!(!p.server.is_established());
        assert!(!events(&mut p.server).contains(&Event::Connected));
    }

    #[test]
    fn a_close_during_the_handshake_goes_in_every_space() {
        // The server fails on the client's first datagram: it has 1-RTT
        // keys the client does not, so the close must also go in Initial
        // and Handshake packets the client can read.
        let mut p = pair(Config::default());
        p.server.fail(
            p.now,
            TransportError::new(code::PROTOCOL_VIOLATION, 0, "test"),
        );
        let mut buf = vec![0; 65536];
        let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
        assert!(p.server.poll_transmit(p.now, &mut buf[n..]).is_none());
        let kinds: Vec<Kind> = {
            let mut at = 0;
            let mut v = Vec::new();
            while at < n {
                let h = packet::parse(&buf[at..n], 8).unwrap();
                v.push(h.kind);
                if h.kind == Kind::Short {
                    break;
                }
                at += h.len;
            }
            v
        };
        assert_eq!(kinds, [Kind::Initial, Kind::Handshake, Kind::Short]);
        p.client.handle(p.now, &mut buf[..n]);
        assert!(events(&mut p.client).iter().any(|e| matches!(
            e,
            Event::Closed(Closed::Peer {
                code: code::PROTOCOL_VIOLATION,
                ..
            })
        )));
        // Once the handshake is confirmed, 1-RTT alone.
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        p.server.close(p.now, 7, "bye");
        let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
        assert_eq!(packet::parse(&buf[..n], 8).unwrap().kind, Kind::Short);
    }

    #[test]
    fn a_client_close_with_an_initial_is_padded_whatever_space_comes_last() {
        // The client has heard the server's first flight: Initial,
        // Handshake and 1-RTT keys, and closes before answering.
        let mut buf = vec![0; 65536];
        for skip in [None, Some(SpaceId::Data), Some(SpaceId::Handshake)] {
            let mut p = pair(Config::default());
            while !p.client.is_established() {
                let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
                p.client.handle(p.now, &mut buf[..n]);
            }
            assert!(p.client.keys.iter().all(Option::is_some));
            p.client.no_packets_in = skip;
            p.client.close(p.now, 7, "bye");
            let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
            assert!(n >= MIN_INITIAL, "{n} bytes without {skip:?}");
            p.server.handle(p.now, &mut buf[..n]);
            assert!(events(&mut p.server)
                .iter()
                .any(|e| matches!(e, Event::Closed(Closed::Peer { .. }))));
        }
    }
}
