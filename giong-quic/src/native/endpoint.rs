//! One endpoint's connections, without I/O: datagrams are routed to their
//! connection by Destination Connection ID, a client's first Initial makes
//! a server connection (or draws a Retry, a refusal or a version
//! negotiation), and a short packet for a connection no longer known draws
//! a stateless reset. The driver owns the socket and the clock; one
//! endpoint per worker, its connection IDs naming the worker (`super::cid`)
//! so that another worker can pass on a packet that is not its own.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[cfg(not(test))]
use giong::release_free_memory;
use giong::shelf::{Rack, Shelves, Spot};

use super::cid::{self, ConnectionId};
use super::conn::{Config, Connection, Event, Rest, TransportError, MIN_INITIAL};
use super::packet::{self, Kind};
use super::recovery::EcnCodepoint;
use super::token::{self, ResetKey, TokenKey, TokenLog};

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
    /// (CONNECTION_REFUSED).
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
    /// until the client uses ours.
    initial: Option<ConnectionId>,
    /// The peer's stateless reset token, as in [`Endpoint::tokens`].
    token: Option<[u8; 16]>,
    /// Server: the IP address the client was given its NEW_TOKEN tokens
    /// for.
    tokens_for: Option<std::net::IpAddr>,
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
    shelves: Shelves,
    /// Connections put away since the allocator was last asked to give free
    /// memory back.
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

    fn wake(&mut self, at: Spot) -> Box<Slot> {
        let rest = self.slots.take(at);
        Box::new(Slot {
            conn: rest.conn.wake(&mut self.shelves),
            unaccepted: false,
            initial: None,
            token: rest.token,
            tokens_for: rest.tokens_for,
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

/// What of a [`Slot`] a connection at rest keeps: it was accepted, and its
/// handshake is over, so `unaccepted` and `initial` are not set.
struct Resting {
    conn: Rest,
    token: Option<[u8; 16]>,
    tokens_for: Option<std::net::IpAddr>,
}

pub struct Endpoint {
    config: EndpointConfig,
    /// `config.conn`, as its connections share it.
    conn_config: Rc<Config>,
    slots: Vec<Option<Held>>,
    rests: Rests,
    watch: Watch,
    free: Vec<usize>,
    /// Every connection ID of ours a peer may address, to its slot.
    cids: HashMap<ConnectionId, usize>,
    /// Server: clients' first Destination Connection IDs, to their slots.
    initials: HashMap<ConnectionId, usize>,
    /// The stateless reset token of the ID each connection sends to, to
    /// its slot: a short packet for no connection here that ends in one
    /// goes to that connection (RFC 9000, 10.3.1).
    tokens: HashMap<[u8; 16], usize>,
    unaccepted: usize,
    /// No new connections (the application closed the endpoint).
    closed: bool,
    /// The last stateless reset sent: at most one per
    /// [`RESET_INTERVAL`], so that resets cannot be made to flood.
    last_reset: Option<Instant>,
    /// Random bytes for the nonces of NEW_TOKEN tokens, drawn from the
    /// system a kilobyte at a time: one system call for some forty
    /// connections.
    entropy: Vec<u8>,
}

/// Stateless resets are sent at most this often.
const RESET_INTERVAL: Duration = Duration::from_millis(20);

/// Seconds on a clock every endpoint of the process shares, for the
/// issue times in Retry tokens.
fn token_clock(now: Instant) -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = *EPOCH.get_or_init(|| now);
    now.saturating_duration_since(epoch).as_secs()
}

/// An IP address as the bytes a NEW_TOKEN token is bound to.
fn ip_bytes(a: &SocketAddr) -> Vec<u8> {
    match a.ip() {
        std::net::IpAddr::V4(ip) => ip.octets().to_vec(),
        std::net::IpAddr::V6(ip) => ip.octets().to_vec(),
    }
}

/// An address as the bytes a Retry token is bound to.
fn addr_bytes(a: &SocketAddr) -> Vec<u8> {
    let mut v = match a.ip() {
        std::net::IpAddr::V4(ip) => ip.octets().to_vec(),
        std::net::IpAddr::V6(ip) => ip.octets().to_vec(),
    };
    v.extend_from_slice(&a.port().to_be_bytes());
    v
}

fn random<const N: usize>() -> [u8; N] {
    use ring::rand::SecureRandom;
    let mut b = [0; N];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .expect("the system's random source");
    b
}

/// Twelve bytes off the end of `entropy`, refilled when it runs out.
fn nonce(entropy: &mut Vec<u8>) -> [u8; 12] {
    if entropy.len() < 12 {
        *entropy = random::<1020>().to_vec();
    }
    let at = entropy.len() - 12;
    let nonce = entropy[at..].try_into().expect("twelve bytes");
    entropy.truncate(at);
    nonce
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
    if matches!(slots[slot], Some(Held::Resting(_))) {
        wake(&mut slots[slot], rests);
        watch.used(slot);
    }
    match slots[slot].as_mut()? {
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
            cids: HashMap::new(),
            initials: HashMap::new(),
            tokens: HashMap::new(),
            unaccepted: 0,
            closed: false,
            last_reset: None,
            entropy: Vec::new(),
        }
    }

    /// A connection ID of this endpoint's not in use.
    fn new_cid(&self) -> ConnectionId {
        loop {
            let id =
                ConnectionId::new(&cid::issue(self.config.home, random())).expect("eight bytes");
            if !self.cids.contains_key(&id) {
                return id;
            }
        }
    }

    fn insert(
        &mut self,
        conn: Connection,
        unaccepted: bool,
        initial: Option<ConnectionId>,
    ) -> usize {
        let local = *conn.local_cid();
        let slot = Held::Awake(Box::new(Slot {
            conn,
            unaccepted,
            initial,
            token: None,
            tokens_for: None,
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
        self.unaccepted += usize::from(unaccepted);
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
        let dcid = ConnectionId::new(&random::<8>()).expect("eight bytes");
        let mut conn = Connection::connect(tls, config, server_name, local, dcid, now)?;
        conn.set_remote_addr(to);
        Ok(self.insert(conn, false, None))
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
            return Received::Dropped;
        };
        let to = ConnectionId::new(h.dcid);
        if let Some(&slot) = to.as_ref().and_then(|d| self.cids.get(d)) {
            return self.deliver(slot, now, from, datagram, ecn);
        }
        match h.kind {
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
                    Some(n) => Received::Answer(n),
                    None => Received::Dropped,
                }
            }
            Kind::Initial | Kind::ZeroRtt => {
                if let Some(&slot) = to.as_ref().and_then(|d| self.initials.get(d)) {
                    return self.deliver(slot, now, from, datagram, ecn);
                }
                if h.kind == Kind::Initial {
                    self.first_initial(now, from, datagram, ecn, out)
                } else {
                    // 0-RTT before its Initial: dropped, the client sends
                    // it again.
                    Received::Dropped
                }
            }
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
        s.conn.handle_from(now, from, datagram, ecn);
        self.after(slot, now);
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
        if self.closed || self.unaccepted >= self.config.max_unaccepted {
            // Refused at once rather than left to its timeout.
            let Ok(mut c) =
                Connection::accept(tls, self.conn_config.clone(), local, dcid, scid, now)
            else {
                return Received::Dropped;
            };
            c.refuse(now);
            return match c.poll_transmit(now, out) {
                Some(n) => Received::Answer(n),
                None => Received::Dropped,
            };
        }
        let peer = addr_bytes(&from);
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
                    .open_address(h.token, &ip_bytes(&from), clock, lifetime)
            })
            .flatten();
        let retried = (!h.token.is_empty() && address.is_none())
            .then(|| {
                self.config.token_key.validate_retry(
                    h.token,
                    &peer,
                    clock,
                    self.config.retry_lifetime.as_secs(),
                )
            })
            .flatten();
        let retry = |out: &mut [u8], local: &ConnectionId| {
            let token = self.config.token_key.retry_token(&peer, &dcid, clock);
            match packet::write_retry(out, &scid, local, &dcid, &token) {
                Some(n) => Received::Answer(n),
                None => Received::Dropped,
            }
        };
        let busy = self.unaccepted >= self.config.retry_above;
        if retried.is_none() && address.is_none() && busy {
            return retry(out, &local);
        }
        let conn = match retried {
            Some(original) => Connection::accept_retried(
                tls,
                self.conn_config.clone(),
                local,
                dcid,
                scid,
                original,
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
        let slot = self.insert(conn, true, Some(dcid));
        let s = self.slot(slot).expect("just inserted");
        s.conn.handle_from(now, from, datagram, ecn);
        self.after(slot, now);
        Received::New(slot)
    }

    /// A short packet for no connection here: perhaps the stateless reset
    /// of one of ours (the connections at that address look), else, if
    /// the ID is laid out as ours are, a stateless reset for it, which
    /// tells a peer whose connection this endpoint lost (a restart) that
    /// it is gone (RFC 9000, 10.3).
    fn unknown_short(
        &mut self,
        now: Instant,
        from: SocketAddr,
        datagram: &mut [u8],
        out: &mut [u8],
    ) -> Received {
        if datagram.len() >= packet::MIN_STATELESS_RESET {
            let tail: [u8; 16] = datagram[datagram.len() - 16..]
                .try_into()
                .expect("sixteen bytes");
            if let Some(&i) = self.tokens.get(&tail) {
                if let Some(s) = self.slot(i) {
                    if !s.conn.has_ended() {
                        // The connection compares the token itself.
                        s.conn.handle_from(now, from, datagram, None);
                        if s.conn.has_ended() {
                            return Received::Conn(i);
                        }
                    }
                }
            }
        }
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

    /// After a connection was handled or driven: spare connection IDs
    /// issued (and routed here) as it may take them, and a client whose
    /// handshake is done given its tokens for later connections.
    fn after(&mut self, slot: usize, now: Instant) {
        if let Some(s) = awake(&mut self.slots, &mut self.rests, &mut self.watch, slot) {
            note(s, &mut self.watch, slot);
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
            }) {
                s.tokens_for = Some(to.ip());
                let (ip, clock) = (ip_bytes(&to), token_clock(now));
                for _ in 0..self.config.new_tokens {
                    let nonce = nonce(&mut self.entropy);
                    let token = self.config.token_key.address_token(nonce, &ip, clock);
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
            if !s.conn.add_cid(id) {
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
        if self.watch.slots.is_empty() && self.rests.unreleased == 0 {
            self.watch.next = None;
            return None;
        }
        let next = *self.watch.next.get_or_insert(now + REST_EVERY);
        if now < next {
            return Some(next);
        }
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
        self.rests.unreleased += rested;
        let wait = if self.watch.left > 0 {
            REST_PAUSE
        } else {
            self.rests.release(self.watch.slots.is_empty());
            REST_EVERY
        };
        let more = !self.watch.slots.is_empty() || self.rests.unreleased > 0;
        self.watch.next = more.then(|| now + wait);
        self.watch.next
    }

    /// Puts the connection in `slot` away until its next use, if it can be
    /// ([`Connection::rest`]).
    fn rest(&mut self, slot: usize, now: Instant) -> bool {
        let Some(Some(held)) = self.slots.get_mut(slot) else {
            return false;
        };
        let Held::Awake(s) = held else {
            return false;
        };
        if s.unaccepted || s.initial.is_some() {
            return false;
        }
        let Some(conn) = s.conn.rest(now, &mut self.rests.shelves) else {
            return false;
        };
        *held = Held::Resting(self.rests.slots.put(Resting {
            conn,
            token: s.token,
            tokens_for: s.tokens_for,
        }));
        true
    }

    /// Whether the connection in `slot` is put away.
    pub fn is_resting(&self, slot: usize) -> bool {
        matches!(self.slots.get(slot), Some(Some(Held::Resting(_))))
    }

    /// When the connection in `slot` next wants
    /// [`on_timeout`](Connection::on_timeout), which does not wake it.
    pub fn next_timeout(&self, slot: usize) -> Option<Instant> {
        match self.slots[slot].as_ref()? {
            Held::Awake(s) => s.conn.next_timeout(),
            Held::Resting(at) => Some(self.rests.slots.get(at).conn.next_timeout()),
        }
    }

    /// The connection in `slot`, for the application's use of it.
    #[inline]
    pub fn conn(&mut self, slot: usize) -> &mut Connection {
        let s = awake(&mut self.slots, &mut self.rests, &mut self.watch, slot);
        let s = s.expect("a live slot");
        note(s, &mut self.watch, slot);
        &mut s.conn
    }

    /// The connection in `slot`, within a turn that has it send
    /// ([`poll_transmit`](Self::poll_transmit)), which counts as its use.
    #[inline]
    pub fn in_turn(&mut self, slot: usize) -> &mut Connection {
        &mut self.slot(slot).expect("a live slot").conn
    }

    /// The connection's next event; the endpoint stops routing the IDs
    /// the peer retired.
    #[inline]
    pub fn poll_event(&mut self, slot: usize) -> Option<Event> {
        let s = awake(&mut self.slots, &mut self.rests, &mut self.watch, slot)?;
        let e = s.conn.poll_event()?;
        if let Event::CidRetired(id) = &e {
            self.cids.remove(id);
        }
        if matches!(e, Event::Connected) {
            if let Some(i) = s.initial.take() {
                self.initials.remove(&i);
            }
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
        self.after(slot, now);
        self.slot(slot)?.conn.poll_transmit_to(now, out)
    }

    /// The application took the server connection in `slot`.
    pub fn accepted(&mut self, slot: usize) {
        if let Some(s) = awake(&mut self.slots, &mut self.rests, &mut self.watch, slot) {
            if std::mem::take(&mut s.unaccepted) {
                self.unaccepted -= 1;
            }
        }
    }

    /// Server connections not yet taken.
    pub fn unaccepted(&self) -> usize {
        self.unaccepted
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
        let forget = |cids: &mut HashMap<ConnectionId, usize>, id: &ConnectionId| {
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
            self.initials.remove(&i);
        }
        if let Some(t) = s.token {
            if self.tokens.get(&t) == Some(&slot) {
                self.tokens.remove(&t);
            }
        }
        if s.unaccepted {
            self.unaccepted -= 1;
        }
        self.free.push(slot);
    }

    /// No new connections: clients that try are refused.
    pub fn close(&mut self) {
        self.closed = true;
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

    /// The keep-alive of a connection at rest is sent when it is due, and
    /// keeps the connection.
    #[test]
    fn a_connection_at_rest_is_kept_alive() {
        let every = Duration::from_secs(20);
        let (mut n, cc) = net(|c| c.conn.keep_alive = Some(every));
        let (c, s, _) = n.settled(&cc);
        // Updated by this side, which counts apart.
        let now = n.now;
        assert!(n.server.conn(s).initiate_key_update(now));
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
            assert!(n.client.conn(c).initiate_key_update(n.now));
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
        assert_eq!(n.silence(20 * REST_EVERY), 0);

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
        assert_eq!(n.server.conn(s).local_cids().count(), 4);
        for id in n.server.conn(s).local_cids().copied().collect::<Vec<_>>() {
            assert_eq!(n.server.cids.get(&id), Some(&s));
            assert_eq!(cid::home_of(&id), Some(n.server.config.home));
        }
        // The client's first Destination Connection ID is no longer
        // routed once the handshake is over.
        assert!(events(&mut n.server, s).contains(&Event::Connected));
        assert!(n.server.initials.is_empty());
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
        let token = key.retry_token(&addr_bytes(&n.client_at), &odcid, token_clock(n.now));
        assert!(key
            .validate_retry(
                &token,
                &addr_bytes(&at("203.0.113.1:1")),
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
        let mut d = vec![0x40; 60];
        assert_eq!(
            n.server.handle(n.now, n.client_at, &mut d, None, &mut out),
            Received::Dropped
        );
        let mut d = vec![0x40; 60];
        d[1..9].copy_from_slice(&cid::issue(n.server.config.home, [7; 8]));
        n.now += Duration::from_secs(1);
        assert!(matches!(
            n.server.handle(n.now, n.client_at, &mut d.clone(), None, &mut out),
            Received::Answer(n) if n < 60
        ));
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
        // The retired ID is no longer routed.
        let routed = n.server.cids.values().filter(|&&v| v == s).count();
        while n.server.poll_event(s).is_some() {}
        assert!(n.server.cids.values().filter(|&&v| v == s).count() <= routed);
        assert_eq!(n.answers, 0);
    }
}
