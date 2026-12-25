//! One endpoint's connections, without I/O: datagrams are routed to their
//! connection by Destination Connection ID, a client's first Initial makes
//! a server connection (or draws a Retry, a refusal or a version
//! negotiation), and a short packet for a connection no longer known draws
//! a stateless reset. The driver owns the socket and the clock; one
//! endpoint per worker, its connection IDs naming the worker (`super::cid`)
//! so that another worker can pass on a packet that is not its own.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use super::cid::{self, ConnectionId};
use super::conn::{Config, Connection, Event, TransportError, MIN_INITIAL};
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
}

pub struct Endpoint {
    config: EndpointConfig,
    /// `config.conn`, as its connections share it.
    conn_config: Rc<Config>,
    slots: Vec<Option<Box<Slot>>>,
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

impl Endpoint {
    pub fn new(mut config: EndpointConfig) -> Endpoint {
        config.conn.reset_key = Some(config.reset_key.clone());
        Endpoint {
            conn_config: Rc::new(config.conn.clone()),
            config,
            slots: Vec::new(),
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
        let slot = Box::new(Slot {
            conn,
            unaccepted,
            initial,
            token: None,
            tokens_for: None,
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
        let Some(s) = self.slots[slot].as_mut() else {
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
        let s = self.slots[slot].as_mut().expect("just inserted");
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
                if let Some(s) = self.slots[i].as_mut() {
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
        if let Some(s) = self.slots[slot].as_mut() {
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
        &mut self.slots[slot].as_mut().expect("a live slot").conn
    }

    /// The connection's next event; the endpoint stops routing the IDs
    /// the peer retired.
    pub fn poll_event(&mut self, slot: usize) -> Option<Event> {
        let s = self.slots[slot].as_mut()?;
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
        self.slots[slot].as_mut()?.conn.poll_transmit_to(now, out)
    }

    /// The application took the server connection in `slot`.
    pub fn accepted(&mut self, slot: usize) {
        if let Some(s) = self.slots[slot].as_mut() {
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
        let Some(mut s) = self.slots[slot].take() else {
            return;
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
