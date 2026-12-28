//! One endpoint's connections, without I/O: datagrams are routed to their
//! connection by Destination Connection ID, a client's first Initial makes
//! a server connection (or draws a Retry, a refusal or a version
//! negotiation), and a short packet for a connection no longer known draws
//! a stateless reset. The driver owns the socket and the clock; one
//! endpoint per worker, its connection IDs naming the worker (`super::cid`)
//! so that another worker can pass on a packet that is not its own.

use std::collections::{HashMap, VecDeque};
use std::hash::BuildHasherDefault;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use giong::companion::Kept;
#[cfg(not(test))]
use giong::release_free_memory;
use giong::shelf::{Rack, Spares, Spot};
use tracing::debug;

use super::cid::{self, ConnectionId, Entropy};
use super::conn::{self, Config, Connection, Cupboard, Event, Rest, TransportError, MIN_INITIAL};
use super::frame::code;
use super::packet::{self, Kind};
use super::random;
use super::recovery::EcnCodepoint;
use super::stream::IdHasher;
use super::token::{self, ResetKey, TokenKey, TokenLog};
use super::waiting::{Stage, Waiting};
use crate::config::ServerTls;

/// What an endpoint is configured with.
#[derive(Clone)]
pub struct EndpointConfig {
    /// For each connection; its `reset_key` is the endpoint's.
    pub conn: Config,
    /// A server's TLS configuration, with the grants its code runs under;
    /// `None` for a client endpoint.
    pub server: Option<Kept<ServerTls>>,
    /// Where the endpoint is, named in its connection IDs: its worker, and
    /// its place among the endpoints that worker has at the address.
    pub home: cid::Home,
    /// Stateless reset tokens; endpoints on one address share it, so that
    /// any of them can reset a connection another one lost.
    pub reset_key: Arc<ResetKey>,
    /// Retry tokens; shared the same way.
    pub token_key: Arc<TokenKey>,
    /// Connections not yet taken by the application above which a client
    /// whose address is not validated gets a Retry first (RFC 9000,
    /// 8.1.2): a flood of Initials from forged addresses, which never see
    /// the Retry, then holds at most this many.
    pub retry_above: usize,
    /// Connections not yet taken past which new ones are refused
    /// (CONNECTION_REFUSED), unless one of them has to make room
    /// (`Waiting::gives_way`).
    pub max_unaccepted: usize,
    /// How long a Retry token stays good.
    pub retry_lifetime: Duration,
    /// Tokens a server gives each client once its handshake is done
    /// (NEW_TOKEN), each good for one later connection from the same IP
    /// address: that connection's address is validated from its first
    /// packet, so it gets no Retry and the server's first flight is not
    /// held to three times what the client sent (RFC 9000, 8.1.3). 0 for
    /// none.
    pub new_tokens: usize,
    /// How long such a token stays good.
    pub new_token_lifetime: Duration,
    /// The tokens taken, so that none is taken twice; endpoints that share
    /// `token_key` share it.
    pub token_log: Arc<TokenLog>,
}

impl EndpointConfig {
    /// A client endpoint's configuration, or a server's with `server`.
    pub fn new(conn: Config, server: Option<ServerTls>, worker: u16) -> Self {
        EndpointConfig {
            conn,
            server: server.map(Kept::new),
            home: cid::Home { worker, place: 0 },
            reset_key: Arc::new(ResetKey::random()),
            token_key: Arc::new(TokenKey::random()),
            retry_above: 64,
            max_unaccepted: 1024,
            retry_lifetime: Duration::from_secs(15),
            new_tokens: 2,
            new_token_lifetime: Duration::from_secs(24 * 60 * 60),
            token_log: Arc::new(TokenLog::default()),
        }
    }
}

/// What became of a datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Received {
    /// It went to this connection.
    Conn(usize),
    /// A client's first Initial made this new server connection.
    New(usize),
    /// An answer of this length was written to the output buffer, to go
    /// back where the datagram came from: a Retry, a version negotiation,
    /// a refusal or a stateless reset.
    Answer(usize),
    /// Nothing to do with it.
    Dropped,
}

struct Slot {
    /// With the grants of its configuration, whose code the driver runs for
    /// the handshake and for each packet, and drops with the connection.
    conn: Kept<Connection>,
    /// Server: not yet taken by the application ([`Endpoint::accepted`]).
    unaccepted: bool,
    /// The client's first Destination Connection ID (server), routed here
    /// until [`LATE_INITIALS`] after the handshake.
    initial: Option<ConnectionId>,
    /// `initial` is in [`Endpoint::late_initials`].
    late: bool,
    /// The peer's stateless reset token, as in [`Endpoint::tokens`].
    token: Option<[u8; 16]>,
    /// Server: the IP address the client was given its NEW_TOKEN tokens
    /// for.
    tokens_for: Option<std::net::IpAddr>,
    /// Something happened to it since [`Endpoint::after`] last looked.
    touched: bool,
    /// Its use since the last look at it is noted in [`Watch::seen`]. Here,
    /// next to what every use of it reads.
    noted: bool,
}

/// A slot's connection, as it is held.
enum Held {
    Awake(Box<Slot>),
    /// Silent and put away ([`Endpoint::rest_silent`]).
    Resting(Spot),
}

/// What the connections at rest keep, theirs next to each other's: a block of
/// its own for each would keep the page it lies in from what the connection
/// freed around it.
#[derive(Default)]
struct Rests {
    slots: Rack<Resting>,
    cupboard: Cupboard,
    /// The blocks they left.
    spares: Spares<Slot>,
    /// Connections put away, whose blocks went to the allocator, since it was
    /// last asked to give free memory back.
    unreleased: usize,
}

impl Rests {
    /// Asks for it, unless it is too little yet (`all`: every connection is at
    /// rest) or it was asked just before, for whatever reason: then again
    /// after the next look.
    fn release(&mut self, all: bool) {
        let due = self.unreleased >= RELEASE_AFTER || (all && self.unreleased > 0);
        if due && release_free_memory() {
            self.unreleased = 0;
        }
    }

    /// After a look: keeps the blocks that connections coming back took since
    /// the last one, for as many to come, and no more.
    fn settle(&mut self) {
        self.unreleased += self.spares.settle();
        self.cupboard.settle();
    }

    /// Whether no memory is left to give back.
    fn is_done(&self) -> bool {
        self.unreleased == 0 && self.spares.is_empty()
    }

    fn wake(&mut self, at: Spot) -> Box<Slot> {
        let rest = self.slots.take(at);
        self.spares.boxed(Slot {
            conn: rest.conn.map(|c| c.wake(&mut self.cupboard)),
            unaccepted: false,
            initial: rest.initial,
            late: rest.initial.is_some(),
            token: rest.token,
            tokens_for: rest.tokens_for,
            touched: true,
            noted: true,
        })
    }
}

/// The connections that are not at rest, watched for silence.
#[derive(Default)]
struct Watch {
    /// Their slots; one whose connection went, or cannot rest yet, leaves
    /// when it is looked at.
    slots: Vec<usize>,
    /// By slot.
    seen: Vec<Seen>,
    /// When they are looked at next, and how many are left of this round.
    next: Option<Instant>,
    left: usize,
    /// What the times in `seen` count from.
    since: Option<Instant>,
}

/// What is known of the use of a slot's connection.
#[derive(Clone, Copy, Default)]
struct Seen {
    /// It is in [`Watch::slots`].
    listed: bool,
    /// Used since it was last looked at.
    used: bool,
    /// It was brought back soon after it was put away ([`SOON`]).
    patient: bool,
    /// The looks that must still find it silent.
    looks: u8,
    /// When it was put away, in seconds, until the first look after its
    /// return.
    rested: Option<NonZeroU32>,
}

impl Watch {
    /// The connection in `slot` is used. Not said for every use of it: see
    /// [`Slot::noted`].
    #[cold]
    fn used(&mut self, slot: usize) {
        if self.seen.len() <= slot {
            self.seen.resize(slot + 1, Seen::default());
        }
        let s = &mut self.seen[slot];
        s.used = true;
        if !std::mem::replace(&mut s.listed, true) {
            self.slots.push(slot);
        }
    }

    /// A new connection in `slot`, of which nothing is known.
    fn begins(&mut self, slot: usize) {
        self.used(slot);
        let s = &mut self.seen[slot];
        (s.patient, s.rested) = (false, None);
    }

    /// Looks at the connection in `slot`: whether it was silent for long
    /// enough. `now` in seconds. Its next use is to be noted again.
    fn look(&mut self, slot: usize, now: NonZeroU32) -> bool {
        let s = &mut self.seen[slot];
        if std::mem::take(&mut s.used) {
            if let Some(rested) = s.rested.take() {
                s.patient = now.get().saturating_sub(rested.get()) < SOON;
            }
            s.looks = if s.patient { PATIENCE } else { 1 };
            return false;
        }
        s.looks -= 1;
        s.looks == 0
    }
}

/// How often the connections are looked at for silence: one that was not
/// used between two looks is put away, so after one to two of these. As
/// long as giong-http waits before it parks a connection.
pub const REST_EVERY: Duration = Duration::from_secs(1);

/// A connection brought back within so many seconds of being put away is
/// one with a request every few seconds, which would pay for a rest and a
/// return with each: from then on it is put away only after so many silent
/// looks, until it stays away for longer. As giong-http parks connections.
const SOON: u32 = 8;
const PATIENCE: u8 = 10;

/// The connections put away at a time, and the pause before the next ones,
/// so that thousands that fall silent together (each takes some
/// microseconds) hold up no one else.
const REST_BATCH: usize = 32;
/// So many connections put away ask for the memory they freed to go back to
/// the system; fewer do once every connection is at rest.
const RELEASE_AFTER: usize = 64;
const REST_PAUSE: Duration = Duration::from_millis(1);

/// What of a [`Slot`] a connection at rest keeps: it was accepted, so
/// `unaccepted` is not set, and `initial`, if it still is, is `late`.
struct Resting {
    conn: Kept<Rest>,
    initial: Option<ConnectionId>,
    token: Option<[u8; 16]>,
    tokens_for: Option<std::net::IpAddr>,
}

/// Slots by connection IDs of our own.
type OwnCids = HashMap<ConnectionId, usize, BuildHasherDefault<IdHasher>>;

pub struct Endpoint {
    config: EndpointConfig,
    /// `config.conn`, as its connections share it.
    conn_config: Rc<Config>,
    slots: Vec<Option<Held>>,
    rests: Rests,
    watch: Watch,
    free: Vec<usize>,
    /// Every connection ID of ours a peer may address, to its slot. Only
    /// IDs drawn here are put in, so nobody picks them to collide, and
    /// every datagram looks one up: a hasher without a key will do.
    cids: OwnCids,
    /// Server: clients' first Destination Connection IDs, to their slots.
    initials: HashMap<ConnectionId, usize>,
    /// Those of established connections, in the order they go, with when.
    late_initials: VecDeque<(Instant, ConnectionId, usize)>,
    /// The stateless reset token of the ID each connection sends to, to
    /// its slot: a short packet for no connection here that ends in one
    /// goes to that connection (RFC 9000, 10.3.1).
    tokens: HashMap<[u8; 16], usize>,
    /// Server connections not yet taken by the application.
    unaccepted: Waiting,
    /// One that lost its place to the last new one.
    evicted: Option<usize>,
    /// No new connections (the application closed the endpoint).
    closed: bool,
    /// The last stateless reset sent: at most one per
    /// [`RESET_INTERVAL`], so that resets cannot be made to flood.
    last_reset: Option<Instant>,
    /// For connection IDs and the nonces of NEW_TOKEN tokens: one system
    /// call for some sixteen connections.
    entropy: Entropy,
}

/// How long after a client's handshake its first Initial, or early data,
/// may still come, held back or copied by the network: until then its first
/// Destination Connection ID is routed to the connection it made, and makes
/// no second one.
const LATE_INITIALS: Duration = Duration::from_secs(10);

/// NEW_TOKEN tokens a client may leave unacknowledged and still get more
/// when its address changes.
const TOKENS_OUTSTANDING: usize = 8;

/// Stateless resets are sent at most this often.
const RESET_INTERVAL: Duration = Duration::from_millis(20);

/// Seconds on a clock every endpoint of the process shares, for the
/// issue times in Retry tokens.
fn token_clock(now: Instant) -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = *EPOCH.get_or_init(|| now);
    now.saturating_duration_since(epoch).as_secs()
}

/// An address as the bytes a token is bound to: a NEW_TOKEN one to the IP
/// address, a Retry's to the port too.
struct Bound {
    bytes: [u8; 18],
    ip: usize,
}

impl Bound {
    fn to(a: &SocketAddr) -> Bound {
        let mut bytes = [0; 18];
        let ip = match a.ip() {
            std::net::IpAddr::V4(ip) => {
                bytes[..4].copy_from_slice(&ip.octets());
                4
            }
            std::net::IpAddr::V6(ip) => {
                bytes[..16].copy_from_slice(&ip.octets());
                16
            }
        };
        bytes[ip..ip + 2].copy_from_slice(&a.port().to_be_bytes());
        Bound { bytes, ip }
    }

    fn ip(&self) -> &[u8] {
        &self.bytes[..self.ip]
    }

    fn ip_and_port(&self) -> &[u8] {
        &self.bytes[..self.ip + 2]
    }
}

/// The connection in `slot`, brought back if it is at rest. That it is used
/// is for the caller to say ([`note`]).
#[inline]
fn awake<'a>(
    slots: &'a mut [Option<Held>],
    rests: &mut Rests,
    watch: &mut Watch,
    slot: usize,
) -> Option<&'a mut Slot> {
    let held = &mut slots[slot];
    if matches!(held, Some(Held::Resting(_))) {
        wake(held, rests);
        watch.used(slot);
    }
    match held.as_mut()? {
        Held::Awake(s) => Some(s),
        Held::Resting(_) => unreachable!("just woken"),
    }
}

/// Notes that the connection of `s`, in `slot`, is used.
#[inline]
fn note(s: &mut Slot, watch: &mut Watch, slot: usize) {
    if !std::mem::replace(&mut s.noted, true) {
        watch.used(slot);
    }
}

#[cold]
#[inline(never)]
fn wake(slot: &mut Option<Held>, rests: &mut Rests) {
    if let Some(Held::Resting(at)) = slot.take() {
        *slot = Some(Held::Awake(rests.wake(at)));
    }
}

impl Endpoint {
    pub fn new(mut config: EndpointConfig) -> Endpoint {
        config.conn.reset_key = Some(config.reset_key.clone());
        Endpoint {
            conn_config: Rc::new(config.conn.clone()),
            config,
            slots: Vec::new(),
            rests: Rests::default(),
            watch: Watch::default(),
            free: Vec::new(),
            cids: OwnCids::default(),
            initials: HashMap::new(),
            late_initials: VecDeque::new(),
            tokens: HashMap::new(),
            unaccepted: Waiting::default(),
            evicted: None,
            closed: false,
            last_reset: None,
            entropy: Entropy::default(),
        }
    }

    /// A connection ID of this endpoint's not in use.
    fn new_cid(&mut self) -> ConnectionId {
        loop {
            let id = cid::issue(self.config.home, self.entropy.draw());
            let id = ConnectionId::new(&id).expect("eight bytes");
            if !self.cids.contains_key(&id) {
                return id;
            }
        }
    }

    fn insert(
        &mut self,
        conn: Kept<Connection>,
        unaccepted: Option<Instant>,
        initial: Option<ConnectionId>,
    ) -> usize {
        let local = *conn.local_cid();
        let slot = Held::Awake(Box::new(Slot {
            conn,
            unaccepted: unaccepted.is_some(),
            initial,
            late: false,
            token: None,
            tokens_for: None,
            touched: true,
            noted: true,
        }));
        let h = match self.free.pop() {
            Some(h) => {
                self.slots[h] = Some(slot);
                h
            }
            None => {
                self.slots.push(Some(slot));
                self.slots.len() - 1
            }
        };
        self.watch.begins(h);
        self.cids.insert(local, h);
        if let Some(i) = initial {
            self.initials.insert(i, h);
        }
        if let Some(now) = unaccepted {
            self.unaccepted.push(h, now);
        }
        h
    }

    /// Starts a connection to the server at `to`.
    pub fn connect(
        &mut self,
        now: Instant,
        tls: Arc<rustls::ClientConfig>,
        server_name: rustls::pki_types::ServerName<'static>,
        to: SocketAddr,
    ) -> Result<usize, TransportError> {
        let config = self.conn_config.clone();
        self.connect_shared(now, Kept::new(tls), config, server_name, to)
    }

    /// [`connect`](Self::connect) with a configuration of its own (its
    /// `reset_key` is the endpoint's), the code in `tls` running under the
    /// grants it comes with.
    pub fn connect_with(
        &mut self,
        now: Instant,
        tls: Kept<Arc<rustls::ClientConfig>>,
        mut config: Config,
        server_name: rustls::pki_types::ServerName<'static>,
        to: SocketAddr,
    ) -> Result<usize, TransportError> {
        config.reset_key = Some(self.config.reset_key.clone());
        self.connect_shared(now, tls, Rc::new(config), server_name, to)
    }

    fn connect_shared(
        &mut self,
        now: Instant,
        mut tls: Kept<Arc<rustls::ClientConfig>>,
        config: Rc<Config>,
        server_name: rustls::pki_types::ServerName<'static>,
        to: SocketAddr,
    ) -> Result<usize, TransportError> {
        let local = self.new_cid();
        // The server's Initial keys come from this one; at least 8 bytes
        // of it are random (RFC 9000, 7.2).
        let dcid = ConnectionId::new(&self.entropy.draw::<8>()).expect("eight bytes");
        let mut conn = tls
            .with(|tls| Connection::connect(tls.clone(), config, server_name, local, dcid, now))?;
        conn.set_remote_addr(to);
        Ok(self.insert(tls.beside(conn), None, None))
    }

    /// Takes a datagram from `from`; `out` (1,200 bytes or more) may get an
    /// answer to send back. The datagram is decrypted in place.
    pub fn handle(
        &mut self,
        now: Instant,
        from: SocketAddr,
        datagram: &mut [u8],
        ecn: Option<EcnCodepoint>,
        out: &mut [u8],
    ) -> Received {
        let Ok(h) = packet::parse(datagram, cid::LEN) else {
            return match self.reset_for(from, datagram) {
                Some(slot) => self.on_reset(slot, now, from, datagram),
                None => Received::Dropped,
            };
        };
        let to = ConnectionId::new(h.dcid);
        if let Some(&slot) = to.as_ref().and_then(|d| self.cids.get(d)) {
            return self.deliver(slot, now, from, datagram, ecn);
        }
        // `packet` reads version 2, but no connection here speaks it.
        let kind = if h.version == packet::V2 {
            Kind::UnknownVersion
        } else {
            h.kind
        };
        if matches!(kind, Kind::Initial | Kind::ZeroRtt) {
            if let Some(&slot) = to.as_ref().and_then(|d| self.initials.get(d)) {
                return self.deliver(slot, now, from, datagram, ecn);
            }
        }
        if let Some(slot) = self.reset_for(from, datagram) {
            return self.on_reset(slot, now, from, datagram);
        }
        match kind {
            Kind::Short => self.unknown_short(now, from, datagram, out),
            Kind::UnknownVersion => {
                // Answered only where a client's Initial would be big
                // enough to (RFC 9000, 6.1), so never to a short spoof.
                if self.config.server.is_none() || datagram.len() < MIN_INITIAL {
                    return Received::Dropped;
                }
                match packet::write_version_negotiation(
                    out,
                    h.dcid,
                    h.scid,
                    &[packet::V1],
                    random::<1>()[0],
                ) {
                    Some(n) => {
                        debug!(?from, "a version not spoken here: told which is");
                        Received::Answer(n)
                    }
                    None => Received::Dropped,
                }
            }
            Kind::Initial => match self.config.server.clone() {
                Some(mut tls) => {
                    tls.with(|tls| self.first_initial(tls.clone(), now, from, datagram, ecn, out))
                }
                None => Received::Dropped,
            },
            // 0-RTT before its Initial is dropped too: the client sends it
            // again.
            _ => Received::Dropped,
        }
    }

    fn deliver(
        &mut self,
        slot: usize,
        now: Instant,
        from: SocketAddr,
        datagram: &mut [u8],
        ecn: Option<EcnCodepoint>,
    ) -> Received {
        let Some(s) = self.slot(slot) else {
            return Received::Dropped;
        };
        s.conn.with(|c| c.handle_from(now, from, datagram, ecn));
        s.touched = true;
        if s.unaccepted && s.conn.has_ended() {
            // The next datagram may be of a client that needs its place.
            self.unaccepted.over(slot);
        }
        Received::Conn(slot)
    }

    /// A client's first Initial: a new connection, a Retry or a refusal.
    /// Called under the grants that came with `tls`, whose code chooses the
    /// certificate and encrypts here; the connection keeps them.
    fn first_initial(
        &mut self,
        tls: ServerTls,
        now: Instant,
        from: SocketAddr,
        datagram: &mut [u8],
        ecn: Option<EcnCodepoint>,
        out: &mut [u8],
    ) -> Received {
        let dropped = |why| {
            debug!(?from, why, "an Initial gets no answer");
            Received::Dropped
        };
        // RFC 9000, 14.1: a client's Initial comes in 1,200 bytes or more.
        if datagram.len() < MIN_INITIAL {
            return dropped("less than 1,200 bytes");
        }
        let Ok(h) = packet::parse(datagram, cid::LEN) else {
            return dropped("not a packet");
        };
        // RFC 9000, 7.2: at least 8 bytes.
        let (Some(dcid), Some(scid)) = (ConnectionId::new(h.dcid), ConnectionId::new(h.scid))
        else {
            return dropped("a connection ID of more than 20 bytes");
        };
        if dcid.len() < 8 {
            return dropped("a connection ID of less than 8 bytes");
        }
        let local = self.new_cid();
        // Told at once rather than left to its timeout.
        let refuse = |out: &mut [u8], error, conn, why| {
            debug!(?conn, ?from, why, "a client is refused");
            match conn::write_refusal(out, &dcid, &scid, &local, error) {
                Some(n) => Received::Answer(n),
                None => Received::Dropped,
            }
        };
        if self.closed {
            return refuse(
                out,
                code::CONNECTION_REFUSED,
                dcid,
                "the endpoint is closed",
            );
        }
        let peer = Bound::to(&from);
        let clock = token_clock(now);
        let lifetime = self.config.new_token_lifetime.as_secs();
        // A token that opens as ours for a later connection is one; it is
        // taken (its one use spent) only once the connection exists, so
        // that a refused or failed client keeps it. Anything else may be
        // the token of a Retry.
        let address = (h.token.len() == token::ADDRESS_TOKEN)
            .then(|| {
                self.config
                    .token_key
                    .open_address(h.token, peer.ip(), clock, lifetime)
            })
            .flatten();
        let retried = (!h.token.is_empty() && address.is_none())
            .then(|| {
                self.config.token_key.open_retry(
                    h.token,
                    peer.ip_and_port(),
                    clock,
                    self.config.retry_lifetime.as_secs(),
                )
            })
            .flatten();
        if retried.is_some_and(|t| !t.good) {
            // The token of a Retry, from another address or too late: the
            // client takes no second Retry, so it hears now that it has to
            // start over (RFC 9000, 8.1.2).
            let why = "a Retry token from another address, or too old";
            return refuse(out, code::INVALID_TOKEN, dcid, why);
        }
        let retry = |out: &mut [u8], local: &ConnectionId| {
            debug!(conn = ?dcid, ?from, "a client has to prove its address first (Retry)");
            let key = &self.config.token_key;
            let token = key.retry_token(peer.ip_and_port(), &dcid, clock);
            match packet::write_retry(out, &scid, local, &dcid, &token) {
                Some(n) => Received::Answer(n),
                None => Received::Dropped,
            }
        };
        let busy = self.unaccepted.len() >= self.config.retry_above;
        if retried.is_none() && address.is_none() && busy {
            return retry(out, &local);
        }
        let full = self.unaccepted.len() >= self.config.max_unaccepted;
        let gives_way = full
            .then(|| {
                self.unaccepted.gives_way(now, from.ip(), |i| {
                    // None that waits is at rest.
                    let Some(Held::Awake(s)) = &self.slots[i] else {
                        return None;
                    };
                    let conn = &s.conn;
                    let stage = if conn.has_ended() {
                        Stage::Over
                    } else if conn.is_established() {
                        Stage::Done
                    } else {
                        Stage::Handshake
                    };
                    Some((stage, conn.validated_addr()?.ip()))
                })
            })
            .flatten();
        if full && gives_way.is_none() {
            let conn = retried.map_or(dcid, |t| t.original);
            return refuse(out, code::CONNECTION_REFUSED, conn, "no place is free");
        }
        let conn = match retried {
            Some(token) => Connection::accept_retried(
                tls,
                self.conn_config.clone(),
                local,
                dcid,
                scid,
                token.original,
                now,
            ),
            None => Connection::accept(tls, self.conn_config.clone(), local, dcid, scid, now),
        };
        let Ok(conn) = conn else {
            return Received::Dropped;
        };
        // With the grants of `tls`, which are in force: where it comes to
        // nothing below, the code it holds goes under them.
        let mut conn = Kept::new(conn);
        if let Some(t) = address {
            if self.config.token_log.take(&t, clock, lifetime) {
                conn.plain().address_validated();
            } else if busy {
                // Used before: no better than no token.
                return retry(out, &local);
            }
        }
        // It takes a place, and another one's, only once it is known to be a
        // client's and to go on.
        conn.with(|c| c.handle_from(now, from, datagram, ecn));
        if conn.opened() == 0 {
            // It only looked like an Initial.
            return dropped("it does not open");
        }
        if conn.has_ended() {
            // Told why, and forgotten.
            return match conn.with(|c| c.poll_transmit_to(now, out)) {
                Some(t) => Received::Answer(t.len),
                None => Received::Dropped,
            };
        }
        let slot = self.insert(conn, Some(now), Some(dcid));
        self.after(slot, now);
        if let Some(old) = gives_way {
            self.conn(old).give_up(now);
            self.accepted(old);
            self.evicted = Some(old);
        }
        Received::New(slot)
    }

    /// The connection that lost its place to the one [`Received::New`] just
    /// told of, if one did: it has something to say, and an end.
    pub fn evicted(&mut self) -> Option<usize> {
        self.evicted.take()
    }

    /// The connection that `datagram`, which no connection is known for by
    /// its header, resets: the one whose peer's token it ends in (RFC 9000,
    /// 10.3.1), whatever its header looks like (10.3).
    ///
    /// Only what comes from where the connection's peer is known to be
    /// counts (RFC 9000, 10.3.1): the peer chose the token, and one that
    /// others' datagrams end in, such as the zeros behind a padded Initial,
    /// would keep them from being heard.
    fn reset_for(&mut self, from: SocketAddr, datagram: &[u8]) -> Option<usize> {
        if datagram.len() < packet::MIN_STATELESS_RESET {
            return None;
        }
        let &slot = self.tokens.get(datagram.last_chunk::<16>()?)?;
        let conn = &self.slot(slot)?.conn;
        (conn.reset_addr() == Some(from)).then_some(slot)
    }

    /// Gives a stateless reset to its connection, which compares the token
    /// itself. It is never answered (RFC 9000, 10.3.3).
    fn on_reset(
        &mut self,
        slot: usize,
        now: Instant,
        from: SocketAddr,
        datagram: &mut [u8],
    ) -> Received {
        match self.slot(slot) {
            // Even if the token is one the connection used until just now:
            // what came for it counts (RFC 9000, 8.1).
            Some(s) if !s.conn.has_ended() => self.deliver(slot, now, from, datagram, None),
            _ => Received::Dropped,
        }
    }

    /// A short packet for no connection here: if the ID is laid out as ours
    /// are, a stateless reset for it, which tells a peer whose connection
    /// this endpoint lost (a restart) that it is gone (RFC 9000, 10.3).
    fn unknown_short(
        &mut self,
        now: Instant,
        from: SocketAddr,
        datagram: &[u8],
        out: &mut [u8],
    ) -> Received {
        let dcid = &datagram[1..1 + cid::LEN.min(datagram.len() - 1)];
        // One byte less than what came, so that two endpoints that both
        // lost the connection cannot keep resetting each other; and no
        // reset at all for a datagram too short to hide one in.
        let len = datagram.len().saturating_sub(1).min(out.len()).min(64);
        if dcid.len() < cid::LEN
            || cid::home_of(dcid).is_none()
            || len < packet::MIN_STATELESS_RESET
            || self.last_reset.is_some_and(|t| now < t + RESET_INTERVAL)
        {
            return Received::Dropped;
        }
        self.last_reset = Some(now);
        let token = self.config.reset_key.token(dcid);
        match packet::write_stateless_reset(out, len, &token, &random::<64>()) {
            Some(n) => {
                debug!(
                    ?from,
                    "a packet of a connection not known here: a stateless reset"
                );
                Received::Answer(n)
            }
            None => Received::Dropped,
        }
    }

    /// The clients' first Destination Connection IDs whose time is up are no
    /// longer routed.
    #[inline]
    fn forget_late(&mut self, now: Instant) {
        if self.late_initials.front().is_some_and(|l| l.0 <= now) {
            self.forget_due(now);
        }
    }

    #[cold]
    #[inline(never)]
    fn forget_due(&mut self, now: Instant) {
        while self.late_initials.front().is_some_and(|l| l.0 <= now) {
            let Some((_, id, slot)) = self.late_initials.pop_front() else {
                return;
            };
            if self.initials.get(&id) == Some(&slot) {
                self.initials.remove(&id);
            }
            let initial = match &mut self.slots[slot] {
                Some(Held::Awake(s)) => &mut s.initial,
                Some(Held::Resting(at)) => &mut self.rests.slots.get_mut(at).initial,
                None => continue,
            };
            *initial = initial.filter(|i| *i != id);
        }
        // After many handshakes at a time.
        if self.late_initials.is_empty() && self.late_initials.capacity() > 64 {
            self.late_initials = VecDeque::new();
            self.initials.shrink_to_fit();
        }
    }

    /// After a connection was handled or driven, before it sends: spare
    /// connection IDs
    /// issued (and routed here) as it may take them, and a client whose
    /// handshake is done given its tokens for later connections.
    fn after(&mut self, slot: usize, now: Instant) {
        self.forget_late(now);
        if let Some(s) = awake(&mut self.slots, &mut self.rests, &mut self.watch, slot) {
            note(s, &mut self.watch, slot);
            if s.unaccepted && s.conn.has_ended() {
                self.unaccepted.over(slot);
            }
            if let Some(i) = s.initial.filter(|_| !s.late && s.conn.is_established()) {
                s.late = true;
                self.late_initials.push_back((now + LATE_INITIALS, i, slot));
            }
            let to = s.conn.remote_addr();
            // Tokens are good from one IP address: a client that moved to
            // another (and proved it there) gets new ones for it (RFC
            // 9000, 8.1.3).
            if let Some(to) = to.filter(|to| {
                self.config.new_tokens > 0
                    && !s.conn.is_client()
                    && s.conn.is_established()
                    && s.conn.path_validated()
                    && s.tokens_for != Some(to.ip())
                    && s.conn.tokens_outstanding() < TOKENS_OUTSTANDING
            }) {
                s.tokens_for = Some(to.ip());
                let (at, clock) = (Bound::to(&to), token_clock(now));
                for _ in 0..self.config.new_tokens {
                    let nonce = self.entropy.draw();
                    let token = self.config.token_key.address_token(nonce, at.ip(), clock);
                    s.conn.plain().send_new_token(token);
                }
            }
            let token = s.conn.peer_reset_token();
            if token != s.token {
                if let Some(old) = std::mem::replace(&mut s.token, token) {
                    if self.tokens.get(&old) == Some(&slot) {
                        self.tokens.remove(&old);
                    }
                }
                if let Some(new) = token {
                    self.tokens.insert(new, slot);
                }
            }
            if s.conn.cids_wanted() > 0 {
                self.issue_cids(slot);
            }
        }
    }

    #[cold]
    fn issue_cids(&mut self, slot: usize) {
        while self.slot(slot).is_some_and(|s| s.conn.cids_wanted() > 0) {
            let id = self.new_cid();
            let s = self.slot(slot).expect("checked above");
            if !s.conn.plain().add_cid(id) {
                break;
            }
            self.cids.insert(id, slot);
        }
    }

    #[inline]
    fn slot(&mut self, slot: usize) -> Option<&mut Slot> {
        awake(&mut self.slots, &mut self.rests, &mut self.watch, slot)
    }

    /// Puts away the connections nobody used, here or by a datagram, since
    /// the last look ([`REST_EVERY`]), each until its next use. Returns when
    /// to call this again; `None` until a connection is used.
    pub fn rest_silent(&mut self, now: Instant) -> Option<Instant> {
        if self.watch.slots.is_empty() && self.rests.is_done() {
            self.forget_late(now);
            self.watch.next = None;
            // Those of one second together.
            return Some(self.late_initials.front()?.0 + REST_EVERY);
        }
        let next = *self.watch.next.get_or_insert(now + REST_EVERY);
        if now < next {
            return Some(next);
        }
        self.forget_late(now);
        if self.watch.left == 0 {
            self.watch.left = self.watch.slots.len();
        }
        let since = *self.watch.since.get_or_insert(now);
        let second = (now - since).as_secs() as u32;
        let second = NonZeroU32::MIN.saturating_add(second);
        let mut rested = 0;
        // From the last one down: what takes the place of one that leaves
        // was looked at already, or came since.
        while self.watch.left > 0 && rested < REST_BATCH {
            self.watch.left -= 1;
            let slot = self.watch.slots[self.watch.left];
            if let Some(Held::Awake(s)) = &mut self.slots[slot] {
                s.noted = false;
            }
            if !self.watch.look(slot, second) {
                continue;
            }
            self.watch.slots.swap_remove(self.watch.left);
            self.watch.seen[slot].listed = false;
            if self.rest(slot, now) {
                self.watch.seen[slot].rested = Some(second);
                rested += 1;
            }
        }
        let wait = if self.watch.left > 0 {
            REST_PAUSE
        } else {
            self.rests.settle();
            self.rests.release(self.watch.slots.is_empty());
            REST_EVERY
        };
        let more = !self.watch.slots.is_empty() || !self.rests.is_done();
        self.watch.next = more.then(|| now + wait);
        let late = self.late_initials.front().map(|l| l.0 + REST_EVERY);
        self.watch.next.or(late)
    }

    /// Puts the connection in `slot` away until its next use, if it can be
    /// ([`Connection::try_rest`]).
    fn rest(&mut self, slot: usize, now: Instant) -> bool {
        let Some(Some(held)) = self.slots.get_mut(slot) else {
            return false;
        };
        let Held::Awake(s) = held else {
            return false;
        };
        if s.unaccepted || (s.initial.is_some() && !s.late) {
            return false;
        }
        let cupboard = &mut self.rests.cupboard;
        let Some(conn) = s.conn.with(|c| c.try_rest(now, cupboard)) else {
            return false;
        };
        let at = self.rests.slots.put(Resting {
            conn: s.conn.beside(conn),
            initial: s.initial,
            token: s.token,
            tokens_for: s.tokens_for,
        });
        if let Held::Awake(left) = std::mem::replace(held, Held::Resting(at)) {
            if !self.rests.spares.keep(left) {
                self.rests.unreleased += 1;
            }
        }
        true
    }

    /// Whether the connection in `slot` is put away.
    pub fn is_resting(&self, slot: usize) -> bool {
        matches!(self.slots.get(slot), Some(Some(Held::Resting(_))))
    }

    /// Whether the connection in `slot` is put away with nothing of its keys
    /// but what they are made of.
    #[cfg(test)]
    pub fn keys_away(&self, slot: usize) -> bool {
        match &self.slots[slot] {
            Some(Held::Resting(at)) => self.rests.slots.get(at).conn.keys_away(),
            _ => false,
        }
    }

    /// When the connection in `slot` next wants
    /// [`on_timeout`](Connection::on_timeout), which does not wake it.
    pub fn next_timeout(&self, slot: usize) -> Option<Instant> {
        match self.slots[slot].as_ref()? {
            Held::Awake(s) => s.conn.next_timeout(),
            Held::Resting(at) => self.rests.slots.get(at).conn.next_timeout(),
        }
    }

    /// The connection in `slot`, for the application's use of it, and for what
    /// runs none of the code in its configuration: its streams, its close, what
    /// it counts. Its timers and packets go through this endpoint.
    #[inline]
    pub fn conn(&mut self, slot: usize) -> &mut Connection {
        let s = awake(&mut self.slots, &mut self.rests, &mut self.watch, slot);
        let s = s.expect("a live slot");
        note(s, &mut self.watch, slot);
        s.touched = true;
        s.conn.plain()
    }

    /// The connection's timers, when [`Connection::next_timeout`] says.
    pub fn on_timeout(&mut self, slot: usize, now: Instant) {
        if let Some(s) = awake(&mut self.slots, &mut self.rests, &mut self.watch, slot) {
            note(s, &mut self.watch, slot);
            s.touched = true;
            s.conn.with(|c| c.on_timeout(now));
        }
    }

    /// The connection in `slot`, within a turn that has it send
    /// ([`poll_transmit`](Self::poll_transmit)), which counts as its use.
    #[inline]
    pub fn in_turn(&mut self, slot: usize) -> &mut Connection {
        self.slot(slot).expect("a live slot").conn.plain()
    }

    /// The connection's next event; the endpoint stops routing the IDs
    /// the peer retired.
    #[inline]
    pub fn poll_event(&mut self, slot: usize) -> Option<Event> {
        let s = awake(&mut self.slots, &mut self.rests, &mut self.watch, slot)?;
        let e = s.conn.plain().poll_event()?;
        if let Event::CidRetired(id) = &e {
            self.cids.remove(id);
        }
        Some(e)
    }

    /// Lets the connection send: [`Connection::poll_transmit_to`], after
    /// giving it the connection IDs it may want.
    pub fn poll_transmit(
        &mut self,
        slot: usize,
        now: Instant,
        out: &mut [u8],
    ) -> Option<super::conn::Transmit> {
        // Once for the datagrams that came and the ones that go together.
        let s = self.slot(slot)?;
        if !std::mem::take(&mut s.touched) {
            return s.conn.with(|c| c.poll_transmit_to(now, out));
        }
        self.after(slot, now);
        let conn = &mut self.slot(slot)?.conn;
        conn.with(|c| c.poll_transmit_to(now, out))
    }

    /// The application took the server connection in `slot`.
    pub fn accepted(&mut self, slot: usize) {
        if let Some(s) = awake(&mut self.slots, &mut self.rests, &mut self.watch, slot) {
            if std::mem::take(&mut s.unaccepted) {
                self.unaccepted.remove(slot);
            }
        }
    }

    /// Server connections not yet taken.
    pub fn unaccepted(&self) -> usize {
        self.unaccepted.len()
    }

    /// Forgets the connection in `slot` (once it is closed and the
    /// application let go of it): its IDs are no longer routed, and a
    /// packet that still comes for one draws a stateless reset.
    pub fn remove(&mut self, slot: usize) {
        let mut s = match self.slots[slot].take() {
            Some(Held::Awake(s)) => s,
            Some(Held::Resting(at)) => self.rests.wake(at),
            None => return,
        };
        let forget = |cids: &mut OwnCids, id: &ConnectionId| {
            if cids.get(id) == Some(&slot) {
                cids.remove(id);
            }
        };
        for id in s.conn.local_cids() {
            forget(&mut self.cids, id);
        }
        // Retired IDs whose event was not polled.
        while let Some(e) = s.conn.plain().poll_event() {
            if let Event::CidRetired(id) = e {
                forget(&mut self.cids, &id);
            }
        }
        if let Some(i) = s.initial {
            if self.initials.get(&i) == Some(&slot) {
                self.initials.remove(&i);
            }
        }
        if let Some(t) = s.token {
            if self.tokens.get(&t) == Some(&slot) {
                self.tokens.remove(&t);
            }
        }
        if s.unaccepted {
            self.unaccepted.remove(slot);
        }
        self.free.push(slot);
    }

    /// No new connections: clients that try are refused.
    pub fn close(&mut self) {
        self.closed = true;
    }

    #[cfg(test)]
    pub(crate) fn bound(&mut self, max_unaccepted: usize) {
        self.config.max_unaccepted = max_unaccepted;
    }

    /// Whether a datagram is from a client that this endpoint has no
    /// connection with: a first Initial packet, or 0-RTT ahead of it.
    pub fn is_new_client(&self, datagram: &[u8]) -> bool {
        let Ok(h) = packet::parse(datagram, cid::LEN) else {
            return false;
        };
        let to = ConnectionId::new(h.dcid);
        let known =
            to.is_some_and(|d| self.cids.contains_key(&d) || self.initials.contains_key(&d));
        matches!(h.kind, Kind::Initial | Kind::ZeroRtt) && !known
    }

    /// The connections, by slot.
    pub fn slots(&self) -> impl Iterator<Item = usize> + '_ {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|_| i))
    }
}

#[cfg(test)]
use tests::release_free_memory;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::conn::Closed;
    use crate::native::frame::code;
    use crate::native::stream::Dir;
    use crate::native::tls::tests::configs;
    use bytes::Bytes;
    use std::cell::Cell;

    const SERVER_AT: &str = "192.0.2.1:443";

    fn at(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    struct Net {
        server: Endpoint,
        client: Endpoint,
        client_at: SocketAddr,
        now: Instant,
        /// Datagrams the server answered without a connection.
        answers: usize,
        /// Rounds in which the client sent something.
        flights: usize,
    }

    impl Endpoint {
        /// Checks what is routed against the connections there are.
        pub(crate) fn audit(&self) -> Result<(), String> {
            let slot = |i: usize| self.slots.get(i).and_then(|s| s.as_ref());
            for (id, &i) in &self.cids {
                let has = match slot(i) {
                    Some(Held::Awake(s)) => s.conn.local_cids().any(|c| c == id),
                    // Not told until it is back.
                    Some(Held::Resting(_)) => true,
                    None => false,
                };
                if !has {
                    return Err(format!("{id:?} is routed to {i}, which does not have it"));
                }
            }
            for i in self.slots() {
                let Some(Held::Awake(s)) = slot(i) else {
                    continue;
                };
                for id in s.conn.local_cids() {
                    if self.cids.get(id) != Some(&i) {
                        return Err(format!("{id:?} of {i} is not routed to it"));
                    }
                }
            }
            for i in self.initials.values().chain(self.tokens.values()) {
                if slot(*i).is_none() {
                    return Err(format!("something is routed to {i}, which is gone"));
                }
            }
            let waiting = self
                .slots()
                .filter(|&i| matches!(slot(i), Some(Held::Awake(s)) if s.unaccepted));
            let waiting = waiting.count();
            if waiting != self.unaccepted.len() {
                return Err(format!("{} wait, counted {waiting}", self.unaccepted.len()));
            }
            Ok(())
        }

        /// Checks that nothing is left once the connections are gone.
        pub(crate) fn audit_empty(&self) -> Result<(), String> {
            let left = [
                self.slots().count(),
                self.cids.len(),
                self.initials.len(),
                self.tokens.len(),
                self.unaccepted.len(),
            ];
            if left != [0; 5] {
                return Err(format!(
                    "connections, IDs, first IDs, tokens, waiting: {left:?}"
                ));
            }
            Ok(())
        }
    }

    fn early_configs() -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
        let (mut sc, mut cc) = configs();
        Arc::make_mut(&mut sc).max_early_data_size = u32::MAX;
        Arc::make_mut(&mut cc).enable_early_data = true;
        (sc, cc)
    }

    fn net(tweak: impl FnOnce(&mut EndpointConfig)) -> (Net, Arc<rustls::ClientConfig>) {
        net_with(configs(), tweak)
    }

    fn net_with(
        (sc, cc): (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>),
        tweak: impl FnOnce(&mut EndpointConfig),
    ) -> (Net, Arc<rustls::ClientConfig>) {
        let mut config = EndpointConfig::new(Config::default(), Some(sc.into()), 1);
        tweak(&mut config);
        let net = Net {
            server: Endpoint::new(config),
            client: Endpoint::new(EndpointConfig::new(Config::default(), None, 2)),
            client_at: at("198.51.100.7:50000"),
            now: Instant::now(),
            answers: 0,
            flights: 0,
        };
        (net, cc)
    }

    impl Net {
        fn connect(&mut self, cc: Arc<rustls::ClientConfig>) -> usize {
            self.client
                .connect(self.now, cc, "localhost".try_into().unwrap(), at(SERVER_AT))
                .unwrap()
        }

        /// The client of the server's connection `s` has an ID in use whose
        /// token is 16 zeros, and the ones before it retired.
        fn picks_a_token_of_zeros(&mut self, s: usize) {
            let mut frame = vec![0x18, 9, 9, 8];
            frame.extend([0x77; 8]);
            frame.extend([0; 16]);
            self.server.conn(s).takes_frames(self.now, &frame);
            let mut out = vec![0; 1500];
            while self.server.poll_transmit(s, self.now, &mut out).is_some() {}
            assert_eq!(self.server.conn(s).peer_reset_token(), Some([0; 16]));
        }

        /// The server gets the first datagram of another client, with zeros
        /// behind the Initial, from `from`.
        fn first_of(&mut self, cc: &Arc<rustls::ClientConfig>, from: SocketAddr) -> Received {
            let other = self.connect(cc.clone());
            let (mut d, mut out) = (vec![0; 1400], vec![0; 1500]);
            let t = self.client.poll_transmit(other, self.now, &mut d).unwrap();
            assert!(t.len < 1384);
            self.server.handle(self.now, from, &mut d, None, &mut out)
        }

        /// Moves datagrams both ways until `done`, timers on virtual time.
        fn run(&mut self, mut done: impl FnMut(&mut Net) -> bool) {
            let start = self.now;
            let mut buf = vec![0; 65536];
            let mut answer = vec![0; 65536];
            loop {
                let mut moved = false;
                let mut sent = false;
                for slot in self.client.slots().collect::<Vec<_>>() {
                    while let Some(t) = self.client.poll_transmit(slot, self.now, &mut buf) {
                        moved = true;
                        sent = true;
                        assert_eq!(t.to, Some(at(SERVER_AT)));
                        let r = self.server.handle(
                            self.now,
                            self.client_at,
                            &mut buf[..t.len],
                            t.ecn,
                            &mut answer,
                        );
                        if let Received::Answer(n) = r {
                            self.answers += 1;
                            self.client.handle(
                                self.now,
                                at(SERVER_AT),
                                &mut answer[..n],
                                None,
                                &mut buf,
                            );
                        }
                    }
                }
                self.flights += usize::from(sent);
                for slot in self.server.slots().collect::<Vec<_>>() {
                    while let Some(t) = self.server.poll_transmit(slot, self.now, &mut buf) {
                        moved = true;
                        if t.to == Some(self.client_at) {
                            self.client.handle(
                                self.now,
                                at(SERVER_AT),
                                &mut buf[..t.len],
                                t.ecn,
                                &mut answer,
                            );
                        }
                    }
                }
                if done(self) {
                    return;
                }
                if !moved {
                    let next = self
                        .client
                        .slots()
                        .collect::<Vec<_>>()
                        .into_iter()
                        .filter_map(|s| self.client.conn(s).next_timeout())
                        .chain(
                            self.server
                                .slots()
                                .collect::<Vec<_>>()
                                .into_iter()
                                .filter_map(|s| self.server.conn(s).next_timeout()),
                        )
                        .min()
                        .expect("a timer");
                    self.now = self.now.max(next);
                    for s in self.client.slots().collect::<Vec<_>>() {
                        self.client.conn(s).on_timeout(self.now);
                    }
                    for s in self.server.slots().collect::<Vec<_>>() {
                        self.server.conn(s).on_timeout(self.now);
                    }
                }
                assert!(self.now - start < Duration::from_secs(60), "stuck");
            }
        }

        fn established(&mut self, c: usize) -> usize {
            self.run(|n| {
                let first = n.server.slots().next();
                n.client.conn(c).is_established()
                    && first.is_some_and(|s| n.server.conn(s).is_established())
            });
            self.server.slots().next().unwrap()
        }
    }

    fn events(ep: &mut Endpoint, slot: usize) -> Vec<Event> {
        std::iter::from_fn(|| ep.poll_event(slot)).collect()
    }

    impl Net {
        /// The tokens the server gives the client's connection `c` for
        /// later ones, `want` of them.
        fn new_tokens(&mut self, c: usize, want: usize) -> Vec<Vec<u8>> {
            let mut tokens = Vec::new();
            self.run(|n| {
                tokens.extend(
                    events(&mut n.client, c)
                        .into_iter()
                        .filter_map(|e| match e {
                            Event::NewToken(t) => Some(t),
                            _ => None,
                        }),
                );
                tokens.len() >= want
            });
            tokens
        }

        /// Both ends drop their connections: the next one starts from
        /// nothing but what the test carries over.
        fn forget(&mut self) {
            for s in self.client.slots().collect::<Vec<_>>() {
                self.client.remove(s);
            }
            for s in self.server.slots().collect::<Vec<_>>() {
                self.server.remove(s);
            }
        }

        /// A connection with `token` in its first packets; whether the
        /// server answered it with a Retry.
        fn retried_with(&mut self, cc: &Arc<rustls::ClientConfig>, token: Option<&[u8]>) -> bool {
            let before = self.answers;
            let c = self.connect(cc.clone());
            if let Some(t) = token {
                self.client.conn(c).set_token(t.to_vec());
            }
            let s = self.established(c);
            assert!(self.server.conn(s).path_validated());
            self.forget();
            self.answers > before
        }
    }

    thread_local! {
        /// How often the memory was asked for, and whether in vain.
        static RELEASES: Cell<usize> = const { Cell::new(0) };
        static REFUSED: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) fn release_free_memory() -> bool {
        RELEASES.set(RELEASES.get() + 1);
        !REFUSED.get()
    }

    impl Net {
        /// Time passes with nothing on the network: the server looks at its
        /// connections whenever it asked to. Returns how often it did.
        fn silence(&mut self, how_long: Duration) -> usize {
            let end = self.now + how_long;
            let mut looks = 0;
            while let Some(next) = self.server.rest_silent(self.now).filter(|t| *t <= end) {
                assert!(next > self.now, "asked for a look at once");
                (self.now, looks) = (next, looks + 1);
            }
            self.now = end;
            looks
        }

        /// A connection with a stream of each side's, both halves used, and
        /// nothing on its way or waiting for the application.
        fn settled(&mut self, cc: &Arc<rustls::ClientConfig>) -> (usize, usize, StreamId) {
            let c = self.connect(cc.clone());
            self.run(|n| n.client.conn(c).is_established());
            let id = self.client.conn(c).open(Dir::Bi).unwrap();
            let s = self.server.slots().last().unwrap();
            self.server.accepted(s);
            self.echo(c, s, id, b"hello");
            let up = self.server.conn(s).open(Dir::Uni).unwrap();
            assert!(self.server.conn(s).write(up, Bytes::from_static(b"up")));
            self.quiet(c, s);
            assert_eq!(&self.client.conn(c).read_chunk(up).unwrap()[..], b"up");
            self.quiet(c, s);
            (c, s, id)
        }

        /// `what` to the server on stream `id`, and back.
        fn echo(&mut self, c: usize, s: usize, id: StreamId, what: &'static [u8]) {
            assert!(self.client.conn(c).write(id, Bytes::from_static(what)));
            let mut back = None;
            self.run(|n| {
                events(&mut n.server, s);
                if let Some(b) = n.server.conn(s).read_chunk(id) {
                    assert!(n.server.conn(s).write(id, b));
                }
                back = back.take().or_else(|| n.client.conn(c).read_chunk(id));
                back.is_some()
            });
            assert_eq!(&back.unwrap()[..], what);
        }

        /// Runs until neither end waits for the other.
        fn quiet(&mut self, c: usize, s: usize) {
            self.run(|n| {
                events(&mut n.server, s);
                while n.server.conn(s).accept_stream().is_some() {}
                events(&mut n.client, c);
                let now = n.now;
                n.server.conn(s).can_rest(now)
            });
        }
    }

    use crate::native::stream::StreamId;

    /// A connection is put away once nobody used it between two looks, and
    /// the next datagram brings it back with its streams, its counts and its
    /// keys; a look asked for costs nothing while all are away.
    #[test]
    fn a_silent_connection_is_put_away_and_the_next_datagram_brings_it_back() {
        let (mut n, cc) = net(|_| {});
        let (c, s, id) = n.settled(&cc);
        let before = n.server.conn(s).stats();
        n.silence(REST_EVERY);
        assert!(!n.server.is_resting(s), "used a moment ago");
        assert!(n.silence(2 * REST_EVERY) <= 2);
        assert!(n.server.is_resting(s));
        assert_eq!(n.silence(Duration::from_secs(5)), 0, "nothing to look at");
        assert!(n.server.next_timeout(s).is_some_and(|t| t > n.now));
        assert!(n.server.is_resting(s), "asked for its timer in its sleep");
        n.echo(c, s, id, b"and again");
        assert!(!n.server.is_resting(s));
        let after = n.server.conn(s).stats();
        assert!(after.received_bytes > before.received_bytes);
        // Back that soon, it is left alone for longer.
        n.quiet(c, s);
        n.silence(u32::from(PATIENCE) * REST_EVERY);
        assert!(!n.server.is_resting(s), "one that comes back often");
        n.silence(2 * REST_EVERY);
        assert!(n.server.is_resting(s), "and is put away again");
        // Until it stays away for a while.
        n.silence((SOON + 1) * REST_EVERY);
        n.echo(c, s, id, b"and much later");
        n.quiet(c, s);
        n.silence(3 * REST_EVERY);
        assert!(n.server.is_resting(s), "one that is silent for long");
    }

    /// What was learned of a connection is not held against the next one in
    /// its slot.
    #[test]
    fn a_new_connection_starts_without_a_past() {
        let (mut n, cc) = net(|_| {});
        let (c, s, id) = n.settled(&cc);
        n.silence(3 * REST_EVERY);
        n.echo(c, s, id, b"soon back");
        n.quiet(c, s);
        n.silence(3 * REST_EVERY);
        assert!(!n.server.is_resting(s));
        n.forget();
        let (_, again, _) = n.settled(&cc);
        assert_eq!(again, s);
        n.silence(3 * REST_EVERY);
        assert!(n.server.is_resting(s));
    }

    /// What the connection still has to do keeps it awake: a datagram the
    /// client has not acknowledged, bytes nobody read.
    #[test]
    fn a_connection_that_waits_for_something_is_not_put_away() {
        let (mut n, cc) = net(|_| {});
        let (_, s, id) = n.settled(&cc);
        assert!(n.server.conn(s).write(id, Bytes::from_static(b"lost")));
        let now = n.now;
        assert!(!n.server.conn(s).can_rest(now), "bytes to send");
        let mut buf = vec![0; 65536];
        while n.server.poll_transmit(s, n.now, &mut buf).is_some() {}
        assert!(!n.server.conn(s).can_rest(now), "bytes to be acknowledged");
        n.silence(3 * REST_EVERY);
        assert!(!n.server.is_resting(s));
    }

    /// One whose client only shows that it is there is in use as well: put
    /// away, it would come back for each of its datagrams.
    #[test]
    fn a_connection_that_only_hears_from_its_client_is_not_put_away() {
        let (mut n, cc) = net(|_| {});
        let config = Config {
            keep_alive: Some(REST_EVERY * 7 / 10),
            ..Config::default()
        };
        n.client = Endpoint::new(EndpointConfig::new(config, None, 2));
        let (c, s, _) = n.settled(&cc);
        let (mut buf, mut answer) = (vec![0; 65536], vec![0; 65536]);
        for _ in 0..8 {
            let next = n.client.conn(c).next_timeout().unwrap();
            assert!(next < n.now + REST_EVERY);
            n.silence(next - n.now);
            assert!(!n.server.is_resting(s));
            n.client.conn(c).on_timeout(n.now);
            while let Some(t) = n.client.poll_transmit(c, n.now, &mut buf) {
                n.server
                    .handle(n.now, n.client_at, &mut buf[..t.len], t.ecn, &mut answer);
            }
            // Its acknowledgment, which may wait a little. Not through
            // `conn`, which would count as a use.
            n.now = n
                .server
                .next_timeout(s)
                .unwrap()
                .min(n.now + REST_EVERY / 10);
            n.server.in_turn(s).on_timeout(n.now);
            while let Some(t) = n.server.poll_transmit(s, n.now, &mut buf) {
                let from = at(SERVER_AT);
                n.client
                    .handle(n.now, from, &mut buf[..t.len], t.ecn, &mut answer);
            }
        }
        n.silence(2 * REST_EVERY);
        assert!(n.server.is_resting(s), "silent at last");
    }

    /// One the application has not taken yet stays for it.
    #[test]
    fn a_connection_nobody_accepted_is_not_put_away() {
        let (mut n, cc) = net(|_| {});
        let c = n.connect(cc);
        n.run(|n| n.client.conn(c).is_established());
        let s = n.server.slots().last().unwrap();
        n.quiet(c, s);
        assert_eq!(n.server.unaccepted(), 1);
        n.silence(3 * REST_EVERY);
        assert!(!n.server.is_resting(s));
        // Accepted, and used once.
        n.server.accepted(s);
        n.server.conn(s);
        n.silence(3 * REST_EVERY);
        assert!(n.server.is_resting(s));
    }

    /// A connection goes to rest while its client's first Initial may still
    /// come again: it is the connection's until then, and nobody's after,
    /// with nothing else on the network to say that the time is up.
    #[test]
    fn a_late_first_initial_finds_a_connection_at_rest() {
        for comes_again in [true, false] {
            let (mut n, cc) = net(|_| {});
            let c = n.connect(cc);
            let mut first = vec![0; 65536];
            let sent = n.client.poll_transmit(c, n.now, &mut first).unwrap();
            first.truncate(sent.len);
            let mut out = vec![0; 65536];
            let mut send_it = |n: &mut Net| {
                let copy = &mut first.clone();
                n.server.handle(n.now, n.client_at, copy, None, &mut out)
            };
            let Received::New(s) = send_it(&mut n) else {
                panic!("no connection");
            };
            n.run(|n| n.client.conn(c).is_established());
            n.server.accepted(s);
            n.quiet(c, s);
            n.silence(3 * REST_EVERY);
            assert!(n.server.is_resting(s));
            assert!(!n.server.initials.is_empty());
            if comes_again {
                assert_eq!(send_it(&mut n), Received::Conn(s));
                let slot = n.server.slot(s).unwrap();
                assert!(slot.late && slot.initial.is_some());
            }
            n.silence(LATE_INITIALS);
            assert_eq!(n.server.is_resting(s), !comes_again);
            assert!(n.server.initials.is_empty() && n.server.late_initials.is_empty());
            assert!(n.server.slot(s).unwrap().initial.is_none());
            n.server.remove(s);
            assert!(matches!(send_it(&mut n), Received::New(_)));
        }
    }

    /// The timers of a connection at rest: it is closed when its idle
    /// timeout ends, not before and not later.
    #[test]
    fn a_connection_at_rest_still_times_out() {
        let (mut n, cc) = net(|_| {});
        let (_, s, _) = n.settled(&cc);
        n.silence(3 * REST_EVERY);
        assert!(n.server.is_resting(s));
        let at = n.server.next_timeout(s).unwrap();
        assert!(at <= n.now + Config::default().idle_timeout);
        n.server.conn(s).on_timeout(at - Duration::from_millis(1));
        assert!(!n.server.conn(s).is_closed());
        n.server.conn(s).on_timeout(at);
        assert!(n.server.conn(s).is_closed());
        assert_eq!(events(&mut n.server, s), [Event::Closed(Closed::Idle)]);
    }

    /// Without an idle timeout nothing is due at rest, for however long.
    #[test]
    fn a_connection_without_an_idle_timeout_rests_without_a_timer() {
        let forever = |c: &mut EndpointConfig| c.conn.idle_timeout = Duration::ZERO;
        let (mut n, cc) = net(forever);
        let mut config = EndpointConfig::new(Config::default(), None, 2);
        forever(&mut config);
        n.client = Endpoint::new(config);
        let (c, s, id) = n.settled(&cc);
        n.silence(3 * REST_EVERY);
        assert!(n.server.is_resting(s));
        assert_eq!(n.server.next_timeout(s), None);
        n.now += Duration::from_secs(3600);
        n.echo(c, s, id, b"an hour later");
    }

    /// The keep-alive of a connection at rest is sent when it is due, and
    /// keeps the connection.
    #[test]
    fn a_connection_at_rest_is_kept_alive() {
        let every = Duration::from_secs(20);
        let (mut n, cc) = net(|c| c.conn.keep_alive = Some(every));
        let (c, s, _) = n.settled(&cc);
        // Updated by this side, which counts apart.
        assert!(n.server.conn(s).initiate_key_update());
        let up = n.server.conn(s).open(Dir::Uni).unwrap();
        assert!(n.server.conn(s).write(up, Bytes::from_static(b"up")));
        n.run(|n| n.server.conn(s).can_rest(n.now + every));
        for _ in 0..3 {
            let sent = n.server.conn(s).stats().sent_datagrams;
            n.silence((u32::from(PATIENCE) + 2) * REST_EVERY);
            assert!(n.server.is_resting(s));
            let at = n.server.next_timeout(s).unwrap();
            assert!(at > n.now && at <= n.now + every);
            assert_eq!(n.server.conn(s).own_key_updates, 1);
            n.now = at;
            n.server.conn(s).on_timeout(at);
            n.quiet(c, s);
            assert!(n.server.conn(s).stats().sent_datagrams > sent);
        }
        assert!(n.client.conn(c).is_established());
    }

    /// A client that moves while its connection is at rest is followed, and
    /// keys it updates meanwhile are taken up.
    #[test]
    fn a_connection_at_rest_wakes_for_a_new_address_and_new_keys() {
        let (mut n, cc) = net(|_| {});
        let (c, s, id) = n.settled(&cc);
        for round in 1..4 {
            n.silence((u32::from(PATIENCE) + 2) * REST_EVERY);
            assert!(n.server.is_resting(s));
            n.client_at.set_port(50_000 + round);
            assert!(n.client.conn(c).initiate_key_update());
            n.echo(c, s, id, b"from elsewhere");
            assert_eq!(n.server.conn(s).remote_addr(), Some(n.client_at));
            assert_eq!(n.server.conn(s).key_updates, u32::from(round));
            n.run(|n| {
                let later = n.now + Duration::from_secs(5);
                n.server.conn(s).can_rest(later)
            });
            // The key before stays a while, and goes without another packet.
            let now = n.now;
            assert!(!n.server.conn(s).can_rest(now));
        }
        // The reset token of the ID the client moved to and the address its
        // tokens are for, which the endpoint keeps, come along too.
        assert!(n.client.conn(c).migrate(n.now));
        n.client_at.set_port(60_000);
        n.echo(c, s, id, b"moved on purpose");
        n.run(|n| {
            let later = n.now + Duration::from_secs(5);
            n.server.conn(s).can_rest(later)
        });
        let kept = |n: &mut Net| {
            let slot = n.server.slot(s).unwrap();
            (slot.token, slot.tokens_for)
        };
        let before = kept(&mut n);
        assert!(before.0.is_some() && before.1.is_some());
        n.silence((u32::from(PATIENCE) + 2) * REST_EVERY);
        assert!(n.server.is_resting(s));
        assert_eq!(kept(&mut n), before);
    }

    /// Closing, removing and reusing the slot of a connection at rest: its
    /// IDs are no longer routed, and the slot's next connection is watched
    /// as any other.
    #[test]
    fn a_connection_at_rest_can_be_closed_and_its_slot_used_again() {
        let (mut n, cc) = net(|_| {});
        let (c, s, _) = n.settled(&cc);
        n.silence(3 * REST_EVERY);
        assert!(n.server.is_resting(s));
        n.server.conn(s).close(n.now, 7, "bye");
        n.run(|n| {
            events(&mut n.client, c).iter().any(|e| {
                matches!(e, Event::Closed(Closed::Peer { code: 7, app: true, reason }) if reason == b"bye")
            })
        });
        n.forget();
        assert!(n.server.cids.is_empty() && n.server.tokens.is_empty());
        let (_, again, _) = n.settled(&cc);
        assert_eq!(again, s);
        n.silence(3 * REST_EVERY);
        assert!(n.server.is_resting(s));
        // Removed at rest, for example by an application that let go of it.
        n.forget();
        assert!(n.server.cids.is_empty() && n.server.tokens.is_empty());
        assert_eq!(n.silence(3 * REST_EVERY), 0);
    }

    /// A client that restarted answers the server's next packets with resets
    /// (RFC 9000, 10.3): one that comes while the connection is at rest ends
    /// it, from the client's address and no other.
    #[test]
    fn a_connection_at_rest_hears_a_reset() {
        let (mut n, cc) = net(|_| {});
        let (c, s, id) = n.settled(&cc);
        // An ID the client moved to came with a token, its first one did not.
        assert!(n.client.conn(c).migrate(n.now));
        n.client_at.set_port(60_000);
        n.echo(c, s, id, b"moved on purpose");
        let later = Duration::from_secs(5);
        n.run(|n| n.server.conn(s).can_rest(n.now + later));
        let token = n.server.conn(s).peer_reset_token().unwrap();
        for (from, ends) in [(at("203.0.113.20:443"), false), (n.client_at, true)] {
            n.silence((u32::from(PATIENCE) + 2) * REST_EVERY);
            assert!(n.server.is_resting(s));
            let (mut reset, mut out) = ([0; 40], [0; 1200]);
            let written = packet::write_stateless_reset(&mut reset, 40, &token, &[0x5a; 64]);
            assert_eq!(written, Some(40));
            n.server.handle(n.now, from, &mut reset, None, &mut out);
            assert_eq!(n.server.conn(s).has_ended(), ends);
        }
        assert!(events(&mut n.server, s).contains(&Event::Closed(Closed::Reset)));
    }

    /// The memory of connections put away is asked back for once: when
    /// every connection is at rest, or many are. Refused, it is asked for
    /// again after the next look.
    #[test]
    fn what_connections_at_rest_free_is_given_back_once() {
        let (mut n, cc) = net(|_| {});
        let ids: Vec<_> = (0..2).map(|_| n.settled(&cc)).collect();
        REFUSED.set(true);
        n.silence(3 * REST_EVERY);
        assert!(ids.iter().all(|&(_, s, _)| n.server.is_resting(s)));
        assert!(RELEASES.get() >= 2, "again");
        REFUSED.set(false);
        RELEASES.set(0);
        n.silence(REST_EVERY);
        assert_eq!(RELEASES.get(), 1);
        // Only their clients' first connection IDs run out.
        assert_eq!(n.silence(20 * REST_EVERY), 1);
        assert_eq!(RELEASES.get(), 1);

        // One comes back and stays busy, others come and go: what they free
        // is little, until they are many.
        let (_, busy, _) = ids[0];
        n.server.rests.unreleased = RELEASE_AFTER - 2;
        for released in [1, 2] {
            n.server.conn(ids[1].1);
            while !n.server.is_resting(ids[1].1) {
                n.server.conn(busy);
                n.silence(REST_EVERY / 2);
            }
            assert!(!n.server.is_resting(busy));
            assert_eq!(RELEASES.get(), released);
        }
    }

    /// Connections with a request now and then come back in the blocks the
    /// ones before them left, so nothing is given back meanwhile; once none
    /// comes, those blocks go too, and nobody looks any more.
    #[test]
    fn blocks_go_from_one_connection_to_the_next_until_none_comes_back() {
        let (mut n, cc) = net(|_| {});
        let ids: Vec<_> = (0..12).map(|_| n.settled(&cc)).collect();
        n.silence(20 * REST_EVERY);
        assert!(ids.iter().all(|&(_, s, _)| n.server.is_resting(s)));
        assert!(n.server.rests.is_done(), "no one came back yet");
        for turn in 0..3 {
            for &(_, s, _) in &ids {
                assert!(n.server.is_resting(s));
                let spare = n.server.rests.spares.len();
                n.server.conn(s);
                assert_eq!(n.server.rests.spares.len(), spare.saturating_sub(1));
                n.silence(REST_EVERY);
                if turn > 0 {
                    assert_eq!((spare, n.server.rests.unreleased), (1, 0));
                }
            }
            RELEASES.set(0);
        }
        n.silence(3 * REST_EVERY);
        assert!(ids.iter().all(|&(_, s, _)| n.server.is_resting(s)));
        assert!(n.server.rests.is_done());
        assert_eq!(RELEASES.get(), 1);
        assert_eq!(n.silence(20 * REST_EVERY), 0);
        for (c, s, id) in ids {
            n.echo(c, s, id, b"and nothing was mixed up");
        }
    }

    /// Many that fall silent together are put away a few at a time, each
    /// once, and none is forgotten.
    #[test]
    fn a_crowd_is_put_away_a_few_at_a_time() {
        let (mut n, cc) = net(|_| {});
        let crowd: Vec<usize> = (0..2 * REST_BATCH + 5)
            .map(|_| {
                let (c, s, _) = n.settled(&cc);
                // Its acknowledgements are done: the client is not needed.
                n.client.remove(c);
                s
            })
            .collect();
        let away = |n: &Net| crowd.iter().filter(|s| n.server.is_resting(**s)).count();
        let mut at_once = 0;
        while let Some(next) = n.server.rest_silent(n.now) {
            n.now = n.now.max(next);
            let before = away(&n);
            n.server.rest_silent(n.now);
            at_once = at_once.max(away(&n) - before);
        }
        assert_eq!(away(&n), crowd.len());
        assert_eq!(at_once, REST_BATCH);
    }

    /// A server under load sends clients it does not know a Retry first.
    /// One that comes back with a token from its last connection is known:
    /// no Retry. The token is good once, from the IP address it was given
    /// to (whatever the port), and for a while.
    #[test]
    fn a_token_from_the_last_connection_spares_the_retry_once() {
        let (mut n, cc) = net(|c| {
            c.retry_above = 0;
            c.new_token_lifetime = Duration::from_secs(600);
        });
        let c = n.connect(cc.clone());
        n.established(c);
        assert_eq!(n.answers, 1, "a Retry for the unknown client");
        let tokens = n.new_tokens(c, 2);
        assert_eq!(tokens.len(), 2);
        assert_ne!(tokens[0], tokens[1]);
        assert!(tokens.iter().all(|t| t.len() == token::ADDRESS_TOKEN));
        let more = n.new_tokens(c, 0);
        assert!(more.is_empty(), "two tokens and no more");
        n.forget();

        assert!(n.retried_with(&cc, None));
        assert!(!n.retried_with(&cc, Some(&tokens[0])), "known by its token");
        assert!(
            n.retried_with(&cc, Some(&tokens[0])),
            "a token is good once"
        );
        // Not what a server would have given: taken for no token at all.
        assert!(n.retried_with(&cc, Some(&[7; token::ADDRESS_TOKEN])));
        assert!(n.retried_with(&cc, Some(b"x")));
        // The other token: not from another host, and that try did not
        // use it up; from another port of ours it is good.
        let home = n.client_at;
        n.client_at = at("198.51.100.8:50000");
        assert!(n.retried_with(&cc, Some(&tokens[1])));
        n.client_at = SocketAddr::new(home.ip(), 61000);
        assert!(!n.retried_with(&cc, Some(&tokens[1])));
        n.client_at = home;

        // Each connection brought new ones; they age.
        let c = n.connect(cc.clone());
        n.established(c);
        let tokens = n.new_tokens(c, 2);
        n.forget();
        n.now += Duration::from_secs(599);
        assert!(!n.retried_with(&cc, Some(&tokens[0])));
        n.now += Duration::from_secs(2);
        assert!(n.retried_with(&cc, Some(&tokens[1])), "too old");
    }

    /// Tokens are bound to the client's IP address: one that moved to
    /// another, once the server validated the new path, gets tokens good
    /// there. A new port at the same address brings none.
    #[test]
    fn a_client_that_moves_gets_tokens_for_its_new_address() {
        let (mut n, cc) = net(|c| c.new_token_lifetime = Duration::from_secs(600));
        let c = n.connect(cc);
        n.established(c);
        let first = n.new_tokens(c, 2);
        assert_eq!(first.len(), 2);
        let send = |n: &mut Net| {
            let conn = n.client.conn(c);
            let id = conn.open(Dir::Bi).unwrap();
            assert!(conn.write(id, Bytes::from_static(b"x")));
        };
        // Another port, same address: nothing new.
        n.client_at = at("198.51.100.7:50001");
        send(&mut n);
        assert!(n.new_tokens(c, 0).is_empty());
        // Another address.
        n.client_at = at("203.0.113.9:40000");
        send(&mut n);
        let moved = n.new_tokens(c, 2);
        assert_eq!(moved.len(), 2);
        let s = n.server.slots().next().unwrap();
        assert_eq!(n.server.conn(s).remote_addr(), Some(n.client_at));
        let key = &n.server.config.token_key;
        let clock = token_clock(n.now);
        for t in &moved {
            assert!(key.open_address(t, &[203, 0, 113, 9], clock, 600).is_some());
        }
        assert!(key
            .open_address(&first[0], &[203, 0, 113, 9], clock, 600)
            .is_none());
    }

    /// A server may send three times what it received until it knows the
    /// client's address is its own. A certificate too long for that costs
    /// a round trip, which a token from the last connection saves: the
    /// address is known from the first packet.
    #[test]
    fn a_token_saves_a_long_certificate_its_extra_round_trip() {
        use crate::native::tls::tests::configs_with;

        let mut names = vec!["localhost".to_string()];
        names.extend((0..100).map(|i| format!("a-long-name-of-a-host-{i:04}.example.com")));
        let ring = Arc::new(crate::config::ring_provider());
        let (mut n, cc) = net_with(configs_with(ring, &names), |_| {});
        // Full handshakes each time: a resumed one sends no certificate.
        let mut full = (*cc).clone();
        full.resumption = rustls::client::Resumption::disabled();
        let cc = Arc::new(full);

        let c = n.connect(cc.clone());
        n.established(c);
        assert_eq!(n.flights, 3, "the client had to send three times");
        let tokens = n.new_tokens(c, 2);
        n.forget();

        n.flights = 0;
        let c = n.connect(cc.clone());
        n.client.conn(c).set_token(tokens[0].clone());
        n.established(c);
        assert_eq!(n.flights, 2, "with a token, twice");
        n.forget();

        // And not for a token already used.
        n.flights = 0;
        let c = n.connect(cc);
        n.client.conn(c).set_token(tokens[0].clone());
        n.established(c);
        assert_eq!(n.flights, 3);
    }

    #[test]
    fn a_server_told_to_gives_no_tokens() {
        let (mut n, cc) = net(|c| c.new_tokens = 0);
        let c = n.connect(cc);
        let s = n.established(c);
        n.run(|n| n.client.conn(c).cids_wanted() == 0 && n.server.conn(s).cids_wanted() == 0);
        n.now += Duration::from_secs(1);
        n.run(|_| true);
        assert!(!events(&mut n.client, c)
            .iter()
            .any(|e| matches!(e, Event::NewToken(_))));
    }

    #[test]
    fn a_connection_is_made_routed_and_given_spare_ids() {
        let (mut n, cc) = net(|_| {});
        let c = n.connect(cc);
        let s = n.established(c);
        assert_eq!(n.server.unaccepted(), 1);
        n.server.accepted(s);
        assert_eq!(n.server.unaccepted(), 0);
        // Each side's spare IDs reached the other and are routed.
        n.run(|n| n.client.conn(c).cids_wanted() == 0 && n.server.conn(s).cids_wanted() == 0);
        assert_eq!(n.server.conn(s).local_cids().count(), 5);
        for id in n.server.conn(s).local_cids().copied().collect::<Vec<_>>() {
            assert_eq!(n.server.cids.get(&id), Some(&s));
            assert_eq!(cid::home_of(&id), Some(n.server.config.home));
        }
        // The client's first Destination Connection ID is routed for some
        // seconds more: 0-RTT packets still on their way carry it.
        assert!(events(&mut n.server, s).contains(&Event::Connected));
        assert_eq!(n.server.initials.len(), 1);
        // A stream.
        let id = n.client.conn(c).open(Dir::Uni).unwrap();
        n.client
            .conn(c)
            .write(id, Bytes::from_static(b"over the endpoint"));
        n.client.conn(c).finish(id);
        let mut got = Vec::new();
        n.run(|n| {
            while n.server.conn(s).accept_stream().is_some() {}
            n.server.conn(s).read(id, |b| got.extend_from_slice(b));
            got.len() == 17
        });
        assert_eq!(got, b"over the endpoint");
        assert_eq!(n.answers, 0);
        n.now += LATE_INITIALS;
        let id = n.client.conn(c).open(Dir::Uni).unwrap();
        n.client.conn(c).finish(id);
        n.run(|n| n.server.initials.is_empty());
    }

    #[test]
    fn past_the_retry_bound_clients_are_sent_back_with_a_token() {
        let (mut n, cc) = net(|c| c.retry_above = 0);
        let c = n.connect(cc);
        let s = n.established(c);
        assert_eq!(n.answers, 1);
        assert!(n.server.conn(s).path_validated());
        // A token from another address is no good.
        let key = &n.server.config.token_key;
        let odcid = ConnectionId::new(&[3; 8]).unwrap();
        let token = key.retry_token(
            Bound::to(&n.client_at).ip_and_port(),
            &odcid,
            token_clock(n.now),
        );
        assert!(key
            .validate_retry(
                &token,
                Bound::to(&at("203.0.113.1:1")).ip_and_port(),
                token_clock(n.now),
                15
            )
            .is_none());
    }

    /// With X25519MLKEM768 a ClientHello is two Initial datagrams with the
    /// same connection IDs: one connection, the second routed to it, and
    /// nothing answered without one.
    #[test]
    fn a_client_hello_of_two_datagrams_makes_one_connection() {
        use crate::native::tls::tests::post_quantum_configs;

        let (mut n, cc) = net_with(post_quantum_configs(), |_| {});
        let c = n.connect(cc);
        let s = n.established(c);
        assert_eq!(n.server.slots().count(), 1);
        assert_eq!(n.server.unaccepted(), 1);
        assert_eq!(n.answers, 0);
        let group = Some(rustls::NamedGroup::X25519MLKEM768);
        assert_eq!(n.server.conn(s).key_exchange(), group);
        assert_eq!(n.client.conn(c).key_exchange(), group);
    }

    /// Sent back with a Retry, the client sends both halves of its
    /// ClientHello again with the token, and the server takes them as one
    /// connection from an address it has validated.
    #[test]
    fn a_client_hello_of_two_datagrams_comes_back_after_a_retry() {
        use crate::native::tls::tests::post_quantum_configs;

        let (mut n, cc) = net_with(post_quantum_configs(), |c| c.retry_above = 0);
        let c = n.connect(cc);
        let s = n.established(c);
        assert_eq!(n.server.slots().count(), 1);
        assert!(n.server.conn(s).path_validated());
        assert_eq!(
            n.server.conn(s).key_exchange(),
            Some(rustls::NamedGroup::X25519MLKEM768)
        );
        // One Retry for each half that came without a token.
        assert!((1..=2).contains(&n.answers), "{}", n.answers);
    }

    #[test]
    fn past_the_unaccepted_bound_or_once_closed_clients_are_refused() {
        for max in [Some(0), None] {
            let (mut n, cc) = net(|c| {
                if let Some(m) = max {
                    c.max_unaccepted = m;
                }
            });
            if max.is_none() {
                n.server.close();
            }
            let c = n.connect(cc);
            n.run(|n| n.client.conn(c).has_ended());
            assert_eq!(n.server.slots().count(), 0);
            let refused = events(&mut n.client, c).into_iter().any(|e| {
                matches!(e, Event::Closed(Closed::Peer { code: x, .. }) if x == code::CONNECTION_REFUSED)
            });
            assert!(refused);
        }
    }

    /// One client opens connection after connection and finishes none, past
    /// the number of places. Another client still gets one, and keeps it
    /// until its handshake is done. The first gets one, too, once those it
    /// has had their time.
    #[test]
    fn who_opens_many_connections_keeps_out_only_itself() {
        let (mut n, cc) = net(|c| {
            c.max_unaccepted = 8;
            c.retry_above = usize::MAX;
        });
        let mut flood = Endpoint::new(EndpointConfig::new(Config::default(), None, 3));
        let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
        let config = cc.clone();
        let mut port = 1024;
        // How many of 20 more got a place.
        let mut open = |n: &mut Net| {
            let mut new = 0;
            for _ in 0..20 {
                port += 1;
                // The same network, whatever the address in it.
                let from = format!("[2001:db8::{port:x}]:{port}").parse().unwrap();
                let name = "localhost".try_into().unwrap();
                let c = flood.connect(n.now, config.clone(), name, at(SERVER_AT));
                let t = flood.poll_transmit(c.unwrap(), n.now, &mut buf).unwrap();
                let d = &mut buf[..t.len];
                let r = n.server.handle(n.now, from, d, None, &mut out);
                new += usize::from(matches!(r, Received::New(_)));
            }
            new
        };
        assert_eq!(open(&mut n), 8);
        let c = n.connect(cc);
        let mut server = None;
        n.run(|n| {
            assert_eq!(open(n), 0);
            let slots = n.server.slots().collect::<Vec<_>>();
            let mut slots = slots.into_iter();
            server = slots.find(|&s| n.server.conn(s).is_established());
            n.client.conn(c).has_ended() || server.is_some()
        });
        assert!(n.client.conn(c).is_established());
        let theirs = n.server.conn(server.unwrap()).remote_addr();
        assert_eq!(theirs, Some(n.client_at));
        n.now += crate::native::waiting::PATIENCE;
        assert_eq!(open(&mut n), 7);
        assert_eq!(n.server.unaccepted(), 8);
        // Those that lost their place are over as soon as they said so.
        n.now += Duration::from_millis(1);
        let mut left = 0;
        for s in n.server.slots().collect::<Vec<_>>() {
            let conn = n.server.conn(s);
            if conn.next_timeout().is_some_and(|t| t <= n.now) {
                conn.on_timeout(n.now);
            }
            left += usize::from(!conn.has_ended());
        }
        assert_eq!(left, 8);
    }

    /// Connections that finished their handshake and are not taken make room
    /// too, and those that are over before all others.
    #[test]
    fn connections_no_one_takes_give_way() {
        let (mut n, cc) = net(|c| {
            c.max_unaccepted = 2;
            c.retry_above = usize::MAX;
        });
        let mut slots = Vec::new();
        for _ in 0..2 {
            let c = n.connect(cc.clone());
            n.run(|n| {
                let new = n.server.slots().find(|s| !slots.contains(s));
                let new = new.filter(|&s| n.server.conn(s).is_established());
                slots.extend(new);
                new.is_some() && n.client.conn(c).is_established()
            });
        }
        let mut other = Endpoint::new(EndpointConfig::new(Config::default(), None, 3));
        let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
        let mut gets_a_place = |n: &mut Net, from: &str| {
            let name = "localhost".try_into().unwrap();
            let c = other.connect(n.now, cc.clone(), name, at(SERVER_AT));
            let t = other.poll_transmit(c.unwrap(), n.now, &mut buf).unwrap();
            let d = &mut buf[..t.len];
            let r = n.server.handle(n.now, at(from), d, None, &mut out);
            matches!(r, Received::New(_))
        };
        assert!(gets_a_place(&mut n, "203.0.113.1:1"));
        // The one that would have been taken last.
        assert!(n.server.conn(slots[0]).is_established());
        assert!(n.server.conn(slots[1]).has_ended());
        assert_eq!(n.server.evicted(), Some(slots[1]));
        assert_eq!(n.server.unaccepted(), 2);
        // One each now.
        assert!(!gets_a_place(&mut n, "198.51.100.1:1"));
        n.server.conn(slots[0]).close(n.now, 0, "");
        n.now += Duration::from_millis(10);
        assert!(gets_a_place(&mut n, "198.51.100.1:1"));
        assert_eq!(n.server.unaccepted(), 2);
    }

    /// Whoever loses its place is told, by a server that serves timers before
    /// it sends too, and is forgotten once it was.
    #[test]
    fn a_client_that_gives_way_hears_so() {
        let (mut n, cc) = net(|c| {
            c.max_unaccepted = 1;
            c.retry_above = usize::MAX;
        });
        let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
        let mut other = Endpoint::new(EndpointConfig::new(Config::default(), None, 3));
        let c = n.connect(cc.clone());
        n.run(|n| n.client.conn(c).is_established());
        n.now += crate::native::waiting::PATIENCE;
        let c2 = other.connect(n.now, cc, "localhost".try_into().unwrap(), at(SERVER_AT));
        let t = other.poll_transmit(c2.unwrap(), n.now, &mut buf).unwrap();
        let from = at("203.0.113.1:1");
        let r = n
            .server
            .handle(n.now, from, &mut buf[..t.len], None, &mut out);
        assert!(matches!(r, Received::New(_)), "{r:?}");
        let old = n.server.evicted().unwrap();
        n.server.conn(old).on_timeout(n.now);
        while let Some(t) = n.server.poll_transmit(old, n.now, &mut buf) {
            let d = &mut buf[..t.len];
            n.client.handle(n.now, at(SERVER_AT), d, t.ecn, &mut out);
        }
        assert!(events(&mut n.client, c).into_iter().any(|e| matches!(
            e,
            Event::Closed(Closed::Peer { code, .. }) if code == code::CONNECTION_REFUSED
        )));
        n.server.conn(old).on_timeout(n.now);
        assert!(n.server.conn(old).is_closed());
    }

    /// Clients that close in their first packet hold no place at all.
    #[test]
    fn connections_that_failed_at_once_take_no_place() {
        let (mut n, cc) = net(|c| {
            c.max_unaccepted = 4;
            c.retry_above = usize::MAX;
        });
        let mut other = Endpoint::new(EndpointConfig::new(Config::default(), None, 3));
        let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
        for port in 1..=4 {
            let name = "localhost".try_into().unwrap();
            let c = other.connect(n.now, cc.clone(), name, at(SERVER_AT));
            let c = c.unwrap();
            other.conn(c).close(n.now, 0, "");
            let t = other.poll_transmit(c, n.now, &mut buf).unwrap();
            let from = at(&format!("203.0.113.66:{port}"));
            let d = &mut buf[..t.len];
            let r = n.server.handle(n.now, from, d, None, &mut out);
            assert!(!matches!(r, Received::New(_)), "{r:?}");
            assert_eq!(n.server.unaccepted(), 0);
        }
    }

    /// A client whose address is not known to be its own costs no one their
    /// place, even one from elsewhere: it gets a Retry.
    #[test]
    fn a_forged_address_takes_no_place() {
        let (mut n, cc) = net(|c| {
            c.max_unaccepted = 4;
            c.retry_above = 4;
        });
        let mut other = Endpoint::new(EndpointConfig::new(Config::default(), None, 3));
        let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
        let mut first_packet = |n: &mut Net, from: &str| {
            let name = "localhost".try_into().unwrap();
            let c = other.connect(n.now, cc.clone(), name, at(SERVER_AT));
            let t = other.poll_transmit(c.unwrap(), n.now, &mut buf).unwrap();
            let r = n
                .server
                .handle(n.now, at(from), &mut buf[..t.len], None, &mut out);
            (r, out[0])
        };
        for port in 1..=4 {
            let (r, _) = first_packet(&mut n, &format!("203.0.113.66:{port}"));
            assert!(matches!(r, Received::New(_)), "{r:?}");
        }
        let (r, first) = first_packet(&mut n, "198.51.100.1:1");
        assert!(matches!(r, Received::Answer(_)), "{r:?}");
        assert_eq!(first & 0xf0, 0xf0, "not a Retry");
        let slots = n.server.slots().collect::<Vec<_>>();
        assert_eq!(slots.len(), 4);
        assert!(slots.iter().all(|&s| !n.server.conn(s).has_ended()));
        // One that answers it gets a place.
        let c = n.connect(cc.clone());
        n.run(|n| n.client.conn(c).is_established() || n.client.conn(c).has_ended());
        assert!(n.client.conn(c).is_established());
        assert_eq!(n.answers, 1);
    }

    #[test]
    fn an_unknown_version_is_answered_with_the_one_spoken() {
        let (mut n, _) = net(|_| {});
        let mut d = vec![0; 1200];
        d[0] = 0xc0;
        d[1..5].copy_from_slice(&0x1a2a_3a4au32.to_be_bytes());
        d[5] = 8;
        d[6..14].copy_from_slice(&[4; 8]);
        d[14] = 8;
        d[15..23].copy_from_slice(&[5; 8]);
        let mut out = vec![0; 1500];
        let Received::Answer(len) = n.server.handle(n.now, n.client_at, &mut d, None, &mut out)
        else {
            panic!("no answer");
        };
        let h = packet::parse(&out[..len], 8).unwrap();
        assert_eq!(h.kind, Kind::VersionNegotiation);
        assert_eq!(h.dcid, &[5; 8]);
        assert_eq!(
            packet::negotiated_versions(&out[..len], &h),
            Some(vec![packet::V1])
        );
        // Too small to be a client's Initial: no answer.
        assert_eq!(
            n.server
                .handle(n.now, n.client_at, &mut d[..1100], None, &mut out),
            Received::Dropped
        );
        // Nor from an endpoint that takes no connections.
        assert_eq!(
            n.client
                .handle(n.now, at(SERVER_AT), &mut d, None, &mut out),
            Received::Dropped
        );
    }

    /// What a server drops without a word though it is long enough: RFC
    /// 9000, 5.2.2 (packets of no connection), 6.1 (an answer to version
    /// negotiation) and 7.2 (a first connection ID below 8 bytes).
    #[test]
    fn a_server_answers_nothing_that_starts_no_connection() {
        let (mut n, cc) = net(|_| {});
        let mut out = vec![0; 1500];
        for (what, start) in [
            ("version negotiation", [0xc0, 0, 0, 0, 0]),
            ("0-RTT", [0xd0, 0, 0, 0, 1]),
            ("Handshake", [0xe0, 0, 0, 0, 1]),
            ("Retry", [0xf0, 0, 0, 0, 1]),
        ] {
            let mut d = vec![0x5a; 1200];
            d[..5].copy_from_slice(&start);
            d[5] = 8;
            d[14] = 8;
            // The length of the rest, for the packets that have one.
            d[23..25].copy_from_slice(&(0x4000_u16 | 1175).to_be_bytes());
            assert!(packet::parse(&d, cid::LEN).is_ok(), "{what}");
            let r = n.server.handle(n.now, n.client_at, &mut d, None, &mut out);
            assert_eq!(r, Received::Dropped, "{what}");
        }
        // A client's Initial like any other but for the length of its ID, or
        // of its datagram (RFC 9000, 14.1): also where it would only get a
        // Retry or a refusal, for its address may be somebody else's.
        for (retry_above, close) in [(64, false), (0, false), (0, true)] {
            let (mut n, _) = net(|c| c.retry_above = retry_above);
            if close {
                n.server.close();
            }
            for (len, size, taken) in [(7, 1200, false), (8, 1199, false), (8, 1200, true)] {
                let mut client = Connection::connect(
                    cc.clone(),
                    Config::default(),
                    "localhost".try_into().unwrap(),
                    ConnectionId::new(&[1; 8]).unwrap(),
                    ConnectionId::new(&vec![7; len]).unwrap(),
                    n.now,
                )
                .unwrap();
                let mut d = vec![0; size];
                assert_eq!(client.poll_transmit(n.now, &mut d), Some(size));
                let r = n.server.handle(n.now, n.client_at, &mut d, None, &mut out);
                assert_eq!(r != Received::Dropped, taken, "{len}, {size}: {r:?}");
                let answered = matches!(r, Received::Answer(_));
                assert_eq!(answered, taken && retry_above == 0, "{r:?}");
            }
        }
    }

    /// RFC 8999, 5.1 and 6, and RFC 9000, 17.2: other versions may have
    /// connection IDs of up to 255 bytes, and version negotiation gives
    /// them back.
    #[test]
    fn version_negotiation_gives_long_ids_back() {
        let (mut n, _) = net(|_| {});
        let mut d = vec![0x5a; 1200];
        d[..6].copy_from_slice(&[0xc0, 0x1a, 0x2a, 0x3a, 0x4a, 255]);
        d[6..261].fill(3);
        d[261] = 30;
        d[262..292].fill(4);
        let mut out = vec![0; 1500];
        let r = n.server.handle(n.now, n.client_at, &mut d, None, &mut out);
        let Received::Answer(len) = r else {
            panic!("{r:?}");
        };
        let h = packet::parse(&out[..len], cid::LEN).unwrap();
        assert_eq!(h.kind, Kind::VersionNegotiation);
        assert_eq!((h.dcid, h.scid), (&[4; 30][..], &[3; 255][..]));
    }

    /// RFC 9000, 10.3: a stateless reset may have a long header, of any
    /// version, and comes with an ID this endpoint need not know.
    #[test]
    fn a_reset_with_a_long_header_finds_its_connection() {
        for first in [
            [0xc0, 0, 0, 0, 1, 8],
            [0xe0, 0, 0, 0, 1, 8],
            [0x9a, 1, 2, 3, 4, 8],
            // Not a packet at all: an ID of 255 bytes.
            [0xe0, 0, 0, 0, 1, 255],
        ] {
            let (mut n, cc) = net(|_| {});
            let c = n.connect(cc);
            n.established(c);
            n.run(|n| n.client.conn(c).peer_reset_token().is_some());
            events(&mut n.client, c);
            let mut d = [0x5a; 60];
            d[..6].copy_from_slice(&first);
            let mut out = vec![0; 1500];
            let r = n
                .client
                .handle(n.now, at(SERVER_AT), &mut d.clone(), None, &mut out);
            assert_eq!(r, Received::Dropped);
            d[44..].copy_from_slice(&n.client.conn(c).peer_reset_token().unwrap());
            let r = n
                .client
                .handle(n.now, at(SERVER_AT), &mut d.clone(), None, &mut out);
            assert_eq!(r, Received::Conn(c), "{first:x?}");
            assert_eq!(events(&mut n.client, c), [Event::Closed(Closed::Reset)]);
            // Again, for a connection that is over: not answered.
            let r = n
                .client
                .handle(n.now, at(SERVER_AT), &mut d, None, &mut out);
            assert_eq!(r, Received::Dropped);
        }
    }

    /// RFC 9000, 10.3.1: a datagram is held against the tokens of the
    /// address it came from. A client picks the tokens of its own IDs: with
    /// one of zeros it took the first Initial of every client that fills up
    /// its datagram with them behind the packet, and went on doing so for as
    /// long as its connection, over by then, was held.
    #[test]
    fn a_reset_token_catches_nothing_from_another_address() {
        let (mut n, cc) = net(|_| {});
        let c = n.connect(cc.clone());
        let s = n.established(c);
        n.picks_a_token_of_zeros(s);
        let other = at("203.0.113.20:443");
        assert!(matches!(n.first_of(&cc, other), Received::New(_)));
        assert!(!n.server.conn(s).has_ended());
        // The same for a connection that is over.
        let now = n.now;
        n.server.conn(s).close(now, 0, b"");
        assert!(matches!(n.first_of(&cc, other), Received::New(_)));
    }

    /// Nor from an address that the connection's peer only claimed: a
    /// client that forges the source of a packet, of its first one with
    /// early data behind it or of a later one, has the path lead there.
    #[test]
    fn a_reset_token_catches_nothing_from_a_claimed_address() {
        let victim = at("203.0.113.20:443");
        for moved in [false, true] {
            let (mut n, cc) = net(|_| {});
            let s = if moved {
                let c = n.connect(cc.clone());
                let s = n.established(c);
                n.run(|n| n.client.conn(c).cids_wanted() == 0);
                n.picks_a_token_of_zeros(s);
                let id = n.client.conn(c).open(Dir::Uni).unwrap();
                let (mut d, mut out) = (vec![0; 1500], vec![0; 1500]);
                for _ in 0..4 {
                    assert!(n.client.conn(c).write(id, Bytes::from_static(b"x")));
                    while let Some(t) = n.client.poll_transmit(c, n.now, &mut d) {
                        let d = &mut d[..t.len];
                        n.server.handle(n.now, victim, d, None, &mut out);
                    }
                }
                s
            } else {
                let Received::New(s) = n.first_of(&cc, victim) else {
                    panic!("a first Initial");
                };
                n.picks_a_token_of_zeros(s);
                s
            };
            assert_eq!(n.server.conn(s).remote_addr(), Some(victim));
            let r = n.first_of(&cc, victim);
            assert!(matches!(r, Received::New(_)), "moved: {moved}, {r:?}");
            assert!(!n.server.conn(s).has_ended());
        }
    }

    #[test]
    fn a_lost_connection_is_reset_and_the_client_hears_it() {
        let (mut n, cc) = net(|_| {});
        let c = n.connect(cc);
        let s = n.established(c);
        n.run(|n| n.client.conn(c).cids_wanted() == 0 && n.server.conn(s).cids_wanted() == 0);
        while n.client.poll_event(c).is_some() {}
        // The server forgets it (a restart would too).
        n.server.remove(s);
        assert!(n.server.cids.is_empty());
        let id = n.client.conn(c).open(Dir::Uni).unwrap();
        n.client
            .conn(c)
            .write(id, Bytes::from_static(b"still there?"));
        n.run(|n| n.client.conn(c).has_ended());
        assert_eq!(events(&mut n.client, c), [Event::Closed(Closed::Reset)]);
        assert!(n.answers >= 1);
        // Not for an ID that is not laid out as ours, and not twice
        // within the interval.
        let mut out = vec![0; 1500];
        n.now += Duration::from_secs(1);
        let mut d = vec![0x40; 1200];
        d[1..9].copy_from_slice(&cid::issue(n.server.config.home, [7; 8]));
        let mut other = d.clone();
        other[1] ^= 0xc0;
        assert_eq!(cid::home_of(&other[1..9]), None);
        assert_eq!(
            n.server
                .handle(n.now, n.client_at, &mut other, None, &mut out),
            Received::Dropped
        );
        // Like a small packet, and smaller than what drew it: one too short
        // for that draws none, and does not use up the interval.
        let shortest = packet::MIN_STATELESS_RESET;
        for (size, most) in [(1200, 64), (60, 59), (shortest + 1, shortest)] {
            n.now += Duration::from_secs(1);
            let mut ask = |size: usize| {
                n.server
                    .handle(n.now, n.client_at, &mut d.clone()[..size], None, &mut out)
            };
            assert_eq!(ask(shortest), Received::Dropped);
            let r = ask(size);
            assert!(matches!(r, Received::Answer(n) if n <= most), "{r:?}");
        }
        assert_eq!(
            n.server.handle(n.now, n.client_at, &mut d, None, &mut out),
            Received::Dropped
        );
    }

    #[test]
    fn a_client_that_moves_is_routed_by_its_new_id() {
        let (mut n, cc) = net(|_| {});
        let c = n.connect(cc);
        let s = n.established(c);
        n.run(|n| n.client.conn(c).cids_wanted() == 0 && n.server.conn(s).cids_wanted() == 0);
        let now = n.now;
        assert!(n.client.conn(c).migrate(now));
        n.client_at = at("203.0.113.9:4433");
        let id = n.client.conn(c).open(Dir::Uni).unwrap();
        n.client.conn(c).write(id, Bytes::from(vec![1; 100_000]));
        n.client.conn(c).finish(id);
        let mut got = 0;
        n.run(|n| {
            while n.server.conn(s).accept_stream().is_some() {}
            n.server.conn(s).read(id, |b| got += b.len());
            got == 100_000 && n.client.conn(c).path_validated() && n.server.conn(s).path_validated()
        });
        assert_eq!(n.server.conn(s).remote_addr(), Some(n.client_at));
        assert_eq!(n.answers, 0);
        // The retired ID is no longer routed.
        while n.server.poll_event(s).is_some() {}
        while n.client.poll_event(c).is_some() {}
        n.server.audit().unwrap();
        n.client.audit().unwrap();
        assert_eq!(n.client.tokens.len(), 1);
        assert_eq!(n.server.late_initials.len(), 1);
        // Nothing routes to what is gone.
        n.forget();
        n.server.audit_empty().unwrap();
        n.client.audit_empty().unwrap();
    }

    /// RFC 9000, 8.1.3 and 8.1.4: tokens for a new address wait until that is
    /// proven, and there are no more of them than the client takes.
    #[test]
    fn tokens_wait_for_the_address_and_for_the_client() {
        let (mut n, cc) = net(|_| {});
        let c = n.connect(cc);
        let s = n.established(c);
        n.new_tokens(c, 2);
        n.run(|n| n.server.conn(s).tokens_outstanding() == 0);
        let (old, new) = (n.client_at, at("203.0.113.9:4433"));
        let given = |n: &mut Net| n.server.slot(s).unwrap().tokens_for;
        assert_eq!(given(&mut n), Some(old.ip()));
        n.client_at = new;
        let id = n.client.conn(c).open(Dir::Uni).unwrap();
        n.client.conn(c).write(id, Bytes::from_static(b"x"));
        n.run(|n| {
            let proven = n.server.conn(s).path_validated();
            let to = n.server.conn(s).remote_addr();
            assert!(proven || given(n) == Some(old.ip()));
            proven && to == Some(new)
        });
        assert_eq!(n.new_tokens(c, 2).len(), 2);
        assert_eq!(given(&mut n), Some(new.ip()));
        // One that acknowledges none gets no more.
        for _ in 0..TOKENS_OUTSTANDING {
            n.server.conn(s).send_new_token(vec![7; 60]);
        }
        n.server.slot(s).unwrap().tokens_for = None;
        n.server.after(s, n.now);
        assert_eq!(given(&mut n), None);
    }

    /// QUIC v2 is not spoken: a client that starts with it is told so (RFC
    /// 9000, 6.1), and no connection is made.
    #[test]
    fn a_version_2_initial_is_answered_with_the_version_spoken() {
        let (mut n, _) = net(|_| {});
        let mut d = vec![0; 1200];
        let (dcid, scid) = ([4; 8], [5; 8]);
        packet::write_long(
            &mut d,
            Kind::Initial,
            packet::V2,
            &dcid,
            &scid,
            b"",
            0,
            4,
            1200 - 46,
            16,
        )
        .unwrap();
        let mut out = vec![0; 1500];
        let r = n.server.handle(n.now, n.client_at, &mut d, None, &mut out);
        let Received::Answer(len) = r else {
            panic!("{r:?}, {} waiting", n.server.unaccepted());
        };
        let h = packet::parse(&out[..len], 8).unwrap();
        assert_eq!(
            packet::negotiated_versions(&out[..len], &h),
            Some(vec![packet::V1])
        );
    }

    /// A first Initial that does not decrypt makes no connection (RFC
    /// 9000, 5.2.2): the client's next copy of it, whole, does.
    #[test]
    fn a_damaged_first_initial_does_not_keep_the_client_out() {
        let (mut n, cc) = net(|_| {});
        let c = n.connect(cc);
        let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
        let now = n.now;
        let t = n.client.poll_transmit(c, now, &mut buf).unwrap();
        // A bit of the client's Source Connection ID.
        buf[15] ^= 1;
        n.server
            .handle(now, n.client_at, &mut buf[..t.len], None, &mut out);
        let end = now + Duration::from_secs(20);
        n.run(|n| n.client.conn(c).is_established() || n.now > end);
        let r = (n.server.slots().count(), n.now - now);
        assert!(n.client.conn(c).is_established(), "{r:?}");
    }

    /// Datagrams of noise in the form of an Initial do not count as
    /// clients waiting: the next client is not sent back with a Retry.
    #[test]
    fn noise_does_not_fill_the_places_of_clients() {
        let (mut n, cc) = net(|_| {});
        let mut out = vec![0; 1500];
        for i in 0..64u8 {
            let mut d = vec![0; 1200];
            let dcid = [i; 8];
            packet::write_long(
                &mut d,
                Kind::Initial,
                packet::V1,
                &dcid,
                &[5; 8],
                b"",
                0,
                4,
                1200 - 46,
                16,
            )
            .unwrap();
            n.server.handle(n.now, n.client_at, &mut d, None, &mut out);
        }
        assert_eq!(n.server.unaccepted(), 0);
        let c = n.connect(cc);
        n.run(|n| n.client.conn(c).is_established());
        assert_eq!(n.answers, 0, "a Retry");
    }

    /// The client's first datagram again, after the handshake: no second
    /// connection.
    #[test]
    fn a_late_copy_of_the_first_initial_makes_no_connection() {
        let (mut n, cc) = net(|_| {});
        let c = n.connect(cc);
        let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
        let t = n.client.poll_transmit(c, n.now, &mut buf).unwrap();
        let mut copy = buf[..t.len].to_vec();
        n.server
            .handle(n.now, n.client_at, &mut buf[..t.len], t.ecn, &mut out);
        let s = n.established(c);
        assert!(events(&mut n.server, s).contains(&Event::Connected));
        n.now += Duration::from_millis(1);
        let r = n
            .server
            .handle(n.now, n.client_at, &mut copy, None, &mut out);
        assert_eq!(n.server.slots().count(), 1, "{r:?}");
    }

    /// A 0-RTT packet that arrives just behind the client's Finished
    /// belongs to its connection still (RFC 9001, 4.9.3).
    #[test]
    fn early_data_behind_the_finished_still_reaches_its_connection() {
        let (sc, cc) = early_configs();
        let (mut n, cc) = net_with((sc.clone(), cc), |_| {});
        let c = n.connect(cc.clone());
        n.established(c);
        n.server = Endpoint::new(EndpointConfig::new(Config::default(), Some(sc.into()), 1));

        let c = n.connect(cc);
        let id = n.client.conn(c).open(Dir::Uni).unwrap();
        n.client.conn(c).write(id, Bytes::from(vec![1; 1500]));
        n.client.conn(c).finish(id);
        let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
        // The Initial with some 0-RTT behind it, then 0-RTT alone.
        let k = n.client.poll_transmit(c, n.now, &mut buf).unwrap().len;
        let k2 = n.client.poll_transmit(c, n.now, &mut out).unwrap().len;
        let mut late = out[..k2].to_vec();
        assert_eq!(packet::parse(&late, 8).unwrap().kind, Kind::ZeroRtt);
        // A closed endpoint would pass both on, until one is its own.
        assert!(n.server.is_new_client(&buf[..k]) && n.server.is_new_client(&late));
        n.server
            .handle(n.now, n.client_at, &mut buf[..k], None, &mut out);
        assert!(!n.server.is_new_client(&late));
        let s = n.established(c);
        while n.server.poll_event(s).is_some() {}
        let r = n
            .server
            .handle(n.now, n.client_at, &mut late, None, &mut out);
        assert_eq!(r, Received::Conn(s));
        let mut got = 0;
        n.server.conn(s).read(id, |b| got += b.len());
        assert_eq!(got, 1500);
    }

    /// A Retry token from another port than the one it was given to: the
    /// client takes no second Retry, so it hears INVALID_TOKEN at once
    /// (RFC 9000, 8.1.2), whether the server is still busy or not.
    #[test]
    fn a_moved_retry_token_is_refused_with_invalid_token() {
        for busy in [true, false] {
            let (mut n, cc) = net(|c| c.retry_above = 0);
            let c = n.connect(cc);
            let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
            let k = n.client.poll_transmit(c, n.now, &mut buf).unwrap().len;
            let r = n
                .server
                .handle(n.now, n.client_at, &mut buf[..k], None, &mut out);
            let Received::Answer(k) = r else {
                panic!("no Retry: {r:?}");
            };
            n.client
                .handle(n.now, at(SERVER_AT), &mut out[..k], None, &mut buf);
            // The Initial with the token, from another port.
            n.client_at = at("198.51.100.7:50001");
            if !busy {
                n.server.config.retry_above = 64;
            }
            n.run(|n| n.client.conn(c).has_ended());
            let ended = events(&mut n.client, c);
            assert!(
                matches!(ended[..], [Event::Closed(Closed::Peer { code: 0x0b, .. })]),
                "busy {busy}: {ended:?}"
            );
        }
    }

    /// A server whose `places` are all held by handshakes of `client_at`:
    /// the connections, at the client and at the server.
    fn full(places: usize) -> (Net, Arc<rustls::ClientConfig>, Vec<usize>, Vec<usize>) {
        let (mut n, cc) = net(|c| {
            c.max_unaccepted = places;
            c.retry_above = usize::MAX;
        });
        let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
        let (mut theirs, mut ours) = (Vec::new(), Vec::new());
        for _ in 0..places {
            let c = n.connect(cc.clone());
            let t = n.client.poll_transmit(c, n.now, &mut buf).unwrap();
            let d = &mut buf[..t.len];
            let r = n.server.handle(n.now, n.client_at, d, None, &mut out);
            let Received::New(s) = r else {
                panic!("{r:?}");
            };
            theirs.push(c);
            ours.push(s);
        }
        (n, cc, theirs, ours)
    }

    /// The first packet of another client, at `from`, reaches the server.
    fn asks(n: &mut Net, cc: &Arc<rustls::ClientConfig>, from: &str) -> Received {
        let mut other = Endpoint::new(EndpointConfig::new(Config::default(), None, 3));
        let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
        let name = "localhost".try_into().unwrap();
        let c = other.connect(n.now, cc.clone(), name, at(SERVER_AT));
        let t = other.poll_transmit(c.unwrap(), n.now, &mut buf).unwrap();
        let d = &mut buf[..t.len];
        n.server.handle(n.now, at(from), d, None, &mut out)
    }

    /// Noise in the form of an Initial takes no place, so that who gives way
    /// at a full server is not worked out for each such packet.
    #[test]
    fn noise_at_a_full_server_has_the_places_counted_once() {
        use crate::native::waiting::tests::COUNTS;
        let (mut n, ..) = full(4);
        let mut out = vec![0; 1500];
        let before = COUNTS.get();
        for i in 0..100u8 {
            let mut d = vec![i; 1200];
            let room = 1200 - 46;
            let ids = (&[i; 8], &[5; 8]);
            let v = packet::V1;
            packet::write_long(&mut d, Kind::Initial, v, ids.0, ids.1, b"", 0, 4, room, 16)
                .unwrap();
            let from = at("203.0.113.1:1");
            let r = n.server.handle(n.now, from, &mut d, None, &mut out);
            assert_eq!(r, Received::Dropped);
        }
        assert_eq!(COUNTS.get() - before, 1);
    }

    /// A client whose first packet already fails the handshake has nothing
    /// to hold a place for: no one loses theirs to it.
    #[test]
    fn a_client_that_fails_at_once_takes_no_ones_place() {
        let (mut n, cc, _, ours) = full(2);
        let mut wrong = cc.clone();
        Arc::make_mut(&mut wrong).alpn_protocols = vec![b"other".to_vec()];
        let r = asks(&mut n, &wrong, "203.0.113.1:1");
        for s in ours {
            assert!(!n.server.conn(s).has_ended(), "{r:?}");
        }
        // It is told why.
        assert!(matches!(r, Received::Answer(_)), "{r:?}");
    }

    /// Who holds how many places goes by the addresses the clients proved,
    /// not by those they put on their last packets.
    #[test]
    fn a_forged_address_does_not_hide_who_holds_the_places() {
        let (mut n, cc, theirs, ours) = full(2);
        n.run(|n| {
            theirs.iter().all(|&c| n.client.conn(c).is_established())
                && ours.iter().all(|&s| n.server.conn(s).is_established())
        });
        let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
        for (c, from) in theirs.into_iter().zip(["20.0.0.1:1", "21.0.0.1:1"]) {
            let conn = n.client.conn(c);
            let id = conn.open(Dir::Uni).unwrap();
            assert!(conn.write(id, Bytes::from_static(b"x")));
            let t = n.client.poll_transmit(c, n.now, &mut buf).unwrap();
            let d = &mut buf[..t.len];
            n.server.handle(n.now, at(from), d, None, &mut out);
        }
        let r = asks(&mut n, &cc, "203.0.113.1:1");
        assert!(matches!(r, Received::New(_)), "{r:?}");
    }

    /// A connection that is over goes before a handshake that is not, also
    /// when the places were counted a moment before it ended.
    #[test]
    fn one_that_just_ended_goes_before_a_handshake() {
        let (mut n, cc, theirs, ours) = full(2);
        let r = asks(&mut n, &cc, "198.51.100.7:9");
        assert!(matches!(r, Received::Answer(_)), "{r:?}");
        let (mut buf, mut out) = (vec![0; 65536], vec![0; 1500]);
        n.client.conn(theirs[1]).close(n.now, 0, "");
        let t = n.client.poll_transmit(theirs[1], n.now, &mut buf).unwrap();
        let d = &mut buf[..t.len];
        n.server.handle(n.now, n.client_at, d, None, &mut out);
        assert!(n.server.conn(ours[1]).has_ended());
        let r = asks(&mut n, &cc, "203.0.113.1:1");
        assert!(matches!(r, Received::New(_)), "{r:?}");
        assert!(!n.server.conn(ours[0]).has_ended());
    }
}
