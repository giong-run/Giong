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

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::net::SocketAddr;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use rustls::quic::{self as rq, DirectionalKeys, Keys, Secrets};

use super::cid::ConnectionId;
use super::frame::{self, code, ty, Close, Frame};
use super::mtu::MtuSearch;
use super::packet::{self, Kind};
use super::params::TransportParams;
use super::recovery::{self, Congestion, Controller, EcnCodepoint, EcnValidation, Pacer, Rtt};
use super::space::{AckPolicy, SpaceId, Spaces};
use super::stream::{self, ConnFlow, Dir, Initiator, Limits, Recv, Send, SendQueue, StreamId};
use super::tls::{self, Event as TlsEvent, Handshake};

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
            active_cid_limit: 4,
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

/// A PATH_CHALLENGE in progress (RFC 9000, 8.2).
#[derive(Clone, Copy, Debug)]
struct Challenge {
    data: [u8; 8],
    /// When it goes (again).
    next_send: Instant,
    /// When the path counts as failed.
    deadline: Instant,
}

/// What a path learned, kept to go back to if the next one fails
/// validation.
#[derive(Clone, Debug)]
struct PrevPath {
    remote: Option<SocketAddr>,
    rtt: Rtt,
    cc: Controller,
    mtu: MtuSearch,
    ecn: EcnValidation,
}

/// The frames of a packet sent only to probe or answer on a path.
#[derive(Clone, Copy, Debug, Default)]
struct PathFrames {
    challenge: Option<[u8; 8]>,
    response: Option<[u8; 8]>,
    /// Sent to another address than the path's: outside its congestion
    /// control.
    off_path: bool,
}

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
        }
    }
}

/// The `ack_delay_exponent` we announce.
const ACK_DELAY_EXPONENT: u64 = 3;

#[derive(Debug)]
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

impl From<stream::Error> for TransportError {
    fn from(e: stream::Error) -> TransportError {
        TransportError::new(e.code, 0, e.reason)
    }
}

impl From<tls::Error> for TransportError {
    fn from(e: tls::Error) -> TransportError {
        TransportError::new(e.code, ty::CRYPTO, e.reason)
    }
}

/// Header fields copied out of a received packet before it is opened in
/// place.
struct Parsed {
    kind: Kind,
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
    keys: [Option<Keys>; 3],
    /// 1-RTT secrets the next key updates derive from.
    next_secrets: Option<Secrets>,
    /// The keys of the next key phase, ready for the peer's update.
    next_keys: Option<rustls::quic::PacketKeySet>,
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
    /// When the peer's previous key goes: three PTOs after the update
    /// (RFC 9001, 6.5).
    prev_remote_until: Option<Instant>,
    /// The AEAD's confidentiality and integrity limits (RFC 9001, 6.6),
    /// and the packets received so far that failed authentication.
    aead_limits: (u64, u64),
    auth_failures: u64,
    discarded: [bool; 3],
    /// 0-RTT (RFC 9001, 4.6): a client resuming with early data seals with
    /// these keys until 1-RTT keys come; a server that took the early data
    /// opens with them until the first 1-RTT packet.
    zero_rtt: Option<DirectionalKeys>,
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
    local_cids: BTreeMap<u64, (ConnectionId, [u8; 16])>,
    next_local_seq: u64,
    new_cids_due: Vec<u64>,
    /// The peer's connection IDs by sequence number, with their stateless
    /// reset tokens; the one we send to, the peer's retire_prior_to, and
    /// those to retire.
    remote_cids: BTreeMap<u64, (ConnectionId, Option<[u8; 16]>)>,
    remote_seq: u64,
    /// The reset token of the ID we send to (`remote_cids[remote_seq]`),
    /// looked at for every datagram.
    remote_token: Option<[u8; 16]>,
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
    /// Client: the Source Connection ID of the server's first Initial.
    server_scid: Option<ConnectionId>,
    /// The token every Initial carries: the one of the server's Retry
    /// after it came (RFC 9000, 17.2.5), before that the one an earlier
    /// connection got in a NEW_TOKEN frame ([`Connection::set_token`]).
    /// And the Source Connection ID the Retry came from.
    token: Vec<u8>,
    pub(crate) retry_scid: Option<ConnectionId>,
    peer_params: Option<PeerParams>,
    state: State,
    close: Option<(bool, TransportError)>,
    /// Boxed: a node of the map has room for eleven.
    streams: BTreeMap<StreamId, Box<StreamState>>,
    accept_queue: VecDeque<StreamId>,
    bidi: Limits,
    uni: Limits,
    flow: ConnFlow,
    retx: HashMap<u32, Vec<Retx>, BuildHasherDefault<TokenHasher>>,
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
    /// The peer's address on the path in use, once known.
    remote: Option<SocketAddr>,
    /// Where the datagram being handled came from, and its length.
    rx_from: Option<SocketAddr>,
    rx_len: usize,
    /// Whether the packet being handled carried a frame other than the
    /// probing ones (RFC 9000, 9.1).
    rx_non_probing: bool,
    /// PATH_RESPONSEs owed to other addresses, with the length of the
    /// datagram that challenged (three times it may go back).
    off_path_responses: Vec<(SocketAddr, [u8; 8], usize)>,
    challenge: Option<Challenge>,
    prev_path: Option<Box<PrevPath>>,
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
    /// Streams with something to send, in the order they send it.
    send_queue: SendQueue,
    /// Streams whose RESET_STREAM is not acknowledged yet: sent again
    /// when lost, even once the stream itself is gone.
    resets_unacked: Vec<StreamId>,
    /// When a PING keeps the connection alive ([`Config::keep_alive`]).
    keep_alive_at: Option<Instant>,
    /// Streams whose MAX_STREAM_DATA may be due (some may no longer be).
    windows_due: Vec<StreamId>,
    close_sent: bool,
    /// Anti-amplification (RFC 9000, 8.1): a server sends at most three
    /// times what it received until the client's address is validated.
    validated: bool,
    bytes_in: u64,
    /// Packets authenticated so far: a short packet that did not add one
    /// may be a stateless reset.
    opened: u64,
    bytes_out: u64,
    idle_deadline: Instant,
    drain_deadline: Option<Instant>,
    events: VecDeque<Event>,
    // Loss recovery and congestion control (RFC 9002).
    rtt: Rtt,
    cc: Controller,
    pacer: Pacer,
    /// When the pacer lets the next datagram go, while it holds one back.
    paced_until: Option<Instant>,
    /// Bytes of packets in flight.
    in_flight: u64,
    /// Probe timeouts in a row without an acknowledgement.
    pto_count: u32,
    /// Ack-eliciting probe packets owed per space after a PTO.
    probes: [u8; 3],
    /// Handshake retransmissions left that go before the PTO, on a sign
    /// that the peer lost our CRYPTO data (RFC 9002, 6.2.3).
    speedups: u8,
    /// When the last packet was sent (the client's anti-deadlock timer).
    last_sent: Instant,
    /// Packets declared lost so far.
    pub(crate) lost_packets: u64,
    /// Set while the congestion window is full: packets carry ACKs only.
    ack_only: bool,
    /// The last time the connection could have sent more than it did, it
    /// had nothing to send (RFC 9002, 7.8): the window does not grow.
    app_limited: bool,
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

fn sidx(s: SpaceId) -> usize {
    match s {
        SpaceId::Initial => 0,
        SpaceId::Handshake => 1,
        SpaceId::Data => 2,
    }
}

/// Handshake retransmissions per connection that go before their PTO
/// ([`Connection::speed_up`]).
const HANDSHAKE_SPEEDUPS: u8 = 2;

const SPACES: [SpaceId; 3] = [SpaceId::Initial, SpaceId::Handshake, SpaceId::Data];

/// Emptied record lists a connection keeps for its next packets: about a
/// window's worth of packets in flight at a time.
const RETX_SPARE: usize = 256;

/// The hasher of packet tokens: a connection's own counter, never the
/// peer's choice, so a multiply spreads them well enough (SipHash cost
/// more than 1% of a bulk send).
#[derive(Default)]
struct TokenHasher(u64);

impl Hasher for TokenHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }

    fn write_u32(&mut self, n: u32) {
        self.0 = u64::from(n).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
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
        None => {
            use ring::rand::SecureRandom;
            let mut t = [0; 16];
            ring::rand::SystemRandom::new()
                .fill(&mut t)
                .expect("the system's random source");
            t
        }
    }
}

/// Equality that takes as long whatever the bytes (RFC 9000, 10.3: a
/// token compared faster when more of it matches leaks it).
fn same_token(a: &[u8; 16], b: &[u8]) -> bool {
    b.len() == 16 && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn initial_keys(dcid: &[u8], side: rustls::Side) -> Keys {
    let suite = rustls::crypto::ring::default_provider()
        .cipher_suites
        .iter()
        .find_map(|s| match s {
            rustls::SupportedCipherSuite::Tls13(t)
                if t.common.suite == rustls::CipherSuite::TLS13_AES_128_GCM_SHA256 =>
            {
                Some(*t)
            }
            _ => None,
        })
        .expect("ring provides TLS13_AES_128_GCM_SHA256");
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
        let initial = initial_keys(&original_dcid, rustls_side);
        Connection {
            side,
            version: packet::V1,
            hs,
            spaces: Spaces::default(),
            keys: [Some(initial), None, None],
            next_secrets: None,
            next_keys: None,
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
            local_cids: BTreeMap::from([(0, (local_cid, reset_token))]),
            next_local_seq: 1,
            new_cids_due: Vec::new(),
            remote_cids: BTreeMap::new(),
            remote_seq: 0,
            remote_token: None,
            retire_prior_to: 0,
            retires_due: Vec::new(),
            rx_dcid: local_cid,
            path_dcid: local_cid,
            original_dcid,
            remote_cid_set: false,
            server_scid: None,
            token: Vec::new(),
            retry_scid: None,
            peer_params: None,
            state: State::Handshaking,
            close: None,
            streams: BTreeMap::new(),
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
            remote: None,
            rx_from: None,
            rx_len: 0,
            rx_non_probing: false,
            off_path_responses: Vec::new(),
            challenge: None,
            prev_path: None,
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
            send_queue: SendQueue::default(),
            resets_unacked: Vec::new(),
            keep_alive_at: None,
            windows_due: Vec::new(),
            close_sent: false,
            validated: side == Initiator::Client,
            bytes_in: 0,
            opened: 0,
            bytes_out: 0,
            idle_deadline: now + config.idle_timeout,
            drain_deadline: None,
            events: VecDeque::new(),
            rtt: Rtt::default(),
            cc: Controller::new(config.congestion, config.max_datagram),
            pacer: Pacer::new(),
            paced_until: None,
            in_flight: 0,
            pto_count: 0,
            probes: [0; 3],
            speedups: HANDSHAKE_SPEEDUPS,
            last_sent: now,
            lost_packets: 0,
            ack_only: false,
            app_limited: true,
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

    /// A server connection for a client's first Initial packet, whose
    /// Destination and Source Connection IDs are `client_dcid` and
    /// `client_scid`. `local_cid` is the ID we pick. The Initial itself is
    /// then passed to [`Connection::handle`].
    pub fn accept(
        tls: Arc<rustls::ServerConfig>,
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
        Ok(c)
    }

    /// A server connection for a client's Initial that carried a valid
    /// Retry token (see [`super::token::TokenKey`]): `original_dcid` is
    /// what the token says the client's first Initial went to, and the
    /// client's address counts as validated (RFC 9000, 8.1.2).
    pub fn accept_retried(
        tls: Arc<rustls::ServerConfig>,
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
        c.validated = true;
        Ok(c)
    }

    /// A Retry from the server (RFC 9000, 17.2.5.2): taken once, before
    /// any Initial from the server, if its integrity tag is right and it
    /// carries a token. The client starts over towards the Retry's Source
    /// Connection ID, with new Initial keys and the token, and sends its
    /// handshake again; packet numbers go on.
    fn on_retry(&mut self, buf: &[u8], p: &Parsed) {
        if self.side != Initiator::Client
            || self.remote_cid_set
            || self.retry_scid.is_some()
            || p.dcid != self.local_cid
            || p.scid == self.remote_cid
            || !packet::retry_is_valid(&self.original_dcid, buf)
        {
            return;
        }
        let Ok(h) = packet::parse(buf, self.local_cid.len()) else {
            return;
        };
        if h.token.is_empty() {
            return;
        }
        self.token = h.token.to_vec();
        self.retry_scid = Some(p.scid);
        self.remote_cid = p.scid;
        self.keys[0] = Some(initial_keys(&p.scid, rustls::Side::Client));
        // What went out under the old keys goes again under the new ones;
        // the timers start over (RFC 9002, 6.3).
        for sent in self.spaces[0].discard() {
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
        self.events
            .push_back(Event::Closed(Closed::VersionMismatch(versions)));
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
        let e = self.events.pop_front()?;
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
        self.rx_ecn = ecn;
        self.handle_datagram(now, datagram);
        self.rx_ecn = None;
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
        match self.remote {
            None => self.remote = Some(from),
            Some(r) if r != from => {
                // Not before the handshake is confirmed (RFC 9000, 9).
                if self.side == Initiator::Client || !self.confirmed {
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

    /// Server: refuses the connection before reading anything of the
    /// handshake, with a CONNECTION_CLOSE of CONNECTION_REFUSED in an
    /// Initial packet (RFC 9000, 10.2.3).
    pub(super) fn refuse(&mut self, now: Instant) {
        self.close = Some((false, TransportError::new(code::CONNECTION_REFUSED, 0, "")));
        self.state = State::Closing;
        self.drain_deadline = Some(now + self.drain_time());
    }

    /// The stateless reset token of the peer's connection ID in use: a
    /// short packet ending in it ends the connection.
    pub(super) fn peer_reset_token(&self) -> Option<[u8; 16]> {
        self.remote_token
    }

    /// The peer's address on the path in use, once
    /// [`Connection::handle_from`] said it.
    pub fn remote_addr(&self) -> Option<SocketAddr> {
        self.remote
    }

    /// Whether the path in use is validated: the handshake did it for the
    /// first one, a PATH_RESPONSE for later ones.
    pub fn path_validated(&self) -> bool {
        self.validated && self.challenge.is_none()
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
            || !self.switch_remote_cid()
        {
            return false;
        }
        self.save_path();
        self.reset_path_state();
        self.start_challenge(now);
        true
    }

    /// The peer moved to `from`: the path follows (RFC 9000, 9.3).
    #[cold]
    fn on_peer_migrated(&mut self, now: Instant, from: SocketAddr) {
        self.save_path();
        let old = self.remote.replace(from);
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
            self.switch_remote_cid();
        }
        self.path_dcid = self.rx_dcid;
        self.start_challenge(now);
    }

    /// Keeps the path in use to go back to, if it is validated.
    #[cold]
    fn save_path(&mut self) {
        if !self.path_validated() {
            return;
        }
        self.prev_path = Some(Box::new(PrevPath {
            remote: self.remote,
            rtt: self.rtt,
            cc: self.cc.clone(),
            mtu: self.mtu.clone(),
            ecn: self.ecn.clone(),
        }));
    }

    #[cold]
    fn reset_path_state(&mut self) {
        self.rtt = Rtt::default();
        self.cc = Controller::new(self.config.congestion, self.config.max_datagram);
        self.mtu = MtuSearch::new(self.config.max_datagram, self.config.max_mtu);
        if let Some(p) = &self.peer_params {
            self.mtu.set_peer_max(p.max_udp_payload_size);
        }
        self.ecn = EcnValidation::new(self.config.ecn);
        self.pacer = Pacer::new();
    }

    #[cold]
    fn start_challenge(&mut self, now: Instant) {
        use ring::rand::SecureRandom;
        let mut data = [0; 8];
        ring::rand::SystemRandom::new()
            .fill(&mut data)
            .expect("the system's random source");
        // RFC 9000, 8.2.4: three PTOs, and no less than six initial RTTs.
        let wait = (self.pto() * 3).max(Duration::from_millis(6 * 333));
        self.challenge = Some(Challenge {
            data,
            next_send: now,
            deadline: now + wait,
        });
    }

    fn pto(&self) -> Duration {
        self.rtt.pto_base() + self.peer_max_ack_delay()
    }

    /// The path failed validation: back to the last validated one, or the
    /// end of the connection (RFC 9000, 9.3.2).
    #[cold]
    fn on_path_failed(&mut self) {
        self.challenge = None;
        match self.prev_path.take() {
            Some(p) => {
                self.remote = p.remote;
                self.rtt = p.rtt;
                self.cc = p.cc;
                self.mtu = p.mtu;
                self.ecn = p.ecn;
                self.validated = true;
            }
            None => {
                self.state = State::Closed;
                self.events.push_back(Event::Closed(Closed::PathFailed));
            }
        }
    }

    /// Moves to the peer's next unused connection ID and retires the one
    /// in use. Returns whether there was one.
    #[cold]
    fn switch_remote_cid(&mut self) -> bool {
        let Some((&seq, &(cid, _))) = self.remote_cids.range(self.remote_seq + 1..).next() else {
            return false;
        };
        let old = self.remote_seq;
        if self.remote_cids.remove(&old).is_some() {
            self.retires_due.push(old);
        }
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
                        self.fail(e);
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
            // The peer did not hear our CONNECTION_CLOSE: one more for each
            // datagram it sends, and nothing in it is read (RFC 9000,
            // 10.2.1). Read, a handshake failed on one packet could still
            // complete on the next.
            self.close_sent = false;
            return;
        }
        let mut at = 0;
        while at < datagram.len() {
            let rest = &mut datagram[at..];
            let Some(p) = Self::parse(rest, self.local_cid.len()) else {
                if at == 0 {
                    self.check_reset(now, datagram);
                }
                return;
            };
            let len = p.len;
            if p.kind == Kind::Short
                && self.side == Initiator::Server
                && self.state == State::Handshaking
            {
                // A server reads no 1-RTT packet before the handshake is
                // complete (RFC 9001, 5.7): acknowledged, it would tell the
                // client its handshake was confirmed, and a client whose
                // Finished was lost would never send it again. A few wait.
                if self.early_short.len() < EARLY_SHORT_KEPT {
                    self.early_short
                        .push((rest.to_vec(), self.rx_from, self.rx_ecn));
                }
                return;
            }
            let opened = self.opened;
            if let Err(e) = self.handle_packet(now, rest, &p) {
                self.fail(e);
                return;
            }
            if p.kind == Kind::Short {
                // The datagram's last packet.
                if self.opened == opened {
                    self.check_reset(now, datagram);
                }
                return;
            }
            if len == 0 {
                break;
            }
            at += len;
        }
    }

    /// Fuzzing only: `payload` as the frames of an authenticated packet of
    /// `space` (packet number `pn`), so that a fuzz target reaches the frame
    /// handling past the AEAD it cannot forge. A space without keys (not
    /// there yet, or discarded) takes nothing, as `handle` would.
    #[cfg(fuzzing)]
    #[doc(hidden)]
    pub fn fuzz_frames(&mut self, now: Instant, space: SpaceId, pn: u64, payload: &[u8]) {
        let i = sidx(space);
        if self.keys[i].is_none() || matches!(self.state, State::Draining | State::Closed) {
            return;
        }
        if self.spaces[i].is_duplicate(pn) {
            return;
        }
        let kind = match space {
            SpaceId::Initial => Kind::Initial,
            SpaceId::Handshake => Kind::Handshake,
            SpaceId::Data => Kind::Short,
        };
        if let Err(e) = self.handle_payload(now, space, kind, pn, payload) {
            self.fail(e);
        }
    }

    /// The last 16 bytes of `datagram` if it could be a stateless reset
    /// from the peer: long enough, a short header, and a token to compare
    /// with.
    fn sync_remote_token(&mut self) {
        self.remote_token = self.remote_cids.get(&self.remote_seq).and_then(|x| x.1);
    }

    /// Closes the connection if `datagram`, which nothing could be read
    /// from, is a stateless reset: it looks like a short packet and ends in
    /// the reset token of the connection ID we send to (RFC 9000, 10.3.1;
    /// only that ID's, the others are not in use). A reset comes to an
    /// unknown ID, so its tail is as it came: only a packet to one of ours
    /// is decrypted in place, and a reset is not one but by a chance of
    /// 2^-64.
    #[cold]
    fn check_reset(&mut self, now: Instant, datagram: &[u8]) {
        let Some(token) = self.remote_token else {
            return;
        };
        if datagram.len() < packet::MIN_STATELESS_RESET
            || datagram[0] & 0x80 != 0
            || !same_token(&token, &datagram[datagram.len() - 16..])
        {
            return;
        }
        self.events.push_back(Event::Closed(Closed::Reset));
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
            self.remote_cids.insert(0, (self.remote_cid, None));
        }
        match self.remote_cids.get(&seq) {
            Some((c, tok)) => {
                if *c != cid || tok.is_some_and(|x| x != *token) {
                    return Err(violation("a connection ID sequence number reused"));
                }
            }
            None if seq < self.retire_prior_to => {
                // Retired before it arrived.
                if !self.retires_due.contains(&seq) {
                    self.retires_due.push(seq);
                }
            }
            None => {
                if self.remote_cids.values().any(|(c, _)| *c == cid) {
                    return Err(violation("a connection ID issued twice"));
                }
                self.remote_cids.insert(seq, (cid, Some(*token)));
            }
        }
        if retire_prior_to > self.retire_prior_to {
            self.retire_prior_to = retire_prior_to;
            while let Some((&s, _)) = self.remote_cids.first_key_value() {
                if s >= retire_prior_to {
                    break;
                }
                self.remote_cids.remove(&s);
                self.retires_due.push(s);
            }
            if self.remote_seq < retire_prior_to {
                // The frame's own ID is at least retire_prior_to, so one
                // is left.
                if let Some((&s, &(c, _))) = self.remote_cids.first_key_value() {
                    self.remote_seq = s;
                    self.remote_cid = c;
                    self.sync_remote_token();
                }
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
        let Some(&(cid, _)) = self.local_cids.get(&seq) else {
            // Retired already.
            return Ok(());
        };
        if cid == self.rx_dcid {
            return Err(violation("RETIRE_CONNECTION_ID for the ID it came to"));
        }
        self.local_cids.remove(&seq);
        self.new_cids_due.retain(|&s| s != seq);
        if cid == self.local_cid {
            if let Some((_, &(c, _))) = self.local_cids.first_key_value() {
                self.local_cid = c;
            }
        }
        self.events.push_back(Event::CidRetired(cid));
        Ok(())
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
        if cid.len() != self.local_cid.len()
            || cid.is_empty()
            || self.local_cids.values().any(|(c, _)| *c == cid)
        {
            return false;
        }
        let seq = self.next_local_seq;
        self.next_local_seq += 1;
        let token = reset_token(&self.config, &cid);
        self.local_cids.insert(seq, (cid, token));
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
        self.local_cids.values().map(|(c, _)| c)
    }

    fn parse(buf: &[u8], cid_len: usize) -> Option<Parsed> {
        let h = packet::parse(buf, cid_len).ok()?;
        Some(Parsed {
            kind: h.kind,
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
        let space = match p.kind {
            Kind::Initial => SpaceId::Initial,
            Kind::Handshake => SpaceId::Handshake,
            Kind::Short => SpaceId::Data,
            Kind::ZeroRtt if self.side == Initiator::Server => SpaceId::Data,
            Kind::Retry => {
                self.on_retry(buf, p);
                return Ok(());
            }
            Kind::VersionNegotiation => {
                self.on_version_negotiation(buf, p);
                return Ok(());
            }
            _ => return Ok(()),
        };
        let zero = p.kind == Kind::ZeroRtt;
        if p.dcid != self.local_cid
            && !(self.side == Initiator::Server
                && (space == SpaceId::Initial || zero)
                && p.dcid == self.original_dcid)
            && !(p.kind == Kind::Short && self.local_cids.values().any(|(c, _)| *c == p.dcid))
        {
            return Ok(());
        }
        if p.kind != Kind::Short && self.server_scid.is_some_and(|scid| scid != p.scid) {
            // After the server's first Initial with handshake data, a client
            // takes no long packet from another Source Connection ID (RFC
            // 9000, 7.2): a server that set up a second connection for a
            // copy of the ClientHello answers from it, and its ServerHello
            // would bring transport parameters naming the other ID.
            return Ok(());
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
            (z.header.as_ref(), z.packet.as_ref())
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
            (keys.remote.header.as_ref(), keys.remote.packet.as_ref())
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
        let key: &dyn rustls::quic::PacketKey = if p.kind != Kind::Short || phase == self.key_phase
        {
            current
        } else if newer {
            match &self.next_keys {
                Some(next) => {
                    update = true;
                    next.remote.as_ref()
                }
                None => return Ok(()),
            }
        } else {
            match &self.prev_remote {
                Some(prev) => prev.as_ref(),
                None => return Ok(()),
            }
        };
        let Ok(payload) = packet::decrypt(buf, &header, &u, key) else {
            // Not authenticated: dropped without a word (RFC 9000, 12.2),
            // up to the AEAD's integrity limit (RFC 9001, 6.6).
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
        self.opened += 1;
        self.rx_dcid = p.dcid;
        if update {
            self.update_keys(now);
        }
        if p.kind == Kind::Short {
            if phase == self.key_phase && self.phase_first_received.unwrap_or(u64::MAX) > pn {
                self.phase_first_received = Some(pn);
            }
            // The client has its 1-RTT keys: no more 0-RTT (RFC 9001,
            // 4.9.3).
            self.zero_rtt = None;
        }
        if self.spaces[i].is_duplicate(pn) {
            return Ok(());
        }
        // The client sends to the Source Connection ID of the server's
        // Initials, and holds on to it from the first one that brings
        // handshake data: msquic's server ACKs a ClientHello it cannot read
        // yet from the client's own Destination Connection ID, then sends
        // its ServerHello, and transport parameters, from another ID.
        let pick_scid = self.side == Initiator::Client
            && space == SpaceId::Initial
            && self.server_scid.is_none();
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
        self.idle_deadline = now + self.idle_timeout();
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
        if pick_scid && self.hs.crypto_received(SpaceId::Initial) > 0 {
            self.server_scid = Some(p.scid);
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
        if !self.discarded[i] {
            self.spaces[i].on_received(now, pn, eliciting, &self.config.ack);
            if let Some(cp) = self.rx_ecn {
                self.spaces[i].on_ecn(cp, eliciting);
            }
        }
        Ok(())
    }

    fn handle_frame(
        &mut self,
        now: Instant,
        space: SpaceId,
        f: Frame<'_>,
    ) -> Result<(), TransportError> {
        let t = f.ty();
        let f_len = f.len() as u64;
        match f {
            Frame::Padding(_) | Frame::Ping => {}
            // The space went with this very packet: a frame before this one
            // confirmed the handshake.
            Frame::Ack(_) if self.discarded[sidx(space)] => {}
            Frame::Ack(ack) => {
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
                if acked.packets.is_empty() {
                    return Ok(());
                }
                if acked.largest_increased {
                    let marked = acked.packets.iter().filter(|p| p.ecn).count() as u64;
                    if self.ecn.on_ack(sidx(space), marked, ack.ecn) {
                        // A CE mark: a congestion event as of the newest
                        // packet acknowledged (RFC 9002, 7.1 and B.7).
                        if let Some(p) = acked.packets.last() {
                            self.ce_events += 1;
                            self.stats.congestion_events += 1;
                            self.cc.on_congestion(now, p.time);
                        }
                    }
                }
                if let Some(sample) = acked.rtt_sample {
                    // The peer's ack delay counts in the application space
                    // only (RFC 9002, 5.3).
                    let delay = if space == SpaceId::Data {
                        let exp = self
                            .peer_params
                            .as_ref()
                            .map_or(3, |p| p.ack_delay_exponent);
                        Duration::from_micros(ack.delay.checked_shl(exp as u32).unwrap_or(u64::MAX))
                    } else {
                        Duration::ZERO
                    };
                    let max = self.peer_max_ack_delay();
                    self.rtt.update(now, sample, delay, max, self.confirmed);
                }
                // The window grows only while the sender is using it (RFC
                // 9002, 7.8).
                let limited = self.app_limited;
                for p in acked.packets {
                    if p.in_flight {
                        self.in_flight = self.in_flight.saturating_sub(u64::from(p.size));
                        self.cc
                            .on_ack(now, p.time, u64::from(p.size), limited, &self.rtt);
                    }
                    if let Some(mut records) = self.retx.remove(&p.token) {
                        for r in records.drain(..) {
                            self.on_acked(r);
                        }
                        self.recycle(records);
                    }
                }
                // A client's PTO backoff survives an Initial ACK until it
                // knows the server validated its address (RFC 9002, 6.2.1).
                if !(self.side == Initiator::Client && space == SpaceId::Initial) {
                    self.pto_count = 0;
                }
                self.detect_lost(now, space);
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
                let grew = recv.on_data(s.offset, s.data, s.fin)?;
                self.flow.on_received(grew)?;
                if recv.stopped {
                    // Nobody reads it: thrown away, the window kept open.
                    let n = recv.read(|_| {});
                    self.flow.on_consumed(n as u64);
                    self.maybe_drop_stream(id);
                } else {
                    self.readable(id);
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
                let first = recv.reset.is_none();
                let grew = recv.on_reset(error, final_size)?;
                self.flow.on_received(grew)?;
                self.readable(id);
                if first {
                    self.events.push_back(Event::StreamReset(id, error));
                }
                self.maybe_drop_stream(id);
            }
            Frame::StopSending { id, error } => {
                let id = StreamId(id);
                if !self.send_stream_frame(id, t)? {
                    return Ok(());
                }
                if let Some(send) = self.streams.get_mut(&id).and_then(|s| s.send.as_mut()) {
                    let first = send.stop_requested.is_none();
                    send.stop_requested = Some(error);
                    if send.reset.is_none() {
                        send.reset = Some(error);
                        self.buffered -= send.buf.unacked();
                        self.resets_due.push((id, error, send.buf.next_offset()));
                        self.resets_unacked.push(id);
                    }
                    if first {
                        self.events.push_back(Event::StreamStopped(id, error));
                    }
                }
                self.maybe_drop_stream(id);
            }
            Frame::MaxData(max) => {
                // Only a raise wakes anyone: the same MAX_DATA again would
                // otherwise cost a pass over every stream.
                if self.flow.on_max_data(max) {
                    self.wake_writers();
                }
            }
            Frame::MaxStreamData { id, max } => {
                let id = StreamId(id);
                if !self.send_stream_frame(id, t)? {
                    return Ok(());
                }
                if let Some(send) = self.streams.get_mut(&id).and_then(|s| s.send.as_mut()) {
                    if send.on_max_data(max) {
                        self.queue_send(id);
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
                if limits.local_max > was {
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
                    if self.off_path_responses.len() < MAX_OFF_PATH_RESPONSES {
                        self.off_path_responses.push((from, data, self.rx_len));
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
            Frame::PathResponse(data) => {
                if self.challenge.is_some_and(|c| c.data == data) {
                    self.challenge = None;
                    self.validated = true;
                    self.prev_path = None;
                }
            }
            Frame::ConnectionClose(c) => {
                self.events.push_back(Event::Closed(Closed::Peer {
                    code: c.error,
                    app: c.frame_type.is_none(),
                    reason: c.reason.to_vec(),
                }));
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
            Frame::Datagram(data) => {
                let max = self.config.datagram_frame_size;
                // The size counts the whole frame (RFC 9221, 3).
                if !max.is_some_and(|m| f_len <= m) {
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
                return Err(TransportError::new(
                    code::PROTOCOL_VIOLATION,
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
                if let Some(send) = self.streams.get_mut(&id).and_then(|s| s.send.as_mut()) {
                    let before = send.buf.unacked();
                    send.buf.on_acked(range);
                    if send.reset.is_none() {
                        self.buffered -= before - send.buf.unacked();
                    }
                    if fin {
                        send.fin_acked = true;
                    }
                    if send.reset.is_none() && send.is_done() {
                        // Whoever waits for the acknowledgement of it all.
                        self.writable(id);
                    }
                }
                if self.room_wanted && self.buffered < self.config.send_buffer {
                    self.room_wanted = false;
                    self.events.push_back(Event::WriteRoom);
                }
                self.maybe_drop_stream(id);
            }
            Retx::ResetStream(id, ..) => {
                if let Some(at) = self.resets_unacked.iter().position(|&x| x == id) {
                    self.resets_unacked.swap_remove(at);
                    self.writable(id);
                }
            }
            Retx::NewToken(token) => self.new_tokens.retain(|t| *t != token),
            Retx::HandshakeDone
            | Retx::MaxData
            | Retx::MaxStreams(_)
            | Retx::MaxStreamData(_)
            | Retx::StopSending(..) => {}
            Retx::MtuProbe(size) => self.mtu.on_probe_acked(size),
            Retx::NewCid(_) | Retx::RetireCid(_) => {}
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
                        send.buf.on_lost(range.clone());
                        // A FIN alone goes again by itself; one with data
                        // rides on the data resent.
                        if fin && range.is_empty() && !send.fin_acked {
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
                if let Some(r) = self.streams.get_mut(&id).and_then(|s| s.recv.as_mut()) {
                    if !r.is_finished() && r.reset.is_none() && !r.max_data_due {
                        r.max_data_due = true;
                        self.windows_due.push(id);
                    }
                }
            }
            Retx::ResetStream(id, error, size) => {
                if self.resets_unacked.contains(&id) {
                    self.resets_due.push((id, error, size));
                }
            }
            Retx::MtuProbe(size) => self.mtu.on_probe_lost(size),
            Retx::NewCid(seq) => {
                if self.local_cids.contains_key(&seq) {
                    self.new_cids_due.push(seq);
                }
            }
            Retx::RetireCid(seq) => self.retires_due.push(seq),
            Retx::StopSending(id, error) => {
                let open = self
                    .streams
                    .get(&id)
                    .and_then(|s| s.recv.as_ref())
                    .is_some_and(|r| !r.is_finished() && r.reset.is_none());
                if open {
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
        let lost = self.spaces[sidx(space)].detect_lost(now, self.rtt.loss_delay());
        if lost.is_empty() {
            return;
        }
        let mut newest = None;
        // Runs of consecutive lost ack-eliciting packets, for persistent
        // congestion: (first sent, last sent, last pn).
        let mut run: Option<(Instant, Instant, u64)> = None;
        let mut persistent = false;
        let max_ack_delay = self.peer_max_ack_delay();
        for p in &lost {
            let mut records = self.retx.remove(&p.token).unwrap_or_default();
            // A lost MTU probe says the path is narrower, not congested
            // (RFC 9000, 14.4).
            let probe = records.iter().any(|r| matches!(r, Retx::MtuProbe(_)));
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
            }
            if p.ack_eliciting {
                run = match run {
                    Some((first, _, pn)) if pn + 1 == p.pn => Some((first, p.time, p.pn)),
                    _ => Some((p.time, p.time, p.pn)),
                };
                if let Some((first, last, _)) = run {
                    persistent |=
                        recovery::persistent_congestion(&self.rtt, max_ack_delay, first, last);
                }
            }
        }
        if let Some(sent) = newest {
            self.stats.congestion_events += 1;
            self.cc.on_congestion(now, sent);
            if persistent {
                self.cc.on_persistent_congestion();
            }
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
        if !self.validated && 3 * self.bytes_in <= self.bytes_out {
            return None;
        }
        let mut best: Option<(Instant, SpaceId)> = None;
        for s in SPACES {
            let i = sidx(s);
            if self.keys[i].is_none() {
                continue;
            }
            let Some(last) = self.spaces[i].last_eliciting() else {
                continue;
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

    /// A PTO fired in `space`: up to two ack-eliciting probes, carrying the
    /// data of the oldest packets in flight again when there is no new
    /// data (RFC 9002, 6.2.4).
    fn on_pto(&mut self, space: SpaceId) {
        self.pto_count += 1;
        // Probes and what follows go unmarked until a marked packet is
        // answered: a path that drops marks must not hold the handshake.
        self.ecn.on_pto();
        let i = sidx(space);
        self.probes[i] = 2;
        if space == SpaceId::Handshake && self.keys[2].is_some() {
            // A client waiting for HANDSHAKE_DONE: its probes are Handshake
            // packets the server, done with those keys, no longer reads,
            // and its 1-RTT ACKs went out alone, never to go again. One
            // rides along, or the server, hearing nothing, backs its PTO
            // off to the idle timeout while the client still answers.
            self.spaces[2].ack_again();
        }
        let tokens: Vec<u32> = self.spaces[i]
            .sent()
            .filter(|p| p.ack_eliciting)
            .map(|p| p.token)
            .collect();
        // The data of the two oldest packets that still carry some goes
        // again, taken out of them (RFC 9002, 6.2.4): left in, the same
        // packets would be picked at every PTO, and what came after them,
        // a response say, never.
        let mut taken = 0;
        for token in tokens {
            if taken == 2 {
                break;
            }
            let Some(records) = self.retx.get_mut(&token) else {
                continue;
            };
            // Not a token: the peer would have it twice if the packet was
            // only late. It goes again once lost. Nor an MTU probe.
            let stays = |r: &Retx| matches!(r, Retx::MtuProbe(_) | Retx::NewToken(_));
            if records.iter().all(stays) {
                continue;
            }
            let mut again = self.retx_spare.pop().unwrap_or_default();
            again.extend(records.iter().filter(|r| !stays(r)).cloned());
            records.retain(stays);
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

    fn handshake_progress(&mut self, _now: Instant) -> Result<(), TransportError> {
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
                TlsEvent::HandshakeKeys(keys) => self.keys[1] = Some(keys),
                TlsEvent::OneRttKeys { keys, mut next } => {
                    self.aead_limits = (
                        keys.local.packet.confidentiality_limit(),
                        keys.remote.packet.integrity_limit(),
                    );
                    self.keys[2] = Some(keys);
                    self.next_keys = Some(next.next_packet_keys());
                    self.next_secrets = Some(next);
                    if !server {
                        if let Some(params) = self.hs.peer_params() {
                            self.apply_peer_params(params?)?;
                        }
                        self.end_0rtt()?;
                    }
                }
                TlsEvent::Complete => {
                    self.state = State::Established;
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
            {
                return Err(TransportError::new(
                    code::PROTOCOL_VIOLATION,
                    0,
                    "limits shrank under accepted 0-RTT data",
                ));
            }
            return Ok(());
        }
        // Refused: the 0-RTT packets will never be acknowledged, and
        // nothing in them is sent again.
        for sent in self.spaces[2].discard() {
            if sent.in_flight {
                self.in_flight = self.in_flight.saturating_sub(u64::from(sent.size));
            }
            self.retx.remove(&sent.token);
        }
        self.streams.clear();
        self.send_queue.clear();
        self.windows_due.clear();
        self.resets_unacked.clear();
        self.buffered = 0;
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
        if !self.remote_cid.is_empty() {
            let token = match self.side {
                Initiator::Client => p.stateless_reset_token,
                Initiator::Server => None,
            };
            self.remote_cids.insert(0, (self.remote_cid, token));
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
    pub fn initiate_key_update(&mut self, now: Instant) -> bool {
        if !self.may_update_keys() {
            return false;
        }
        self.update_keys(now);
        self.own_key_updates += 1;
        true
    }

    /// A client sending early data: Data space packets go out as 0-RTT.
    fn sends_0rtt(&self) -> bool {
        self.side == Initiator::Client && self.zero_rtt.is_some() && self.keys[2].is_none()
    }

    fn may_update_keys(&self) -> bool {
        self.confirmed && self.phase_acked && self.next_keys.is_some()
    }

    /// Packets one 1-RTT key protects before we update it.
    fn key_update_threshold(&self) -> u64 {
        let limit = self.aead_limits.0;
        self.config
            .key_update_after
            .unwrap_or(limit - limit / 8)
            .min(limit)
    }

    /// Moves to the next key phase (RFC 9001, 6), ours or the peer's: both
    /// directions take the next keys, the peer's old key stays for three
    /// PTOs for packets reordered across the update.
    fn update_keys(&mut self, now: Instant) {
        let keep_old = now + self.drain_time();
        let (Some(next), Some(keys), Some(secrets)) = (
            self.next_keys.take(),
            self.keys[2].as_mut(),
            self.next_secrets.as_mut(),
        ) else {
            return;
        };
        let old = std::mem::replace(&mut keys.remote.packet, next.remote);
        keys.local.packet = next.local;
        self.prev_remote = Some(old);
        self.prev_remote_until = Some(keep_old);
        self.key_phase = !self.key_phase;
        self.key_updates += 1;
        self.next_keys = Some(secrets.next_packet_keys());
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

    /// The smaller of the two sides' idle timeouts, at least three PTOs so
    /// that a slow path does not look idle (RFC 9000, 10.1).
    fn idle_timeout(&self) -> Duration {
        let peer = self.peer_params.as_ref().map_or(0, |p| p.max_idle_timeout);
        let ours = self.config.idle_timeout;
        let agreed = if peer == 0 {
            ours
        } else {
            ours.min(Duration::from_millis(peer))
        };
        agreed.max((self.rtt.pto_base() + self.peer_max_ack_delay()) * 3)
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
        self.open_remote(id, t)?;
        Ok(self.streams.contains_key(&id))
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

    fn open_remote(&mut self, id: StreamId, t: u64) -> Result<(), TransportError> {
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
        Ok(())
    }

    /// Wakes the writers that a raised MAX_DATA lets go on. One held back by
    /// its stream's own limit waits for that: woken, it could only wait
    /// again, and would take the peer to read a stream that it does not.
    fn wake_writers(&mut self) {
        let writes = |s: &Send| !s.fin && s.reset.is_none() && s.credit() > 0;
        let ids: Vec<_> = self
            .streams
            .iter()
            .filter(|(_, s)| s.send.as_ref().is_some_and(writes))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.writable(id);
        }
    }

    fn maybe_drop_stream(&mut self, id: StreamId) {
        let done = self.streams.get(&id).is_some_and(|s| {
            !s.send.as_ref().is_some_and(|x| !x.is_done())
                && !s.recv.as_ref().is_some_and(|r| !r.is_done())
        });
        if done {
            let gone = self.streams.remove(&id);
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
    }

    // ------------------------------------------------------------ streams

    /// Opens a stream of ours, if the peer's limit allows.
    pub fn open(&mut self, dir: Dir) -> Option<StreamId> {
        let early = self.side == Initiator::Client && self.zero_rtt.is_some();
        if self.state != State::Established && !early {
            return None;
        }
        let peer = self.peer_params.as_ref().or(self.remembered.as_deref())?;
        let (index, send_max) = match dir {
            Dir::Bi => (
                self.bidi.open_local()?,
                peer.initial_max_stream_data_bidi_remote,
            ),
            Dir::Uni => (self.uni.open_local()?, peer.initial_max_stream_data_uni),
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
        self.accept_queue.pop_front()
    }

    fn send_half(&mut self, id: StreamId) -> Option<&mut Send> {
        self.streams.get_mut(&id)?.send.as_mut()
    }

    /// Queues `data` on a stream. Flow control is the caller's to respect
    /// ([`Connection::send_credit`]); what is queued past it waits.
    pub fn write(&mut self, id: StreamId, data: Bytes) -> bool {
        match self.send_half(id) {
            Some(s) if !s.fin && s.reset.is_none() => {
                let n = data.len() as u64;
                s.buf.push(data);
                self.buffered += n;
                self.queue_send(id);
                true
            }
            _ => false,
        }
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
        let recv = self.streams.get_mut(&id)?.recv.as_mut()?;
        let due = recv.max_data_due;
        let mut out = bytes::BytesMut::new();
        let n = recv.read(|b| out.extend_from_slice(b));
        if n == 0 {
            return None;
        }
        if recv.max_data_due && !due {
            self.windows_due.push(id);
        }
        self.flow.on_consumed(n as u64);
        self.maybe_drop_stream(id);
        Some(out.freeze())
    }

    /// The error code the peer reset a stream with (RESET_STREAM).
    pub fn recv_reset(&self, id: StreamId) -> Option<u64> {
        self.streams.get(&id)?.recv.as_ref()?.reset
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
            .is_some_and(|s| !s.is_done())
            && !self.resets_unacked.contains(&id)
    }

    /// Every stream this side finished or reset is over: its bytes and
    /// FIN, or its RESET_STREAM, acknowledged. Streams still being
    /// written do not count.
    pub fn flushed(&self) -> bool {
        self.resets_unacked.is_empty()
            && self
                .streams
                .values()
                .filter_map(|s| s.send.as_ref())
                .all(|s| !s.fin || s.is_done())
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

    pub fn finish(&mut self, id: StreamId) -> bool {
        match self.send_half(id) {
            Some(s) if s.reset.is_none() => {
                s.fin = true;
                self.queue_send(id);
                true
            }
            _ => false,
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
    pub fn close(&mut self, now: Instant, code: u64, reason: &str) {
        if matches!(self.state, State::Closing | State::Draining | State::Closed) {
            return;
        }
        self.close = Some((true, TransportError::new(code, 0, reason)));
        self.state = State::Closing;
        self.drain_deadline = Some(now + self.drain_time());
        self.events.push_back(Event::Closed(Closed::Local {
            code,
            app: true,
            reason: reason.into(),
        }));
    }

    fn fail(&mut self, e: TransportError) {
        if matches!(self.state, State::Closing | State::Draining | State::Closed) {
            return;
        }
        self.events.push_back(Event::Closed(Closed::Local {
            code: e.code,
            app: false,
            reason: e.reason.clone(),
        }));
        self.close = Some((false, e));
        self.state = State::Closing;
    }

    // ------------------------------------------------------------ timers

    /// When [`Connection::on_timeout`] must be called next.
    pub fn next_timeout(&self) -> Option<Instant> {
        match self.state {
            State::Closed => None,
            State::Draining | State::Closing => self.drain_deadline,
            _ => {
                let mut t = self.idle_deadline;
                if let Some(a) = self.spaces[2].ack_deadline() {
                    t = t.min(a);
                }
                if let Some((l, _, _)) = self.loss_timer() {
                    t = t.min(l);
                }
                if let Some(p) = self.paced_until {
                    t = t.min(p);
                }
                if let Some(c) = &self.challenge {
                    t = t.min(c.next_send).min(c.deadline);
                }
                if let Some(k) = self.keep_alive_at {
                    t = t.min(k);
                }
                Some(t)
            }
        }
    }

    pub fn on_timeout(&mut self, now: Instant) {
        match self.state {
            State::Closed => {}
            State::Draining | State::Closing => {
                if self.drain_deadline.is_some_and(|d| now >= d) {
                    self.state = State::Closed;
                }
            }
            _ => {
                if now >= self.idle_deadline {
                    self.state = State::Closed;
                    self.events.push_back(Event::Closed(Closed::Idle));
                    return;
                }
                if self.challenge.is_some_and(|c| now >= c.deadline) {
                    self.on_path_failed();
                    if self.state == State::Closed {
                        return;
                    }
                }
                if self.keep_alive_at.is_some_and(|k| now >= k) {
                    // A probe of one: a PING if nothing else goes.
                    self.keep_alive_at = None;
                    self.probes[2] = self.probes[2].max(1);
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
        let t = self.next_transmit(now, out)?;
        self.stats.sent_datagrams += 1;
        self.stats.sent_bytes += t.len as u64;
        Some(t)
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
    /// PATH_RESPONSE on the path. All are padded to 1,200 bytes so that
    /// they also check the path carries that much (RFC 9000, 8.2.1 and
    /// 8.2.2), as far as the anti-amplification limit allows. A peer that
    /// gets its response in a smaller datagram may keep the path
    /// unvalidated: quiche challenges again, and sends only what the
    /// anti-amplification limit lets it, until the connection idles out.
    #[cold]
    fn poll_path(&mut self, now: Instant, out: &mut [u8]) -> Option<Transmit> {
        if self.state != State::Established || self.keys[2].is_none() {
            return None;
        }
        if let Some((to, data, len)) = self.off_path_responses.pop() {
            let size = MIN_INITIAL.min(3 * len).min(out.len());
            let frames = PathFrames {
                response: Some(data),
                off_path: true,
                ..PathFrames::default()
            };
            return self.build_path(now, &mut out[..size], frames, Some(to));
        }
        let mut size = MIN_INITIAL.min(out.len());
        if !self.validated {
            let allowed = (3 * self.bytes_in).saturating_sub(self.bytes_out);
            size = size.min(allowed as usize);
        }
        let Some(c) = self.challenge.filter(|c| now >= c.next_send) else {
            // The peer's challenge alone. Its answer elicits an ACK and
            // counts against the congestion window like any other packet
            // (RFC 9002, 7): with the window full it waits, the newest few
            // of them, for the window to open or for the next probe. A
            // peer that acknowledges nothing and keeps asking would
            // otherwise get a full-size datagram for each small packet,
            // and have every one of them tracked until it acknowledges.
            let probing = self.probes.iter().any(|p| *p > 0);
            if self.in_flight >= self.cc.window() && !probing {
                return None;
            }
            let frames = PathFrames {
                response: Some(*self.path_response.front()?),
                ..PathFrames::default()
            };
            let t = self.build_path(now, &mut out[..size], frames, self.remote)?;
            self.path_response.pop_front();
            self.bytes_out += t.len as u64;
            self.last_sent = now;
            return Some(t);
        };
        let frames = PathFrames {
            challenge: Some(c.data),
            response: self.path_response.pop_front(),
            off_path: false,
        };
        let t = self.build_path(now, &mut out[..size], frames, self.remote)?;
        let again = now + self.pto();
        if let Some(c) = &mut self.challenge {
            c.next_send = again;
        }
        self.bytes_out += t.len as u64;
        self.last_sent = now;
        Some(t)
    }

    fn build_path(
        &mut self,
        now: Instant,
        out: &mut [u8],
        frames: PathFrames,
        to: Option<SocketAddr>,
    ) -> Option<Transmit> {
        if out.len() < 64 {
            return None;
        }
        self.path_only = Some(frames);
        let min = out.len();
        let built = self.build_packet(now, SpaceId::Data, out, min);
        self.path_only = None;
        let (len, _) = built?;
        Some(Transmit { len, ecn: None, to })
    }

    fn transmit(&mut self, now: Instant, out: &mut [u8]) -> Option<usize> {
        match self.state {
            State::Draining | State::Closed => return None,
            State::Closing => return self.send_close(now, out),
            _ => {}
        }
        if let Some(n) = self.poll_mtu_probe(now, out) {
            self.bytes_out += n as u64;
            self.last_sent = now;
            return Some(n);
        }
        let mut room = out.len().min(self.mtu.current());
        if !self.validated {
            let allowed = (3 * self.bytes_in).saturating_sub(self.bytes_out);
            room = room.min(allowed as usize);
        }
        if room < 64 {
            return None;
        }
        // Congestion control: with the window full, only ACKs and probes go
        // out (RFC 9002, 7).
        let probing = self.probes.iter().any(|p| *p > 0);
        self.ack_only = self.in_flight >= self.cc.window() && !probing;
        self.paced_until = None;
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
            self.note_limited(now);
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
                let pad = has_initial || space == SpaceId::Initial;
                let pad = pad
                    && (self.side == Initiator::Client
                        || initial_eliciting
                        || space == SpaceId::Initial);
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
        self.bytes_out += len as u64;
        self.last_sent = now;
        Some(len)
    }

    /// A path MTU probe, when one is due and the window and the pacer
    /// leave room for it: a PING padded to the size tried, alone in its
    /// datagram.
    fn poll_mtu_probe(&mut self, now: Instant, out: &mut [u8]) -> Option<usize> {
        if self.state != State::Established || !self.confirmed {
            return None;
        }
        let size = self.mtu.next_probe()?;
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
        if blocked {
            self.app_limited = false;
        } else if !more {
            self.app_limited = true;
        }
        if paced && !more {
            self.paced_until = None;
        }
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
        if self.probes[i] > 0 {
            return true;
        }
        if self.hs_send_pending(space) {
            return true;
        }
        if space != SpaceId::Data {
            return false;
        }
        self.handshake_done_due
            || !self.new_tokens_due.is_empty()
            || !self.path_response.is_empty()
            || (!self.datagrams_out.is_empty() && self.keys[2].is_some())
            || self.flow.max_data_due
            || self.bidi.max_streams_due
            || self.uni.max_streams_due
            || !self.resets_due.is_empty()
            || !self.stops_due.is_empty()
            || !self.windows_due.is_empty()
            || self.send_queue.iter().any(|id| {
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
        match self.send_half(id) {
            Some(s) if s.reset.is_none() => {
                s.reset = Some(error);
                let size = s.buf.next_offset();
                let unacked = s.buf.unacked();
                self.buffered -= unacked;
                self.resets_due.push((id, error, size));
                self.resets_unacked.push(id);
                self.maybe_drop_stream(id);
                true
            }
            _ => false,
        }
    }

    /// Asks the peer to stop sending on a stream (STOP_SENDING).
    /// What came and was not read is thrown away, and so is what comes
    /// after: the half is done once its final size is known.
    pub fn stop(&mut self, id: StreamId, error: u64) -> bool {
        let Some(recv) = self.streams.get_mut(&id).and_then(|s| s.recv.as_mut()) else {
            return false;
        };
        if !recv.stopped && !recv.is_done() {
            recv.stopped = true;
            let n = recv.read(|_| {});
            self.flow.on_consumed(n as u64);
            self.stops_due.push((id, error));
        }
        self.maybe_drop_stream(id);
        true
    }

    fn send_close(&mut self, now: Instant, out: &mut [u8]) -> Option<usize> {
        if self.close_sent {
            return None;
        }
        if self.drain_deadline.is_none() {
            self.drain_deadline = Some(now + self.drain_time());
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
                self.initiate_key_update(now);
            }
            if self.phase_sent >= self.aead_limits.0 {
                // No update possible and the key is used up (RFC 9001, 6.6).
                self.fail(TransportError::new(
                    code::AEAD_LIMIT_REACHED,
                    0,
                    "confidentiality limit reached without a key update",
                ));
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
            let (app, e) = self.close.clone()?;
            // An application close before 1-RTT keys goes out as the
            // transport error APPLICATION_ERROR (RFC 9000, 10.2.3).
            let c = if app && space == SpaceId::Data {
                Close {
                    error: e.code,
                    frame_type: None,
                    reason: e.reason.as_bytes(),
                }
            } else if app {
                Close {
                    error: code::APPLICATION_ERROR,
                    frame_type: Some(0),
                    reason: b"",
                }
            } else {
                Close {
                    error: e.code,
                    frame_type: Some(e.frame_type),
                    reason: e.reason.as_bytes(),
                }
            };
            let mut f = Frame::ConnectionClose(c);
            if f.len() > end - w {
                f = Frame::ConnectionClose(Close { reason: b"", ..c });
            }
            w += f.encode(&mut out[w..end])?;
        } else if let Some(pf) = self.path_only {
            for f in [
                pf.challenge.map(Frame::PathChallenge),
                pf.response.map(Frame::PathResponse),
            ]
            .into_iter()
            .flatten()
            {
                w += f.encode(&mut out[w..end])?;
                eliciting = true;
            }
        } else {
            // ACK first, when something new came since the last.
            if self.spaces[i].ack_wanted(now) {
                let (ranges, delay) = self.spaces[i].ack_frame(now);
                let ranges: Vec<_> = ranges.collect();
                let delay = if space == SpaceId::Data {
                    (delay.as_micros() as u64) >> ACK_DELAY_EXPONENT
                } else {
                    0
                };
                let ecn = self.spaces[i].ecn_counts();
                if let Some((n, _)) = frame::write_ack(&mut out[w..end], &ranges, delay, ecn) {
                    w += n;
                    ack_sent = true;
                }
            }
            if space == SpaceId::Data && !self.ack_only {
                w = self.write_control(&mut out[..end], w, &mut records, &mut eliciting);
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
                if self.ack_only || avail < 16 || !self.hs.has_crypto(space) {
                    break;
                }
                let send = self.hs.crypto_send(space);
                let Some((offset, data)) = send.and_then(|s| s.next_piece(avail - 11)) else {
                    break;
                };
                let f = Frame::Crypto {
                    offset,
                    data: &data,
                };
                w += f.encode(&mut out[w..end]).expect("sized above");
                records.push(Retx::Crypto(space, offset..offset + data.len() as u64));
                eliciting = true;
            }
            if space == SpaceId::Data && !self.ack_only && !zero {
                w = self.write_datagrams(&mut out[..end], w, &mut eliciting);
            }
            if space == SpaceId::Data && !self.ack_only {
                w = self.write_streams(&mut out[..end], w, &mut records, &mut eliciting);
            }
            // A probe must elicit an ACK: PING when nothing else does.
            if (self.probes[i] > 0 || self.probe_only) && !eliciting && end > w {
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
        // Header protection samples 16 bytes from 4 bytes after the start
        // of the packet number; pad short payloads, and up to `min_len`.
        let min_payload = 4usize.saturating_sub(pn_len);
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
        #[cfg(test)]
        if self.reserved_out > 0 {
            self.reserved_out -= 1;
            // Reserved in long headers (0x0c) and short ones (0x18) alike.
            out[0] |= 0x08;
        }
        let total = w + tag;
        let keys = if zero {
            self.zero_rtt.as_ref()?
        } else {
            &self.keys[i].as_ref()?.local
        };
        packet::seal(&mut out[..total], pn_offset, pn, keys).ok()?;
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1);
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
            self.in_flight += total as u64;
            self.pacer.on_sent(total as u64);
        }
        if eliciting {
            self.probes[i] = self.probes[i].saturating_sub(1);
            if kind == Kind::Short {
                self.keep_alive_at = self.config.keep_alive.map(|k| now + k);
            }
        }
        if ack_sent {
            self.spaces[i].on_ack_sent();
        }
        Some((total, eliciting))
    }

    /// HANDSHAKE_DONE, PATH_RESPONSE, flow control and stream control
    /// frames, as many as fit.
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
        while let Some(&d) = self.path_response.front() {
            if !put(&mut w, Frame::PathResponse(d)) {
                break;
            }
            self.path_response.pop_front();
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
        }
        while let Some(&(id, error, final_size)) = self.resets_due.last() {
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
            records.push(Retx::ResetStream(id, error, final_size));
        }
        while let Some(&(id, error)) = self.stops_due.last() {
            if !put(&mut w, Frame::StopSending { id: id.0, error }) {
                break;
            }
            self.stops_due.pop();
            records.push(Retx::StopSending(id, error));
        }
        if !(self.new_cids_due.is_empty() && self.retires_due.is_empty()) && self.keys[2].is_some()
        {
            while let Some(&seq) = self.new_cids_due.last() {
                let Some((cid, token)) = self.local_cids.get(&seq) else {
                    self.new_cids_due.pop();
                    continue;
                };
                let f = Frame::NewConnectionId {
                    seq,
                    retire_prior_to: 0,
                    cid,
                    reset_token: token,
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

    /// STREAM frames, stream by stream, as much as fits and flow control
    /// allows.
    /// DATAGRAM frames, oldest first, as many as fit: ack-eliciting and in
    /// flight, but with nothing to send again.
    fn write_datagrams(&mut self, out: &mut [u8], mut w: usize, eliciting: &mut bool) -> usize {
        while let Some(d) = self.datagrams_out.front() {
            let Some(n) = Frame::Datagram(d).encode(&mut out[w..]) else {
                break;
            };
            w += n;
            *eliciting = true;
            self.datagrams_out_bytes -= queued_size(d);
            self.datagrams_out.pop_front();
        }
        w
    }

    /// Queues a stream that may have something to send now.
    fn queue_send(&mut self, id: StreamId) {
        if let Some(s) = self.streams.get_mut(&id).and_then(|s| s.send.as_mut()) {
            if !s.queued && s.reset.is_none() {
                s.queued = true;
                self.send_queue.push_back(s.priority, id);
            }
        }
    }

    /// Sets a stream's priority: of the streams with something to send,
    /// those with the highest go first, and those of one priority take
    /// turns, a packet each. False without a sending half.
    pub fn set_priority(&mut self, id: StreamId, priority: i32) -> bool {
        let Some(s) = self.streams.get_mut(&id).and_then(|s| s.send.as_mut()) else {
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
    fn write_streams(
        &mut self,
        out: &mut [u8],
        mut w: usize,
        records: &mut Vec<Retx>,
        eliciting: &mut bool,
    ) -> usize {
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
                    Turn::Over => {
                        if let Some(s) = self.streams.get_mut(&id).and_then(|s| s.send.as_mut()) {
                            s.queued = false;
                        }
                    }
                    Turn::Waiting => self.send_queue.push_back(priority, id),
                    Turn::Full if w == before => {
                        self.send_queue.push_front(priority, id);
                        return w;
                    }
                    Turn::Full => {
                        self.send_queue.push_back(priority, id);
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
        loop {
            let avail = out.len() - *w;
            // Type, ID, offset and length at their largest, plus a byte.
            let worst = 1 + 8 + 8 + 2;
            let credit = self.flow.credit();
            let Some(send) = self.streams.get_mut(&id).and_then(|s| s.send.as_mut()) else {
                return Turn::Over;
            };
            if send.reset.is_some() {
                return Turn::Over;
            }
            if avail <= worst {
                return Turn::Full;
            }
            let was_next = send.buf.next_offset();
            let limit = send.max_data.min(was_next + credit);
            let max = (avail - worst) as u64;
            match send.buf.next_range(max, limit) {
                Some(range) => {
                    let len = (range.end - range.start) as usize;
                    if range.start >= was_next {
                        self.flow.sent += len as u64;
                    }
                    let fin = send.fin && range.end == send.buf.end();
                    let h = frame::write_stream_header(
                        &mut out[*w..],
                        id.0,
                        range.start,
                        len,
                        true,
                        fin,
                    )
                    .expect("room checked");
                    *w += h;
                    for piece in send.buf.slices(range.clone()) {
                        out[*w..*w + piece.len()].copy_from_slice(piece);
                        *w += piece.len();
                    }
                    if fin {
                        send.fin_sent = true;
                    }
                    records.push(Retx::Stream { id, range, fin });
                    *eliciting = true;
                }
                None => {
                    if send.fin && !send.fin_sent && !send.buf.has_new() {
                        let at = send.buf.end();
                        let h = frame::write_stream_header(&mut out[*w..], id.0, at, 0, true, true)
                            .expect("room checked");
                        *w += h;
                        send.fin_sent = true;
                        records.push(Retx::Stream {
                            id,
                            range: at..at,
                            fin: true,
                        });
                        *eliciting = true;
                    }
                    // New data the connection's limit holds back: the
                    // stream waits its turn for MAX_DATA. One its own
                    // limit holds back comes back with MAX_STREAM_DATA.
                    let held = send.buf.has_new() && send.buf.next_offset() < send.max_data;
                    return if held && credit == 0 {
                        Turn::Waiting
                    } else {
                        Turn::Over
                    };
                }
            }
        }
    }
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
mod tests {
    use super::*;
    use crate::native::tls::tests::configs;

    mod attacks;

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

        let classical = || Arc::new(rustls::crypto::ring::default_provider());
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
        p.client.rtt.smoothed = Duration::ZERO;
        let id = p.client.open(Dir::Uni).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"one packet")));
        p.run(|_, _| {});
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
        packet::seal(&mut ack, pn_offset, 0, &keys.local).unwrap();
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
        assert!(!p.client.initiate_key_update(p.now), "before confirmation");
        p.run(|_, _| {});
        let id = p.client.open(Dir::Bi).unwrap();
        p.client.write(id, Bytes::from(vec![1; 5000]));
        p.run(|_, _| {});
        assert!(p.client.initiate_key_update(p.now));
        assert!(!p.client.initiate_key_update(p.now), "nothing acked yet");
        p.client.write(id, Bytes::from(vec![2; 5000]));
        p.run(|_, _| {});
        assert!(p.client.initiate_key_update(p.now));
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
        // Destination one: all dropped.
        for (odcid, token, scid) in [
            (cid(8), &b"tok"[..], cid(9)),
            (cid(7), &b""[..], cid(9)),
            (cid(7), &b"tok"[..], cid(7)),
        ] {
            let mut c = connect();
            c.poll_transmit(now, &mut buf).unwrap();
            let r = packet::write_retry(&mut retry, &cid(1), &scid, &odcid, token).unwrap();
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

    #[test]
    fn refused_early_data_starts_the_streams_again() {
        let (sc, cc) = early_configs(false);
        let (mut p, id) = early_pair(sc, cc, b"early");
        assert!(!p.server.has_0rtt());
        assert_eq!(p.server.accept_stream(), None);
        p.run(|_, _| {});
        assert!(p.client.is_established() && !p.client.accepted_0rtt());
        assert!(events(&mut p.client).contains(&Event::ZeroRttRejected));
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
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        // Our limit is 4 each way: the handshake's ID and three more.
        assert_eq!(p.server.cids_wanted(), 3);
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
        let (c3, t3) = p.client.remote_cids[&3];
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
        assert_eq!(p.server.state, State::Established);
        assert_eq!(p.client.state, State::Established);
        // Two more to fill the client's limit again.
        assert_eq!(p.server.cids_wanted(), 2);
        assert!(p.server.add_cid(cid(23)));
        assert!(p.server.add_cid(cid(24)));
        p.run(|_, _| {});
        let seqs: Vec<u64> = p.client.remote_cids.keys().copied().collect();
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
        let mut p = pair(Config::default());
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
        // Too short, a long header, or the wrong token: ignored.
        let mut bad = [0; 20];
        bad[4..].copy_from_slice(&token);
        bad[0] = 0x40;
        p.client.handle(p.now, &mut bad);
        let n = packet::write_stateless_reset(&mut out, 40, &token, &random).unwrap();
        out[0] |= 0x80;
        p.client.handle(p.now, &mut out[..n]);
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
        let mut p = pair(Config::default());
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
        let moved = std::cell::Cell::new(false);
        send_at(
            &mut p,
            1 << 20,
            |_| {
                if moved.get() {
                    at("198.51.100.7:61000")
                } else {
                    at(CLIENT_AT)
                }
            },
            |_, _, got| {
                if got > 300_000 {
                    moved.set(true);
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
            challenges.push(p.server.challenge.unwrap().data);
            while let Some(c) = p.server.poll_transmit_to(p.now, &mut buf) {
                held.push((buf[..c.len].to_vec(), c.ecn));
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
        // Nothing answers there: three PTOs (at least two seconds) later
        // the server is back with the client.
        let deadline = p.server.challenge.unwrap().deadline;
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
    fn a_lost_reset_goes_again_after_its_stream_is_gone() {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"x")));
        p.run(|_, _| {});
        while p.server.accept_stream().is_some() {}
        // The server resets its half and stops ours: the client's stream
        // is over on both halves, so it goes, while its RESET_STREAM (sent
        // for the STOP_SENDING) is lost once.
        assert!(p.server.reset(id, 1));
        assert!(p.server.stop(id, 2));
        let mut buf = vec![0; 65536];
        let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
        p.client.handle(p.now, &mut buf[..n]);
        assert!(p.client.poll_transmit(p.now, &mut buf).is_some());
        // Both halves are over: the stream goes at once, its reset told in
        // an event (which a driver keeps for a reader).
        assert!(events(&mut p.client).contains(&Event::StreamReset(id, 1)));
        assert!(!p.client.streams.contains_key(&id));
        assert_eq!(p.client.recv_reset(id), None);
        assert!(!p.client.send_done(id));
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
        assert!(p.client.send_done(id));
        assert!(p.server.send_done(id));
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
        assert!(
            sent <= window + MIN_INITIAL,
            "{sent} bytes past a window of {window}"
        );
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
        p.server
            .fail(TransportError::new(code::PROTOCOL_VIOLATION, 0, "test"));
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
        p.server
            .fail(TransportError::new(code::PROTOCOL_VIOLATION, 0, "test"));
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
