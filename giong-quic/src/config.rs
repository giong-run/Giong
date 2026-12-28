//! Configuration, independent of the engine underneath.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use giong::companion::Kept;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

use crate::common::Tokens;
use crate::error;
use crate::sessions::Sessions;

/// The cryptography of every configuration giong-quic builds: *ring*, with
/// this crate's X25519MLKEM768 (a post-quantum hybrid, [`crate::pq`]) as
/// the key exchange offered first, and its ML-DSA among the signatures
/// accepted.
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    #[allow(unused_mut)]
    let mut provider = crate::pq::post_quantum(ring_provider());
    // The native engine puts the keys of silent connections away.
    if crate::engine::native().unwrap_or(false) {
        provider.cipher_suites = crate::native::keys::suites(provider.cipher_suites);
    }
    Arc::new(provider)
}

/// *ring*'s algorithms, all of them classical.
///
/// rustls calls the function deprecated because of that and has no other way
/// to its list of signature algorithms; [`crate::pq`] adds the post-quantum
/// ones.
#[allow(deprecated)]
pub(crate) fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn alpn_list(protocols: &[&[u8]]) -> Vec<Vec<u8>> {
    protocols.iter().map(|p| p.to_vec()).collect()
}

/// The certificates in `pem`, refused with `GIONG-E3601` when there are none
/// or one cannot be read.
fn pem_certs(pem: &[u8], what: &str) -> io::Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            error::config(
                format!("the {what} PEM cannot be read: {e}"),
                "pass the PEM text of the certificates (-----BEGIN CERTIFICATE-----).",
            )
        })?;
    if certs.is_empty() {
        return Err(error::config(
            format!("the {what} PEM holds no certificate"),
            "pass the PEM text of the certificates (-----BEGIN CERTIFICATE-----).",
        ));
    }
    Ok(certs)
}

/// Transport settings of a connection (RFC 9000, section 18.2). The
/// defaults suit a server with many connections; raise the windows for
/// fewer, faster connections.
///
/// DATAGRAM frames (RFC 9221) are not offered: a peer that sends one is
/// disconnected with `PROTOCOL_VIOLATION`.
#[derive(Clone, Debug)]
pub struct TransportConfig {
    pub(crate) max_bidi_streams: u32,
    pub(crate) max_uni_streams: u32,
    pub(crate) stream_window: u32,
    pub(crate) connection_window: u32,
    pub(crate) idle_timeout: Duration,
    pub(crate) keep_alive: Option<Duration>,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            max_bidi_streams: 100,
            max_uni_streams: 100,
            stream_window: 1 << 20,
            connection_window: 8 << 20,
            idle_timeout: Duration::from_secs(30),
            keep_alive: None,
        }
    }
}

impl TransportConfig {
    /// Streams of each kind the peer may have open at once (default 100).
    pub fn max_streams(mut self, bidi: u32, uni: u32) -> Self {
        self.max_bidi_streams = bidi;
        self.max_uni_streams = uni;
        self
    }

    /// Bytes the peer may send ahead on one stream (default 1 MiB) and on
    /// the whole connection (default 8 MiB).
    pub fn windows(mut self, stream: u32, connection: u32) -> Self {
        self.stream_window = stream;
        self.connection_window = connection.max(stream);
        self
    }

    /// A connection with no packet for this long is closed (default 30 s).
    /// The shorter of the two sides' timeouts holds. Zero is none of this
    /// side's: where the peer has none either, a connection whose peer is
    /// gone without a word stays until the application closes it. Neither
    /// [`keep_alive`](Self::keep_alive) nor a write ends it, and a connect
    /// that nobody answers may not end by itself: put a time limit around
    /// it.
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// Sends a keep-alive this often while idle (default never; an interval
    /// of zero is never too).
    pub fn keep_alive(mut self, interval: Option<Duration>) -> Self {
        self.keep_alive = interval;
        self
    }

    /// None, too, where the interval is longer than an [`Instant`] can be
    /// moved by for certain: the engines add the one to the other. And where
    /// it is zero, with which they would send without a pause.
    ///
    /// [`Instant`]: std::time::Instant
    fn keep_alive_interval(&self) -> Option<Duration> {
        const LONGEST: Duration = Duration::from_secs(1 << 40);
        self.keep_alive.filter(|&k| !k.is_zero() && k < LONGEST)
    }

    /// Zero is none. A shorter one than the millisecond the peer is told it
    /// in is a millisecond, and not none with it.
    fn idle(&self) -> Duration {
        match self.idle_timeout {
            Duration::ZERO => Duration::ZERO,
            t => t.max(Duration::from_millis(1)),
        }
    }

    /// Refuses, with `GIONG-E3601`, what QUIC cannot tell the peer: the idle
    /// timeout goes to it in milliseconds, as an integer of 62 bits.
    fn check(&self) -> io::Result<()> {
        if self.idle_timeout.as_millis() < 1 << 62 {
            return Ok(());
        }
        Err(error::config(
            format!("idle timeout {:?} is out of range", self.idle_timeout),
            "use an idle timeout under 2^62 milliseconds, such as 30 seconds.",
        ))
    }

    /// quinn-proto's settings, of a configuration that was checked.
    pub(crate) fn to_proto(&self) -> quinn_proto::TransportConfig {
        let mut t = quinn_proto::TransportConfig::default();
        let idle = quinn_proto::IdleTimeout::try_from(self.idle()).ok();
        t.max_concurrent_bidi_streams(self.max_bidi_streams.into())
            .max_concurrent_uni_streams(self.max_uni_streams.into())
            .stream_receive_window(self.stream_window.into())
            .receive_window(self.connection_window.into())
            .send_window(u64::from(self.connection_window))
            // Zero is `None` there: with `Some(0)` a server takes every
            // client's first packet for a stale one and answers nobody.
            .max_idle_timeout(idle.filter(|_| !self.idle_timeout.is_zero()))
            .keep_alive_interval(self.keep_alive_interval())
            // No DATAGRAM frames (RFC 9221): giong-quic has no API to read
            // them, and the engine's default would let a peer park 1.25 MB
            // of them on every connection. Each one also holds the whole
            // packet it came in, so a peer sending one byte per padded
            // packet made a connection hold over 40 MB. Not offered, a
            // DATAGRAM frame now closes the connection.
            .datagram_receive_buffer_size(None)
            .congestion_controller_factory(crate::proto::Closable::factory());
        t
    }
}

impl TransportConfig {
    /// The native engine's settings.
    pub(crate) fn to_native(&self) -> crate::native::conn::Config {
        crate::native::conn::Config {
            stream_window: self.stream_window.into(),
            conn_window: self.connection_window.into(),
            max_streams_bidi: self.max_bidi_streams.into(),
            max_streams_uni: self.max_uni_streams.into(),
            idle_timeout: self.idle(),
            keep_alive: self.keep_alive_interval(),
            // As much in flight unacknowledged as the peer may have
            // unread, as with quinn-proto's `send_window`.
            send_buffer: self.connection_window.into(),
            #[cfg(giong_quic_interop)]
            key_update_after: crate::drive::interop::key_update_after(),
            ..crate::native::conn::Config::default()
        }
    }
}

/// What stateless resets are made with, one for a configuration and its
/// clones.
#[derive(Clone)]
pub(crate) struct ResetSecret {
    key: [u8; 32],
    /// The addresses endpoints were bound to with it, each with how many
    /// came before it.
    addresses: Arc<Mutex<HashMap<SocketAddr, u32>>>,
}

impl ResetSecret {
    fn new(key: [u8; 32]) -> ResetSecret {
        ResetSecret {
            key,
            addresses: Arc::default(),
        }
    }

    /// The key of the endpoints bound to `at`. Not the same for every
    /// address: who sees a client's packets could send one to an endpoint
    /// at another address, which does not know the connection, and would
    /// get the token that ends it (RFC 9000, section 21.11). The first
    /// address has the key as it is, the others one each by their order:
    /// servers that share the key bind the same addresses in the eyes of
    /// their clients, but each may have its own behind a load balancer.
    pub(crate) fn at(&self, at: SocketAddr) -> [u8; 32] {
        let mut addresses = self.addresses.lock().unwrap_or_else(|e| e.into_inner());
        let next = addresses.len() as u32;
        let nth = *addresses.entry(at).or_insert(next);
        if nth == 0 {
            return self.key;
        }
        // Longer than a connection ID can be: a token, which is made of one
        // with the same function, never tells a part of a key.
        let mut name = *b"giong-quic: stateless resets of address \0\0\0\0";
        let at = name.len() - 4;
        name[at..].copy_from_slice(&nth.to_be_bytes());
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &self.key);
        let tag = ring::hmac::sign(&key, &name);
        tag.as_ref().try_into().expect("SHA-256 gives 32 bytes")
    }
}

/// A server's TLS configuration, and which one answers a client.
#[derive(Clone, Debug)]
pub struct ServerTls {
    pub(crate) all: Arc<rustls::ServerConfig>,
    /// For clients that rank X25519 or secp256r1 first
    /// ([`crate::pq::fast_curves_alone`]). `None` for a configuration that is
    /// not giong-quic's own, which is followed as given.
    pub(crate) fast_curves: Option<Arc<rustls::ServerConfig>>,
}

impl From<Arc<rustls::ServerConfig>> for ServerTls {
    fn from(all: Arc<rustls::ServerConfig>) -> Self {
        ServerTls {
            all,
            fast_curves: None,
        }
    }
}

impl ServerTls {
    /// Applies `change` to both.
    fn change(&mut self, change: impl Fn(&mut rustls::ServerConfig)) {
        for tls in [Some(&mut self.all), self.fast_curves.as_mut()] {
            tls.into_iter().for_each(|tls| change(Arc::make_mut(tls)));
        }
    }
}

/// What a server endpoint needs: its TLS 1.3 configuration (certificate,
/// ALPN protocols) and transport settings.
#[derive(Clone)]
pub struct ServerConfig {
    /// With the grants in force where it was made: whatever chooses the
    /// certificate, checks a client's, keeps sessions or encrypts in it is
    /// code of that work, and runs with them in the driver of whichever
    /// endpoint.
    pub(crate) tls: Kept<ServerTls>,
    pub(crate) transport: TransportConfig,
    pub(crate) early_data: bool,
    pub(crate) reset_key: ResetSecret,
    /// The secret address validation tokens (Retry, NEW_TOKEN) are made
    /// with: one for every endpoint built from this configuration, so that
    /// a token one worker gave is good on another.
    pub(crate) token_key: Arc<[u8; 64]>,
    /// The NEW_TOKEN tokens taken, each once: one log for every endpoint
    /// built from this configuration, as for the key (the native engine).
    pub(crate) token_log: Arc<crate::native::token::TokenLog>,
}

impl ServerConfig {
    /// A server presenting `chain` (its own certificate first, then the
    /// intermediates) with `key`: TLS 1.3 with rustls' default cipher
    /// suites, no client authentication. Name the protocols it speaks
    /// with [`alpn`](Self::alpn) (`h3` for HTTP/3): an endpoint refuses a
    /// configuration without one. Refused with `GIONG-E3601` when the key
    /// does not suit the certificate or is of a kind not supported.
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// let config = giong_quic::ServerConfig::from_pem(
    ///     &std::fs::read("cert.pem")?,
    ///     &std::fs::read("key.pem")?,
    /// )?
    /// .alpn(&[b"h3"]);
    /// # let _ = config;
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_single_cert(
        chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> io::Result<Self> {
        let refused = |e| {
            error::config(
                format!("the server's certificate and key cannot be used: {e}"),
                "pass the certificate chain with the private key that belongs to its \
                 first certificate (PKCS#8, PKCS#1 or SEC1).",
            )
        };
        let tls = |provider| {
            rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map(|b| b.with_no_client_auth())
                .map_err(refused)
        };
        let provider = provider();
        let other = Arc::new(crate::pq::fast_curves_alone(&provider));
        let all = tls(provider)?
            .with_single_cert(chain, key)
            .map_err(refused)?;
        let mut other = tls(other)?.with_cert_resolver(all.cert_resolver.clone());
        other.session_storage = all.session_storage.clone();
        Self::build(ServerTls {
            all: Arc::new(all),
            fast_curves: Some(Arc::new(other)),
        })
    }

    /// As [`with_single_cert`](Self::with_single_cert), from PEM text: the
    /// chain (one or more `CERTIFICATE` blocks) and the private key (a
    /// `PRIVATE KEY`, `RSA PRIVATE KEY` or `EC PRIVATE KEY` block).
    pub fn from_pem(cert_chain: &[u8], private_key: &[u8]) -> io::Result<Self> {
        let chain = pem_certs(cert_chain, "certificate chain")?;
        let key = PrivateKeyDer::from_pem_slice(private_key).map_err(|e| {
            error::config(
                format!("the private key PEM cannot be read: {e}"),
                "pass the PEM text of one private key (-----BEGIN PRIVATE KEY-----).",
            )
        })?;
        Self::with_single_cert(chain, key)
    }

    /// Takes a rustls configuration that allows TLS 1.3 and names at least
    /// one ALPN protocol (`h3` for HTTP/3). Refused with `GIONG-E3601`
    /// otherwise.
    ///
    /// Needs the `unstable-rustls` feature. Outside the semver promise: the
    /// configuration is the rustls version giong-quic uses, which a minor
    /// release may raise.
    #[cfg(any(test, feature = "unstable-rustls"))]
    pub fn new(tls: rustls::ServerConfig) -> io::Result<Self> {
        if tls.alpn_protocols.is_empty() {
            return Err(no_alpn_server());
        }
        let cfg = Self::build(Arc::new(tls).into())?;
        cfg.check()?;
        // Which versions a configuration allows it does not say; that TLS
        // for QUIC starts with it does, before a client is there to see it
        // fail (quinn-proto panics then).
        let tls = cfg.tls.all.clone();
        rustls::quic::ServerConnection::new(tls, rustls::quic::Version::V1, Vec::new())
            .map_err(|_| no_tls13("server"))?;
        Ok(cfg)
    }

    fn build(tls: ServerTls) -> io::Result<Self> {
        let mut reset_key = [0; 32];
        let mut token_key = [0; 64];
        let random = ring::rand::SystemRandom::new();
        ring::rand::SecureRandom::fill(&random, &mut reset_key)
            .and_then(|()| ring::rand::SecureRandom::fill(&random, &mut token_key))
            .map_err(|_| {
                error::config(
                    "the system's random number generator failed",
                    "check that /dev/urandom and the getrandom system call work in this \
                     environment.",
                )
            })?;
        let cfg = Self {
            tls: Kept::new(tls),
            transport: TransportConfig::default(),
            early_data: false,
            reset_key: ResetSecret::new(reset_key),
            token_key: Arc::new(token_key),
            token_log: Arc::default(),
        };
        Ok(cfg.early_data(false))
    }

    /// The protocols this server speaks through ALPN, most preferred first,
    /// for example `&[b"h3"]` for HTTP/3. QUIC needs at least one: a
    /// configuration without one is refused by
    /// [`Endpoint::server`](crate::Endpoint::server) with `GIONG-E3601`.
    pub fn alpn(mut self, protocols: &[&[u8]]) -> Self {
        let protocols = alpn_list(protocols);
        self.change(|tls| tls.alpn_protocols = protocols.clone());
        self
    }

    /// Replaces the transport settings.
    pub fn transport(mut self, transport: TransportConfig) -> Self {
        self.transport = transport;
        self
    }

    /// Takes 0-RTT data from clients that resume an earlier session
    /// (default off). Their first requests then arrive without waiting
    /// for the handshake, and [`Endpoint::accept`](crate::Endpoint::accept)
    /// hands a connection over as soon as its first flight is in.
    ///
    /// Early data can be replayed: someone who recorded it can send it
    /// again in a new connection, and the server cannot tell. What came in
    /// it is marked ([`RecvStream::is_early`](crate::RecvStream::is_early));
    /// act on it only if doing it twice is harmless (RFC 8470). rustls
    /// takes early data only on resumptions from its session cache (never
    /// with a stateless `ticketer`), which lets each ticket carry it once
    /// on this server, every worker sharing the configuration's cache;
    /// servers behind one address that do not share it can each take the
    /// same early data. Until such a client's handshake ends its address
    /// is not validated (a forged source can replay a recorded flight),
    /// and those connections count towards the bound past which clients
    /// must prove their address with a Retry.
    pub fn early_data(mut self, on: bool) -> Self {
        // QUIC allows no other values (RFC 9001, section 4.6.1).
        let size = if on { u32::MAX } else { 0 };
        self.change(|tls| tls.max_early_data_size = size);
        self.early_data = on;
        self
    }

    /// The secret that stateless resets are made with (RFC 9000, section
    /// 10.3): a client whose connection a server no longer knows (after a
    /// restart, or on another machine behind the same address) is told so
    /// at once only if the token it holds was made with the same key;
    /// otherwise it waits for its idle timeout. Random by default, shared
    /// by every endpoint built from this configuration (one per worker).
    /// Give the same key to the servers behind one address and across
    /// restarts, and keep it secret: who has it can end connections.
    ///
    /// Endpoints of one configuration at several addresses (IPv4 and IPv6,
    /// say) do not reset each other's connections: those at the first
    /// address bound use the key as it is, those at each further one a key
    /// made from it and from how many came before. Bind them in the same
    /// order on every server and after a restart. Two configurations know
    /// nothing of each other: give those for different addresses different
    /// keys, or who sees the packets of a client of one can have the other
    /// end its connection.
    pub fn stateless_reset_key(mut self, key: [u8; 32]) -> Self {
        self.reset_key = ResetSecret::new(key);
        self
    }

    /// Refuses, with `GIONG-E3601`, a configuration that cannot carry QUIC.
    pub(crate) fn check(&self) -> io::Result<()> {
        if self.tls.all.alpn_protocols.is_empty() {
            return Err(no_alpn_server());
        }
        initial_suite(self.tls.all.crypto_provider(), "server")?;
        self.transport.check()
    }

    /// The TLS configuration of an endpoint. With early data its session
    /// store goes by the transport settings, which are settled only now.
    pub(crate) fn endpoint_tls(&self) -> Kept<ServerTls> {
        if !self.early_data {
            return self.tls.clone();
        }
        let mut tls = ServerTls::clone(&self.tls);
        let store = tls.all.session_storage.clone();
        let sessions = Arc::new(Sessions::new(store, &self.transport));
        tls.change(|tls| tls.session_storage = sessions.clone());
        self.tls.beside(tls)
    }

    /// Applies `change` to the TLS configuration, which keeps its grants.
    fn change(&mut self, change: impl Fn(&mut rustls::ServerConfig)) {
        let mut tls = ServerTls::clone(&self.tls);
        tls.change(change);
        self.tls = self.tls.beside(tls);
    }

    /// quinn-proto's, with the same grants.
    pub(crate) fn to_proto(&self) -> io::Result<Kept<Arc<quinn_proto::ServerConfig>>> {
        use quinn_proto::crypto::rustls::QuicServerConfig;
        self.check()?;
        let quic = |tls: &Arc<rustls::ServerConfig>| {
            let suite = initial_suite(tls.crypto_provider(), "server")?;
            QuicServerConfig::with_initial(tls.clone(), suite)
                .map(Arc::new)
                .map_err(|_| no_tls13("server"))
        };
        let tls = self.endpoint_tls();
        // With the check of the ClientHello that rustls leaves open, and
        // sessions that stand a panic in the application's code.
        let crypto = crate::crypto::ServerCrypto {
            all: quic(&tls.all)?,
            fast_curves: tls.fast_curves.as_ref().map(quic).transpose()?,
        };
        let token_key =
            ring::hkdf::Salt::new(ring::hkdf::HKDF_SHA256, &[]).extract(&*self.token_key);
        let mut cfg = quinn_proto::ServerConfig::new(Arc::new(crypto), Arc::new(token_key));
        cfg.transport_config(Arc::new(self.transport.to_proto()));
        Ok(tls.beside(Arc::new(cfg)))
    }
}

/// What a client needs to connect: its TLS 1.3 configuration (trusted roots,
/// ALPN protocols) and transport settings.
#[derive(Clone)]
pub struct ClientConfig {
    /// With the grants in force where it was made: a verifier, a client's
    /// certificate, a ticket store or a crypto provider in it is code of
    /// that work, and runs with them whoever connects with it, in the driver
    /// of whichever endpoint.
    pub(crate) tls: Kept<Arc<rustls::ClientConfig>>,
    pub(crate) transport: TransportConfig,
    /// Address validation tokens servers gave (NEW_TOKEN), kept across the
    /// connections made with this configuration and its clones, so that a
    /// returning client skips a Retry round trip.
    pub(crate) tokens: Arc<Tokens>,
}

impl ClientConfig {
    /// A client that trusts the certificate authorities in `roots`: TLS 1.3
    /// with rustls' default cipher suites, no client certificate. Name the
    /// protocol to speak with [`alpn`](Self::alpn); a connection is refused
    /// without one. Refused with `GIONG-E3601` when `roots` holds no
    /// certificate that can be used as an authority.
    ///
    /// For the authorities installed on the machine, pass
    /// `giong_tls::system_roots()`.
    pub fn with_roots(
        roots: impl IntoIterator<Item = CertificateDer<'static>>,
    ) -> io::Result<Self> {
        let mut store = rustls::RootCertStore::empty();
        store.add_parsable_certificates(roots);
        if store.is_empty() {
            return Err(error::config(
                "no trusted certificate authority given",
                "pass at least one certificate, for example giong_tls::system_roots()?.",
            ));
        }
        let mut tls = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| error::config(format!("TLS 1.3 is not available: {e}"), "report this."))?
            .with_root_certificates(store)
            .with_no_client_auth();
        tls.kx_selector = &crate::pq::FirstShares;
        Ok(Self::build(tls))
    }

    /// As [`with_roots`](Self::with_roots), from PEM text: a private
    /// authority, or a server's own self-signed certificate (which must not
    /// be marked as an authority, `CA:TRUE`).
    pub fn with_root_pem(pem: &[u8]) -> io::Result<Self> {
        Self::with_roots(pem_certs(pem, "root certificate")?)
    }

    /// Takes a rustls configuration that allows TLS 1.3 and names at least
    /// one ALPN protocol. Refused with `GIONG-E3601` otherwise.
    ///
    /// Needs the `unstable-rustls` feature. Outside the semver promise: the
    /// configuration is the rustls version giong-quic uses, which a minor
    /// release may raise.
    #[cfg(any(test, feature = "unstable-rustls"))]
    pub fn new(tls: rustls::ClientConfig) -> io::Result<Self> {
        if tls.alpn_protocols.is_empty() {
            return Err(no_alpn_client());
        }
        let cfg = Self::build(tls);
        cfg.check()?;
        // As for the server. A name no server has, so that no ticket kept
        // for one is spent.
        let name = "giong.invalid".try_into().expect("a name");
        rustls::quic::ClientConnection::new(
            Arc::clone(&cfg.tls),
            rustls::quic::Version::V1,
            name,
            Vec::new(),
        )
        .map_err(|_| no_tls13("client"))?;
        Ok(cfg)
    }

    fn build(tls: rustls::ClientConfig) -> Self {
        Self {
            tls: Kept::new(Arc::new(tls)),
            transport: TransportConfig::default(),
            tokens: Arc::default(),
        }
    }

    /// The protocols to offer through ALPN, most preferred first, for
    /// example `&[b"h3"]` for HTTP/3. QUIC needs at least one: a connection
    /// with a configuration without one fails with `GIONG-E3601`.
    pub fn alpn(mut self, protocols: &[&[u8]]) -> Self {
        let mut tls = (**self.tls).clone();
        tls.alpn_protocols = alpn_list(protocols);
        self.tls = self.tls.beside(Arc::new(tls));
        self
    }

    /// Replaces the transport settings.
    pub fn transport(mut self, transport: TransportConfig) -> Self {
        self.transport = transport;
        self
    }

    /// Lets [`Endpoint::connect_early`](crate::Endpoint::connect_early)
    /// send 0-RTT data to servers this configuration has a session ticket
    /// for (default off). The tickets are kept in the rustls
    /// configuration's session store, which clones of this configuration
    /// share.
    pub fn early_data(mut self, on: bool) -> Self {
        let mut tls = (**self.tls).clone();
        tls.enable_early_data = on;
        self.tls = self.tls.beside(Arc::new(tls));
        self
    }

    /// Refuses, with `GIONG-E3601`, a configuration that cannot carry QUIC.
    pub(crate) fn check(&self) -> io::Result<()> {
        if self.tls.alpn_protocols.is_empty() {
            return Err(no_alpn_client());
        }
        initial_suite(self.tls.crypto_provider(), "client")?;
        self.transport.check()
    }

    /// quinn-proto's, with the same grants.
    pub(crate) fn to_proto(&self) -> io::Result<Kept<quinn_proto::ClientConfig>> {
        use quinn_proto::crypto::rustls::QuicClientConfig;
        self.check()?;
        let suite = initial_suite(self.tls.crypto_provider(), "client")?;
        let crypto = QuicClientConfig::with_initial(Arc::clone(&self.tls), suite)
            .map_err(|_| no_tls13("client"))?;
        // Whose sessions stand a panic in the application's code.
        let crypto = crate::crypto::ClientCrypto(Arc::new(crypto));
        let mut cfg = quinn_proto::ClientConfig::new(Arc::new(crypto));
        cfg.transport_config(Arc::new(self.transport.to_proto()));
        cfg.token_store(self.tokens.clone());
        Ok(self.tls.beside(cfg))
    }
}

/// The suite of Initial packets, AES-128-GCM: QUIC protects them with it
/// whatever the handshake then picks (RFC 9001, 5.2). A provider that has
/// others but not this (ChaCha20 alone) is refused: rustls makes no connection
/// with it, for a server since 0.23.47 and for a client since 0.23.49.
fn initial_suite(
    provider: &rustls::crypto::CryptoProvider,
    side: &str,
) -> io::Result<rustls::quic::Suite> {
    let mut tls13 = provider.cipher_suites.iter().filter_map(|s| s.tls13());
    if tls13.clone().next().is_none() {
        return Err(no_tls13(side));
    }
    tls13
        .find(|s| s.common.suite == rustls::CipherSuite::TLS13_AES_128_GCM_SHA256)
        .and_then(|s| s.quic_suite())
        .ok_or_else(|| no_aes_128_gcm(side))
}

fn no_aes_128_gcm(side: &str) -> io::Error {
    error::config(
        format!(
            "the {side}'s TLS configuration cannot carry QUIC: its cipher suites are without \
             TLS13_AES_128_GCM_SHA256, which protects the first packets of every connection"
        ),
        "keep TLS13_AES_128_GCM_SHA256 in the provider's cipher suites; put the one you want \
         before it.",
    )
}

fn no_tls13(side: &str) -> io::Error {
    error::config(
        format!(
            "the {side}'s TLS configuration cannot carry QUIC: it allows no TLS 1.3, or no cipher \
             suite of it"
        ),
        "enable TLS 1.3 (with_protocol_versions(&[&rustls::version::TLS13])) and a TLS 1.3 \
         cipher suite that QUIC allows.",
    )
}

fn no_alpn_server() -> io::Error {
    error::config(
        "the server's TLS configuration names no ALPN protocol, which QUIC requires",
        "name the protocols with ServerConfig::alpn, for example &[b\"h3\"] for HTTP/3.",
    )
}

fn no_alpn_client() -> io::Error {
    error::config(
        "the client's TLS configuration names no ALPN protocol, which QUIC requires",
        "name the protocol the server speaks with ClientConfig::alpn, for example \
         &[b\"h3\"].",
    )
}

#[cfg(test)]
mod tests {
    use super::{ClientConfig, ResetSecret, ServerConfig};

    /// The second address has its own key, and the same one on another
    /// server or after a restart that binds as many addresses in the same
    /// order, whichever they are there.
    #[test]
    fn each_address_has_a_reset_key_by_its_order() {
        let at = |s: &str| s.parse().unwrap();
        let one = ResetSecret::new([7; 32]);
        assert_eq!(one.at(at("10.0.0.1:443")), [7; 32]);
        let second = one.clone().at(at("[2001:db8::1]:443"));
        let third = one.at(at("10.0.0.1:8443"));
        assert!(second != [7; 32] && third != [7; 32] && second != third);
        assert_eq!(one.at(at("10.0.0.1:443")), [7; 32]);
        assert_eq!(one.at(at("[2001:db8::1]:443")), second);
        let other = ResetSecret::new([7; 32]);
        assert_eq!(other.at(at("10.0.0.2:443")), [7; 32]);
        assert_eq!(other.at(at("[2001:db8::2]:443")), second);
    }

    /// Whichever configuration answers a client: the same protocols, the same
    /// sessions, and early data or not.
    #[test]
    fn what_a_client_lists_changes_nothing_but_the_curves() {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let pem = (key.cert.pem(), key.key_pair.serialize_pem());
        let config = ServerConfig::from_pem(pem.0.as_bytes(), pem.1.as_bytes());
        let config = config.unwrap().alpn(&[b"h3"]);
        for config in [config.clone(), config.early_data(true)] {
            for tls in [config.tls.clone(), config.endpoint_tls()] {
                let (all, fast) = (tls.all.clone(), tls.fast_curves.clone().unwrap());
                assert_eq!(all.alpn_protocols, [b"h3"]);
                assert_eq!(fast.alpn_protocols, all.alpn_protocols);
                assert_eq!(fast.max_early_data_size, all.max_early_data_size);
                let sessions = &all.session_storage;
                assert!(std::sync::Arc::ptr_eq(sessions, &fast.session_storage));
                assert_eq!(fast.crypto_provider().kx_groups.len(), 2);
            }
        }
    }

    /// The key shares of the first group and of X25519, which nearly every
    /// server takes: `pq::FirstShares` picks them, not rustls.
    #[test]
    fn a_client_picks_its_key_shares_itself() {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let config = ClientConfig::with_root_pem(key.cert.pem().as_bytes()).unwrap();
        let picks = format!("{:?}", config.tls.kx_selector);
        assert_eq!(picks, "FirstShares");
    }
}
