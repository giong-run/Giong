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
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use super::cid::{self, ConnectionId, Entropy};
use super::conn::{self, Config, Connection, Event, TransportError, MIN_INITIAL};
use super::frame::code;
use super::packet::{self, Kind};
use super::random;
use super::recovery::EcnCodepoint;
use super::stream::IdHasher;
use super::token::{self, ResetKey, TokenKey, TokenLog};
use super::waiting::{Stage, Waiting};

/// What an endpoint is configured with.
#[derive(Clone, Debug)]
pub struct EndpointConfig {
    /// For each connection; its `reset_key` is the endpoint's.
    pub conn: Config,
    /// A server's TLS configuration; `None` for a client endpoint.
    pub server: Option<Arc<rustls::ServerConfig>>,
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
    pub fn new(conn: Config, server: Option<Arc<rustls::ServerConfig>>, worker: u16) -> Self {
        EndpointConfig {
            conn,
            server,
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
    conn: Connection,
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
}

/// Slots by connection IDs of our own.
type OwnCids = HashMap<ConnectionId, usize, BuildHasherDefault<IdHasher>>;

pub struct Endpoint {
    config: EndpointConfig,
    /// `config.conn`, as its connections share it.
    conn_config: Rc<Config>,
    slots: Vec<Option<Box<Slot>>>,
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

impl Endpoint {
    pub fn new(mut config: EndpointConfig) -> Endpoint {
        config.conn.reset_key = Some(config.reset_key.clone());
        Endpoint {
            conn_config: Rc::new(config.conn.clone()),
            config,
            slots: Vec::new(),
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
        conn: Connection,
        unaccepted: Option<Instant>,
        initial: Option<ConnectionId>,
    ) -> usize {
        let local = *conn.local_cid();
        let slot = Box::new(Slot {
            conn,
            unaccepted: unaccepted.is_some(),
            initial,
            late: false,
            token: None,
            tokens_for: None,
            touched: true,
        });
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
        self.connect_shared(now, tls, config, server_name, to)
    }

    /// [`connect`](Self::connect) with a configuration of its own (its
    /// `reset_key` is the endpoint's).
    pub fn connect_with(
        &mut self,
        now: Instant,
        tls: Arc<rustls::ClientConfig>,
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
        tls: Arc<rustls::ClientConfig>,
        config: Rc<Config>,
        server_name: rustls::pki_types::ServerName<'static>,
        to: SocketAddr,
    ) -> Result<usize, TransportError> {
        let local = self.new_cid();
        // The server's Initial keys come from this one; at least 8 bytes
        // of it are random (RFC 9000, 7.2).
        let dcid = ConnectionId::new(&self.entropy.draw::<8>()).expect("eight bytes");
        let mut conn = Connection::connect(tls, config, server_name, local, dcid, now)?;
        conn.set_remote_addr(to);
        Ok(self.insert(conn, None, None))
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
            Kind::Short => self.unknown_short(now, datagram, out),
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
                    Some(n) => Received::Answer(n),
                    None => Received::Dropped,
                }
            }
            Kind::Initial => self.first_initial(now, from, datagram, ecn, out),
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
        let Some(s) = self.slots[slot].as_mut() else {
            return Received::Dropped;
        };
        s.conn.handle_from(now, from, datagram, ecn);
        s.touched = true;
        if s.unaccepted && s.conn.has_ended() {
            // The next datagram may be of a client that needs its place.
            self.unaccepted.over(slot);
        }
        Received::Conn(slot)
    }

    /// A client's first Initial: a new connection, a Retry or a refusal.
    fn first_initial(
        &mut self,
        now: Instant,
        from: SocketAddr,
        datagram: &mut [u8],
        ecn: Option<EcnCodepoint>,
        out: &mut [u8],
    ) -> Received {
        let Some(tls) = self.config.server.clone() else {
            return Received::Dropped;
        };
        // RFC 9000, 14.1: a client's Initial comes in 1,200 bytes or more.
        if datagram.len() < MIN_INITIAL {
            return Received::Dropped;
        }
        let Ok(h) = packet::parse(datagram, cid::LEN) else {
            return Received::Dropped;
        };
        // RFC 9000, 7.2: at least 8 bytes.
        let (Some(dcid), Some(scid)) = (ConnectionId::new(h.dcid), ConnectionId::new(h.scid))
        else {
            return Received::Dropped;
        };
        if dcid.len() < 8 {
            return Received::Dropped;
        }
        let local = self.new_cid();
        // Told at once rather than left to its timeout.
        let refuse =
            |out: &mut [u8], error| match conn::write_refusal(out, &dcid, &scid, &local, error) {
                Some(n) => Received::Answer(n),
                None => Received::Dropped,
            };
        if self.closed {
            return refuse(out, code::CONNECTION_REFUSED);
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
            return refuse(out, code::INVALID_TOKEN);
        }
        let retry = |out: &mut [u8], local: &ConnectionId| {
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
                    let conn = &self.slots[i].as_ref()?.conn;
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
            return refuse(out, code::CONNECTION_REFUSED);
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
        let Ok(mut conn) = conn else {
            return Received::Dropped;
        };
        if let Some(t) = address {
            if self.config.token_log.take(&t, clock, lifetime) {
                conn.address_validated();
            } else if busy {
                // Used before: no better than no token.
                return retry(out, &local);
            }
        }
        // It takes a place, and another one's, only once it is known to be a
        // client's and to go on.
        conn.handle_from(now, from, datagram, ecn);
        if conn.opened() == 0 {
            // It only looked like an Initial.
            return Received::Dropped;
        }
        if conn.has_ended() {
            // Told why, and forgotten.
            return match conn.poll_transmit_to(now, out) {
                Some(t) => Received::Answer(t.len),
                None => Received::Dropped,
            };
        }
        let slot = self.insert(conn, Some(now), Some(dcid));
        self.after(slot, now);
        if let Some(old) = gives_way {
            let old_conn = &mut self.slots[old].as_mut().expect("waiting").conn;
            old_conn.give_up(now);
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
    fn reset_for(&self, from: SocketAddr, datagram: &[u8]) -> Option<usize> {
        if datagram.len() < packet::MIN_STATELESS_RESET {
            return None;
        }
        let &slot = self.tokens.get(datagram.last_chunk::<16>()?)?;
        let conn = &self.slots[slot].as_ref()?.conn;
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
        match self.slots[slot].as_ref() {
            // Even if the token is one the connection used until just now:
            // what came for it counts (RFC 9000, 8.1).
            Some(s) if !s.conn.has_ended() => self.deliver(slot, now, from, datagram, None),
            _ => Received::Dropped,
        }
    }

    /// A short packet for no connection here: if the ID is laid out as ours
    /// are, a stateless reset for it, which tells a peer whose connection
    /// this endpoint lost (a restart) that it is gone (RFC 9000, 10.3).
    fn unknown_short(&mut self, now: Instant, datagram: &[u8], out: &mut [u8]) -> Received {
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
            Some(n) => Received::Answer(n),
            None => Received::Dropped,
        }
    }

    /// After a connection was handled or driven, before it sends: spare
    /// connection IDs
    /// issued (and routed here) as it may take them, and a client whose
    /// handshake is done given its tokens for later connections.
    fn after(&mut self, slot: usize, now: Instant) {
        while self.late_initials.front().is_some_and(|l| l.0 <= now) {
            if let Some((_, id, slot)) = self.late_initials.pop_front() {
                if self.initials.get(&id) == Some(&slot) {
                    self.initials.remove(&id);
                }
                if let Some(s) = self.slots[slot].as_mut() {
                    s.initial = s.initial.filter(|i| *i != id);
                }
            }
        }
        if let Some(s) = self.slots[slot].as_mut() {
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
                    s.conn.send_new_token(token);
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
        }
        while self.slots[slot]
            .as_ref()
            .is_some_and(|s| s.conn.cids_wanted() > 0)
        {
            let id = self.new_cid();
            let s = self.slots[slot].as_mut().expect("checked above");
            if !s.conn.add_cid(id) {
                break;
            }
            self.cids.insert(id, slot);
        }
    }

    /// The connection in `slot`.
    pub fn conn(&mut self, slot: usize) -> &mut Connection {
        let s = self.slots[slot].as_mut().expect("a live slot");
        s.touched = true;
        &mut s.conn
    }

    /// The connection's next event; the endpoint stops routing the IDs
    /// the peer retired.
    pub fn poll_event(&mut self, slot: usize) -> Option<Event> {
        let s = self.slots[slot].as_mut()?;
        let e = s.conn.poll_event()?;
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
        if std::mem::take(&mut self.slots[slot].as_mut()?.touched) {
            self.after(slot, now);
        }
        self.slots[slot].as_mut()?.conn.poll_transmit_to(now, out)
    }

    /// The application took the server connection in `slot`.
    pub fn accepted(&mut self, slot: usize) {
        if let Some(s) = self.slots[slot].as_mut() {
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
        let Some(mut s) = self.slots[slot].take() else {
            return;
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
        while let Some(e) = s.conn.poll_event() {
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
mod tests {
    use super::*;
    use crate::native::conn::Closed;
    use crate::native::frame::code;
    use crate::native::stream::Dir;
    use crate::native::tls::tests::configs;
    use bytes::Bytes;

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
                if !slot(i).is_some_and(|s| s.conn.local_cids().any(|c| c == id)) {
                    return Err(format!("{id:?} is routed to {i}, which does not have it"));
                }
            }
            for i in self.slots() {
                let s = slot(i).expect("a slot in use");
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
                .filter(|&i| slot(i).is_some_and(|s| s.unaccepted));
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
        let mut config = EndpointConfig::new(Config::default(), Some(sc), 1);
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
                n.client.conn(c).is_established()
                    && n.server.slots().next().is_some_and(|s| {
                        n.server.slots[s]
                            .as_ref()
                            .is_some_and(|x| x.conn.is_established())
                    })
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
        let ring = Arc::new(rustls::crypto::ring::default_provider());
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
        let given = |n: &Net| n.server.slots[s].as_ref().unwrap().tokens_for;
        assert_eq!(given(&n), Some(old.ip()));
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
        assert_eq!(given(&n), Some(new.ip()));
        // One that acknowledges none gets no more.
        for _ in 0..TOKENS_OUTSTANDING {
            n.server.conn(s).send_new_token(vec![7; 60]);
        }
        n.server.slots[s].as_mut().unwrap().tokens_for = None;
        n.server.after(s, n.now);
        assert_eq!(given(&n), None);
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
        n.server = Endpoint::new(EndpointConfig::new(Config::default(), Some(sc), 1));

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
