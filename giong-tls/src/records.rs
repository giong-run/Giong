//! TLS 1.3 records in the process after rustls' handshake.
//!
//! rustls does the handshake and checks the certificates. Once it is over,
//! a TLS 1.3 connection that uses one of rustls' own (`ring`) cipher suites
//! hands its traffic keys over, as it would to the kernel for kTLS
//! (`dangerous_into_kernel_connection`), and [`Records`] encrypts and
//! decrypts the records from then on, with the same `ring` AEAD rustls would
//! have called. New keys after a `KeyUpdate` come from a server's own key
//! schedule ([`Schedule`], from the traffic secrets caught during its
//! handshake, see [`capture`]); a client keeps rustls' `KernelConnection`,
//! which also takes the session tickets the server sends it.
//!
//! Why: a connection rustls keeps after its handshake holds about 3.4 KiB
//! (the connection itself, 640 bytes of handshake reassembly kept for the
//! connection's life, its state machine, the boxed keys, two queues), and
//! every record goes through its deframer, message types and state machine.
//! What a server keeps here is the two keys, their sequence numbers and its
//! two traffic secrets (352 bytes in all; with rustls' `KernelConnection` it
//! was 1,016); a record costs a header check, the AEAD and the content type.
//!
//! What a record may be follows RFC 8446 section 5 and what rustls accepts:
//! the outer type is always application data, the record at most 2^14 + 256
//! bytes of ciphertext and its plaintext at most 2^14 + 1, padding (zeros
//! after the content type) is removed, alerts and post-handshake messages are
//! handled as rustls handles them, and anything else ends the connection
//! with the alert rustls would send.

use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf;
use rustls::client::{ClientConnectionData, UnbufferedClientConnection};
use rustls::kernel::KernelConnection;
use rustls::pki_types::CertificateDer;
use rustls::server::{ServerConnectionData, UnbufferedServerConnection};
use rustls::{
    AlertDescription, ConnectionTrafficSecrets, Error, HandshakeKind, InvalidMessage,
    PeerMisbehaved, ProtocolVersion, SupportedCipherSuite,
};

// Record content types (RFC 8446, section 5.1).
const ALERT: u8 = 21;
const HANDSHAKE: u8 = 22;
const APPLICATION_DATA: u8 = 23;

// Handshake messages after the handshake.
const NEW_SESSION_TICKET: u8 = 4;
const KEY_UPDATE: u8 = 24;

const ALERT_WARNING: u8 = 1;
const ALERT_FATAL: u8 = 2;
const CLOSE_NOTIFY: u8 = 0;
const USER_CANCELED: u8 = 90;

/// The largest plaintext a record carries (2^14 bytes).
pub(crate) const MAX_PLAINTEXT: usize = 1 << 14;
/// The largest ciphertext a TLS 1.3 record may carry (RFC 8446, 5.2).
const MAX_CIPHERTEXT: usize = MAX_PLAINTEXT + 256;
/// The AEAD tag of every TLS 1.3 suite.
const TAG: usize = 16;
/// What encryption adds to a record: the header, the content type, the tag.
pub(crate) const OVERHEAD: usize = 5 + 1 + TAG;
/// The longest post-handshake message accepted, as rustls' limit.
const MAX_HANDSHAKE_MESSAGE: usize = 0xffff;
/// rustls' limits on warning alerts, and on key updates between two
/// records of application data (from BoringSSL).
const WARNINGS: u8 = 4;
const KEY_UPDATES: u8 = 32;

/// Whether connections of a configuration try [`Records`] after their
/// handshake: rustls must allow extracting the secrets, and the environment
/// variable `GIONG_TLS_RECORDS` must not be `rustls` (which keeps every
/// connection with rustls' own record layer, read once per process).
pub(crate) fn allowed(secret_extraction: bool) -> bool {
    static RUSTLS_ONLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    secret_extraction
        && !*RUSTLS_ONLY
            .get_or_init(|| std::env::var_os("GIONG_TLS_RECORDS").is_some_and(|v| v == "rustls"))
}

/// Whether a connection whose handshake is over may move to [`Records`]:
/// TLS 1.3 with one of its three standard suites, whose AEADs [`Key`] runs
/// with `ring` (whichever provider did the handshake: *ring*, or aws-lc-rs
/// with the `post-quantum` feature). Suites in FIPS mode stay with rustls,
/// since their cryptography must stay the FIPS module's. The suite is
/// known by its identifier, not by the address of rustls' static: the
/// compiler may copy the data a static points to, so two references to the
/// same suite can differ.
pub(crate) fn takes(version: Option<ProtocolVersion>, suite: Option<SupportedCipherSuite>) -> bool {
    use rustls::CipherSuite;
    if version != Some(ProtocolVersion::TLSv1_3) {
        return false;
    }
    let Some(SupportedCipherSuite::Tls13(suite)) = suite else {
        return false;
    };
    !suite.fips()
        && matches!(
            suite.common.suite,
            CipherSuite::TLS13_AES_128_GCM_SHA256
                | CipherSuite::TLS13_AES_256_GCM_SHA384
                | CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
        )
}

/// One direction's key: the AEAD key, the IV and the next record's sequence
/// number.
///
/// `ring` expands an AES-GCM key into about 540 bytes (round keys and the
/// GHASH table); an idle connection gives that back ([`Records::idle`]) and
/// keeps the key's own bytes, from which the next record builds it again.
struct Key {
    sealing: Option<Box<LessSafeKey>>,
    algorithm: &'static aead::Algorithm,
    secret: Secret<32>,
    iv: [u8; aead::NONCE_LEN],
    seq: u64,
}

/// Secret bytes, up to `N`: a key (16 or 32) or a traffic secret (32 or
/// 48), zeroed when dropped.
pub(crate) struct Secret<const N: usize> {
    bytes: [u8; N],
    len: u8,
}

impl<const N: usize> Secret<N> {
    /// `None` if `bytes` is longer than `N`.
    fn new(bytes: &[u8]) -> Option<Self> {
        let mut secret = Secret {
            bytes: [0; N],
            len: u8::try_from(bytes.len()).ok()?,
        };
        secret.bytes.get_mut(..bytes.len())?.copy_from_slice(bytes);
        Some(secret)
    }

    fn get(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        for b in &mut self.bytes {
            // SAFETY: a write to a byte this struct owns; volatile, so that
            // it is not left out as a dead store.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

impl Key {
    fn new(seq: u64, secrets: &ConnectionTrafficSecrets) -> Result<Self, Error> {
        let (algorithm, key, iv) = match secrets {
            ConnectionTrafficSecrets::Aes128Gcm { key, iv } => (&aead::AES_128_GCM, key, iv),
            ConnectionTrafficSecrets::Aes256Gcm { key, iv } => (&aead::AES_256_GCM, key, iv),
            ConnectionTrafficSecrets::Chacha20Poly1305 { key, iv } => {
                (&aead::CHACHA20_POLY1305, key, iv)
            }
            _ => {
                return Err(Error::General(
                    "a key of a cipher suite records cannot use".into(),
                ))
            }
        };
        let iv = iv
            .as_ref()
            .try_into()
            .map_err(|_| Error::General("an IV of the wrong length".into()))?;
        Self::from_parts(seq, algorithm, key.as_ref(), iv)
    }

    fn from_parts(
        seq: u64,
        algorithm: &'static aead::Algorithm,
        key: &[u8],
        iv: [u8; aead::NONCE_LEN],
    ) -> Result<Self, Error> {
        let secret = Secret::new(key)
            .filter(|_| key.len() == algorithm.key_len())
            .ok_or_else(|| Error::General("a key of the wrong length".into()))?;
        let mut key = Key {
            sealing: None,
            algorithm,
            secret,
            iv,
            seq,
        };
        key.aead()?;
        Ok(key)
    }

    /// The AEAD key, built from the secret if the connection was idle.
    #[inline]
    fn aead(&mut self) -> Result<&LessSafeKey, Error> {
        if self.sealing.is_none() {
            self.sealing = Some(self.build()?);
        }
        Ok(self.sealing.as_deref().expect("built"))
    }

    #[cold]
    fn build(&self) -> Result<Box<LessSafeKey>, Error> {
        let key = UnboundKey::new(self.algorithm, self.secret.get())
            .map_err(|_| Error::General("a key of the wrong length".into()))?;
        Ok(Box::new(LessSafeKey::new(key)))
    }

    /// The nonce of the next record (RFC 8446, section 5.3): the IV with
    /// the sequence number XORed into its last eight bytes.
    fn nonce(&self) -> Nonce {
        let mut nonce = self.iv;
        for (n, s) in nonce[4..].iter_mut().zip(self.seq.to_be_bytes()) {
            *n ^= s;
        }
        Nonce::assume_unique_for_key(nonce)
    }
}

/// What makes the next keys after a `KeyUpdate`: a server's own key
/// schedule, or rustls' `KernelConnection`.
enum Peer {
    /// A server whose traffic secrets rustls logged during the handshake
    /// (see [`capture`]): rustls' connection is dropped, and what an idle
    /// HTTPS connection keeps falls by about 780 bytes (rustls'
    /// `KernelConnection` is 560 bytes, most of it QUIC state a TCP
    /// connection never uses, and its key schedule 224 more).
    Server(Schedule),
    /// A server whose secrets were not caught (a configuration made
    /// elsewhere, as for kTLS): rustls keeps the key schedule.
    ServerRustls(Box<KernelConnection<ServerConnectionData>>),
    /// A client: rustls also takes the server's session tickets.
    Client(Box<KernelConnection<ClientConnectionData>>),
    /// Handed over from another process without a key schedule (rustls
    /// kept it there, see `handoff`): the keys cannot change.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    HandedOver { server: bool },
}

impl Peer {
    fn next_key(&mut self, sending: bool) -> Result<Key, Error> {
        let (seq, secrets) = match (self, sending) {
            (Peer::Server(s), _) => return s.next_key(sending),
            (Peer::ServerRustls(c), true) => c.update_tx_secret()?,
            (Peer::ServerRustls(c), false) => c.update_rx_secret()?,
            (Peer::Client(c), true) => c.update_tx_secret()?,
            (Peer::Client(c), false) => c.update_rx_secret()?,
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            (Peer::HandedOver { .. }, _) => {
                return Err(Error::General(
                    "the keys of a connection handed over from another process cannot change"
                        .into(),
                ))
            }
        };
        Key::new(seq, &secrets)
    }
}

/// A TLS 1.3 server's key schedule after the handshake (RFC 8446, section
/// 7): the two application traffic secrets, from which a `KeyUpdate` makes
/// the next ones (7.2) and their keys (7.3), with `ring`'s HKDF. What
/// rustls' `KernelConnection` does, without the rest of what it holds.
struct Schedule {
    hkdf: hkdf::Algorithm,
    aead: &'static aead::Algorithm,
    rx: Secret<48>,
    tx: Secret<48>,
}

impl Schedule {
    /// The server's schedule from the secrets caught during its handshake,
    /// if they are the ones `secrets` (rustls' sending key) came from.
    fn server(traffic: &capture::Traffic, secrets: &ConnectionTrafficSecrets) -> Option<Self> {
        let (aead, hkdf, iv) = match secrets {
            ConnectionTrafficSecrets::Aes128Gcm { iv, .. } => {
                (&aead::AES_128_GCM, hkdf::HKDF_SHA256, iv)
            }
            ConnectionTrafficSecrets::Aes256Gcm { iv, .. } => {
                (&aead::AES_256_GCM, hkdf::HKDF_SHA384, iv)
            }
            ConnectionTrafficSecrets::Chacha20Poly1305 { iv, .. } => {
                (&aead::CHACHA20_POLY1305, hkdf::HKDF_SHA256, iv)
            }
            _ => return None,
        };
        let hash_len = hkdf.hmac_algorithm().digest_algorithm().output_len();
        if traffic.client.get().len() != hash_len || traffic.server.get().len() != hash_len {
            return None;
        }
        // The IV of the sending key, made again from the caught server
        // secret: it matches only if the secrets are this connection's.
        let mut check = [0; aead::NONCE_LEN];
        expand_label(hkdf, traffic.server.get(), b"iv", &mut check);
        if check != *iv.as_ref() {
            return None;
        }
        Some(Schedule {
            hkdf,
            aead,
            rx: Secret::new(traffic.client.get())?,
            tx: Secret::new(traffic.server.get())?,
        })
    }

    /// Moves one direction to its next traffic secret and returns its key,
    /// whose records count from 0.
    fn next_key(&mut self, sending: bool) -> Result<Key, Error> {
        let secret = if sending { &mut self.tx } else { &mut self.rx };
        let mut next = Secret::<48> {
            bytes: [0; 48],
            len: secret.len,
        };
        expand_label(
            self.hkdf,
            secret.get(),
            b"traffic upd",
            &mut next.bytes[..usize::from(secret.len)],
        );
        *secret = next;
        let mut key = Secret::<32> {
            bytes: [0; 32],
            len: self.aead.key_len() as u8,
        };
        let mut iv = [0; aead::NONCE_LEN];
        let len = usize::from(key.len);
        expand_label(self.hkdf, secret.get(), b"key", &mut key.bytes[..len]);
        expand_label(self.hkdf, secret.get(), b"iv", &mut iv);
        Key::from_parts(0, self.aead, key.get(), iv)
    }
}

/// HKDF-Expand-Label(secret, label, "", out.len()) (RFC 8446, section 7.1).
fn expand_label(algorithm: hkdf::Algorithm, secret: &[u8], label: &[u8], out: &mut [u8]) {
    struct Len(usize);
    impl hkdf::KeyType for Len {
        fn len(&self) -> usize {
            self.0
        }
    }
    let length = (out.len() as u16).to_be_bytes();
    let label_len = [(b"tls13 ".len() + label.len()) as u8];
    let info: [&[u8]; 5] = [&length, &label_len, b"tls13 ", label, &[0]];
    hkdf::Prk::new_less_safe(algorithm, secret)
        .expand(&info, Len(out.len()))
        .and_then(|okm| okm.fill(out))
        .expect("at most 255 hash lengths");
}

/// Catching a server's application traffic secrets as rustls makes them.
///
/// rustls hands them to the configuration's `KeyLog` (as it does for
/// `SSLKEYLOGFILE`) and to nothing else a caller can reach. A server
/// configuration of this crate gets a [`Catcher`] in front of its own
/// `KeyLog`; while a connection that will move to [`Records`] has rustls
/// process its records, the thread is armed ([`arm`]), and the secrets
/// rustls makes on that call are taken ([`take`]) into the connection
/// before anything else runs on the thread. [`Schedule::server`] then
/// checks they are this connection's. Secrets caught nowhere else are
/// never kept: arming drops what an earlier call left.
pub(crate) mod capture {
    use std::cell::RefCell;
    use std::sync::Arc;

    use rustls::KeyLog;

    use super::Secret;

    const CLIENT: &str = "CLIENT_TRAFFIC_SECRET_0";
    const SERVER: &str = "SERVER_TRAFFIC_SECRET_0";

    /// A server's first application traffic secrets.
    pub(crate) struct Traffic {
        pub(super) client: Secret<48>,
        pub(super) server: Secret<48>,
    }

    #[derive(Default)]
    struct Caught {
        armed: bool,
        client: Option<Secret<48>>,
        server: Option<Secret<48>>,
    }

    thread_local! {
        static CAUGHT: RefCell<Caught> = RefCell::new(Caught::default());
    }

    /// The thread catches the next secrets rustls logs.
    pub(crate) fn arm() {
        CAUGHT.with(|c| {
            *c.borrow_mut() = Caught {
                armed: true,
                ..Caught::default()
            }
        });
    }

    /// Disarms the thread; returns both secrets if they were caught.
    pub(crate) fn take() -> Option<Traffic> {
        CAUGHT.with(|c| {
            let caught = std::mem::take(&mut *c.borrow_mut());
            Some(Traffic {
                client: caught.client?,
                server: caught.server?,
            })
        })
    }

    /// The `KeyLog` of a server configuration: catches the two secrets on
    /// an armed thread, and passes everything on to the configuration's
    /// own `KeyLog` as before.
    #[derive(Debug)]
    pub(crate) struct Catcher {
        inner: Arc<dyn KeyLog>,
    }

    impl Catcher {
        /// Puts a catcher in front of `config`'s `KeyLog`, once.
        pub(crate) fn install(config: &mut rustls::ServerConfig) {
            if config.key_log.will_log(MARK) {
                return;
            }
            config.key_log = Arc::new(Catcher {
                inner: config.key_log.clone(),
            });
        }
    }

    /// A label no rustls secret has: a catcher says it logs it, which is
    /// how [`Catcher::install`] knows one is in place.
    const MARK: &str = "GIONG_TLS_CATCHER";

    impl KeyLog for Catcher {
        fn log(&self, label: &str, client_random: &[u8], secret: &[u8]) {
            if label == CLIENT || label == SERVER {
                CAUGHT.with(|c| {
                    let mut c = c.borrow_mut();
                    if c.armed {
                        let slot = if label == CLIENT {
                            &mut c.client
                        } else {
                            &mut c.server
                        };
                        *slot = Secret::new(secret);
                    }
                });
            }
            if self.inner.will_log(label) {
                self.inner.log(label, client_random, secret);
            }
        }

        fn will_log(&self, label: &str) -> bool {
            label == MARK
                || ((label == CLIENT || label == SERVER) && CAUGHT.with(|c| c.borrow().armed))
                || self.inner.will_log(label)
        }
    }
}

/// A failure while reading: the error, and the alert to send for it.
pub(crate) struct Failure {
    pub(crate) error: Error,
    pub(crate) alert: Option<AlertDescription>,
}

fn fail(alert: AlertDescription, error: impl Into<Error>) -> Failure {
    Failure {
        error: error.into(),
        alert: Some(alert),
    }
}

/// What [`Records::open`] did with the bytes it was given.
pub(crate) struct Opened {
    /// Bytes of whole records it used; the rest is the start of a record.
    pub(crate) used: usize,
    /// The peer's `close_notify` arrived: nothing after it is read.
    pub(crate) closed: bool,
}

/// A TLS 1.3 connection after its handshake (see the module's comment).
pub(crate) struct Records {
    rx: Key,
    tx: Key,
    peer: Peer,
    /// The sending key changes (a `KeyUpdate`) before its sequence number
    /// reaches this: the suite's confidentiality limit.
    record_limit: u64,
    /// Part of a post-handshake message spread over records.
    handshake: Vec<u8>,
    alpn: Option<Box<[u8]>>,
    peer_certificates: Option<Vec<CertificateDer<'static>>>,
    resumed: bool,
    warnings_left: u8,
    key_updates_left: u8,
    /// A `KeyUpdate` answering the peer's request was queued, and no data
    /// was sent since: further requests change nothing (RFC 8446, 4.6.3:
    /// "an implementation which receives multiple KeyUpdates while it is
    /// silent [responds] with a single update", as rustls does). Without
    /// it, a peer that asks again and again and never reads would make
    /// this side queue an answer per request.
    answered: bool,
}

impl Records {
    /// Takes over a server connection whose handshake is over. The caller
    /// has checked [`takes`] and that rustls holds no received bytes.
    /// `traffic`: the secrets caught during its handshake (see
    /// [`capture`]), if any; without them rustls keeps the key schedule.
    pub(crate) fn server(
        conn: UnbufferedServerConnection,
        traffic: Option<capture::Traffic>,
    ) -> Result<Self, Error> {
        let settled = describe(&conn);
        let (secrets, kernel) = conn.dangerous_into_kernel_connection()?;
        let schedule = traffic.and_then(|t| Schedule::server(&t, &secrets.tx.1));
        let peer = match schedule {
            Some(schedule) => {
                drop(kernel);
                Peer::Server(schedule)
            }
            None => Peer::ServerRustls(Box::new(kernel)),
        };
        Self::new(secrets, peer, settled)
    }

    /// [`server`](Self::server) for a client connection.
    pub(crate) fn client(conn: UnbufferedClientConnection) -> Result<Self, Error> {
        let settled = describe(&conn);
        let (secrets, kernel) = conn.dangerous_into_kernel_connection()?;
        Self::new(secrets, Peer::Client(Box::new(kernel)), settled)
    }

    fn new(secrets: rustls::ExtractedSecrets, peer: Peer, settled: Settled) -> Result<Self, Error> {
        let (tx_seq, tx) = &secrets.tx;
        let (rx_seq, rx) = &secrets.rx;
        Ok(Records {
            rx: Key::new(*rx_seq, rx)?,
            tx: Key::new(*tx_seq, tx)?,
            peer,
            record_limit: settled.record_limit,
            handshake: Vec::new(),
            alpn: settled.alpn,
            peer_certificates: settled.peer_certificates,
            resumed: settled.resumed,
            warnings_left: WARNINGS,
            key_updates_left: KEY_UPDATES,
            answered: false,
        })
    }

    pub(crate) fn is_server(&self) -> bool {
        match self.peer {
            Peer::Server(_) | Peer::ServerRustls(_) => true,
            Peer::Client(_) => false,
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            Peer::HandedOver { server } => server,
        }
    }

    /// The connection is idle: the expanded keys go back (see [`Key`]).
    pub(crate) fn idle(&mut self) {
        self.rx.sealing = None;
        self.tx.sealing = None;
    }

    pub(crate) fn alpn_protocol(&self) -> Option<&[u8]> {
        self.alpn.as_deref()
    }

    pub(crate) fn peer_certificates(&self) -> Option<&[CertificateDer<'static>]> {
        self.peer_certificates.as_deref()
    }

    pub(crate) fn handshake_kind(&self) -> HandshakeKind {
        if self.resumed {
            HandshakeKind::Resumed
        } else {
            HandshakeKind::Full
        }
    }

    /// Decrypts the whole records at the start of `input`: application data
    /// is appended to `plain`, records this side owes in answer (a
    /// `KeyUpdate` the peer asked for) to `queued`. Stops at the first
    /// incomplete record, or after `close_notify`. On failure `plain` keeps
    /// the data of the records before the one that failed.
    pub(crate) fn open(
        &mut self,
        input: &[u8],
        plain: &mut Vec<u8>,
        queued: &mut Vec<u8>,
    ) -> Result<Opened, Failure> {
        let mut used = 0;
        while let Some(header) = input.get(used..used + 5) {
            let header: [u8; 5] = header.try_into().expect("five bytes");
            let len = usize::from(u16::from_be_bytes([header[3], header[4]]));
            if header[0] != APPLICATION_DATA {
                return Err(fail(
                    AlertDescription::UnexpectedMessage,
                    InvalidMessage::InvalidContentType,
                ));
            }
            if header[1] != 3 {
                return Err(fail(
                    AlertDescription::DecodeError,
                    InvalidMessage::UnknownProtocolVersion,
                ));
            }
            if len > MAX_CIPHERTEXT {
                return Err(fail(
                    AlertDescription::RecordOverflow,
                    Error::PeerSentOversizedRecord,
                ));
            }
            let Some(body) = input.get(used + 5..used + 5 + len) else {
                break;
            };
            used += 5 + len;
            let (typ, n) = self.open_record(header, body, plain)?;
            if typ == APPLICATION_DATA {
                if !self.handshake.is_empty() {
                    return Err(interleaved());
                }
                self.key_updates_left = KEY_UPDATES;
                continue;
            }
            // Not data: the record's plaintext is at the end of `plain`.
            let start = plain.len() - n;
            let data = plain[start..].to_vec();
            plain.truncate(start);
            match typ {
                ALERT => {
                    if !self.handshake.is_empty() {
                        return Err(interleaved());
                    }
                    if self.alert(&data)? {
                        return Ok(Opened { used, closed: true });
                    }
                }
                HANDSHAKE => self.handshake_record(&data, queued)?,
                _ => {
                    return Err(fail(
                        AlertDescription::UnexpectedMessage,
                        InvalidMessage::InvalidContentType,
                    ))
                }
            }
        }
        Ok(Opened {
            used,
            closed: false,
        })
    }

    /// Decrypts one record onto the end of `plain` and returns its content
    /// type and the length of its plaintext there.
    fn open_record(
        &mut self,
        header: [u8; 5],
        body: &[u8],
        plain: &mut Vec<u8>,
    ) -> Result<(u8, usize), Failure> {
        let nonce = self.rx.nonce();
        let key = self
            .rx
            .aead()
            .map_err(|e| fail(AlertDescription::InternalError, e))?;
        let start = plain.len();
        plain.extend_from_slice(body);
        let opened = key
            .open_in_place(nonce, Aad::from(header), &mut plain[start..])
            .map(|p| p.len());
        let Ok(opened) = opened else {
            plain.truncate(start);
            return Err(fail(AlertDescription::BadRecordMac, Error::DecryptError));
        };
        self.rx.seq = match self.rx.seq.checked_add(1) {
            Some(seq) => seq,
            None => {
                plain.truncate(start);
                return Err(fail(AlertDescription::InternalError, Error::DecryptError));
            }
        };
        if opened > MAX_PLAINTEXT + 1 {
            plain.truncate(start);
            return Err(fail(
                AlertDescription::RecordOverflow,
                Error::PeerSentOversizedRecord,
            ));
        }
        // The content type is the last byte that is not zero; zeros after
        // it are padding.
        let mut end = start + opened;
        while end > start && plain[end - 1] == 0 {
            end -= 1;
        }
        if end == start {
            plain.truncate(start);
            return Err(fail(
                AlertDescription::UnexpectedMessage,
                PeerMisbehaved::IllegalTlsInnerPlaintext,
            ));
        }
        let typ = plain[end - 1];
        plain.truncate(end - 1);
        Ok((typ, end - 1 - start))
    }

    /// An alert from the peer, handled as rustls handles it: `true` for
    /// `close_notify`.
    fn alert(&mut self, data: &[u8]) -> Result<bool, Failure> {
        let &[level, description] = data else {
            return Err(fail(
                AlertDescription::DecodeError,
                InvalidMessage::MessageTooShort,
            ));
        };
        if level != ALERT_WARNING && level != ALERT_FATAL {
            return Err(fail(
                AlertDescription::IllegalParameter,
                InvalidMessage::UnexpectedMessage("an alert of an unknown level"),
            ));
        }
        if description == CLOSE_NOTIFY {
            return Ok(true);
        }
        let received = Error::AlertReceived(AlertDescription::from(description));
        if level == ALERT_FATAL {
            return Err(Failure {
                error: received,
                alert: None,
            });
        }
        if self.warnings_left == 0 {
            return Err(fail(
                AlertDescription::DecodeError,
                PeerMisbehaved::TooManyWarningAlertsReceived,
            ));
        }
        self.warnings_left -= 1;
        // TLS 1.3 has no warnings, except user_canceled.
        if description != USER_CANCELED {
            return Err(fail(AlertDescription::DecodeError, received));
        }
        Ok(false)
    }

    /// Handshake messages after the handshake: session tickets (to a
    /// client) and key updates. A message may be spread over records.
    fn handshake_record(&mut self, data: &[u8], queued: &mut Vec<u8>) -> Result<(), Failure> {
        if data.is_empty() {
            return Err(fail(
                AlertDescription::UnexpectedMessage,
                InvalidMessage::InvalidEmptyPayload,
            ));
        }
        let mut messages = std::mem::take(&mut self.handshake);
        messages.extend_from_slice(data);
        let mut at = 0;
        while let &[typ, a, b, c, ..] = &messages[at..] {
            let len = u32::from_be_bytes([0, a, b, c]) as usize;
            if len > MAX_HANDSHAKE_MESSAGE {
                return Err(fail(
                    AlertDescription::DecodeError,
                    InvalidMessage::HandshakePayloadTooLarge,
                ));
            }
            let Some(body) = messages.get(at + 4..at + 4 + len) else {
                break;
            };
            at += 4 + len;
            let last_in_record = at == messages.len();
            match typ {
                NEW_SESSION_TICKET => match &mut self.peer {
                    Peer::Client(c) => c
                        .handle_new_session_ticket(body)
                        .map_err(|e| fail(AlertDescription::DecodeError, e))?,
                    Peer::Server(_) | Peer::ServerRustls(_) => return Err(unexpected_handshake()),
                    // A ticket for a session this process cannot store: the
                    // connection goes on, the ticket is dropped.
                    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
                    Peer::HandedOver { server: false } => {}
                    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
                    Peer::HandedOver { server: true } => return Err(unexpected_handshake()),
                },
                KEY_UPDATE => {
                    // The keys change after this message, so it has to end
                    // its record (RFC 8446, section 5.1).
                    if !last_in_record {
                        return Err(fail(
                            AlertDescription::UnexpectedMessage,
                            PeerMisbehaved::KeyEpochWithPendingFragment,
                        ));
                    }
                    let requested = match body {
                        [0] => false,
                        [1] => true,
                        [_] => {
                            return Err(fail(
                                AlertDescription::IllegalParameter,
                                InvalidMessage::InvalidKeyUpdate,
                            ))
                        }
                        _ => {
                            return Err(fail(
                                AlertDescription::DecodeError,
                                InvalidMessage::InvalidKeyUpdate,
                            ))
                        }
                    };
                    self.peer_key_update(requested, queued)?;
                }
                _ => return Err(unexpected_handshake()),
            }
        }
        messages.drain(..at);
        self.handshake = messages;
        Ok(())
    }

    /// The peer's `KeyUpdate`: its next record uses the next key. If it asks
    /// for one back, this side's goes into `queued` now, under the old key,
    /// and this side sends with the next key after it.
    fn peer_key_update(&mut self, requested: bool, queued: &mut Vec<u8>) -> Result<(), Failure> {
        if self.key_updates_left == 0 {
            return Err(fail(
                AlertDescription::UnexpectedMessage,
                PeerMisbehaved::TooManyKeyUpdateRequests,
            ));
        }
        self.key_updates_left -= 1;
        self.rx = self
            .peer
            .next_key(false)
            .map_err(|e| fail(AlertDescription::InternalError, e))?;
        if requested && !self.answered {
            self.update_sending_key(queued)
                .map_err(|e| fail(AlertDescription::InternalError, e))?;
            self.answered = true;
        }
        Ok(())
    }

    /// Sends a `KeyUpdate` that asks for none back, and moves to the next
    /// sending key.
    fn update_sending_key(&mut self, out: &mut Vec<u8>) -> Result<(), Error> {
        self.seal_record(HANDSHAKE, &[KEY_UPDATE, 0, 0, 1, 0], out)?;
        self.tx = self.peer.next_key(true)?;
        Ok(())
    }

    /// Encrypts `data` into records of application data appended to `out`.
    pub(crate) fn seal(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        out.reserve(data.len() + data.len().div_ceil(MAX_PLAINTEXT) * OVERHEAD);
        for piece in data.chunks(MAX_PLAINTEXT) {
            self.seal_record(APPLICATION_DATA, piece, out)?;
        }
        Ok(())
    }

    /// Appends the alert `description` (a warning for `close_notify`, fatal
    /// otherwise) to `out`. Best effort.
    pub(crate) fn seal_alert(&mut self, description: AlertDescription, out: &mut Vec<u8>) {
        let description = u8::from(description);
        let level = if description == CLOSE_NOTIFY {
            ALERT_WARNING
        } else {
            ALERT_FATAL
        };
        let _ = self.seal_record(ALERT, &[level, description], out);
    }

    /// Encrypts one record of type `typ` onto the end of `out`. The sending
    /// key changes first if this record would reach its limit.
    fn seal_record(&mut self, typ: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        debug_assert!(payload.len() <= MAX_PLAINTEXT);
        // One record below the limit: the KeyUpdate needs the old key.
        if typ == APPLICATION_DATA {
            if self.tx.seq.saturating_add(1) >= self.record_limit {
                self.update_sending_key(out)?;
            }
            self.answered = false;
        }
        let len = payload.len() + 1 + TAG;
        let header = [APPLICATION_DATA, 3, 3, (len >> 8) as u8, len as u8];
        let nonce = self.tx.nonce();
        let key = self.tx.aead()?;
        let start = out.len();
        out.extend_from_slice(&header);
        out.extend_from_slice(payload);
        out.push(typ);
        let sealed =
            key.seal_in_place_separate_tag(nonce, Aad::from(header), &mut out[start + 5..]);
        match sealed {
            Ok(tag) => out.extend_from_slice(tag.as_ref()),
            Err(_) => {
                out.truncate(start);
                return Err(Error::EncryptError);
            }
        }
        self.tx.seq = self.tx.seq.checked_add(1).ok_or(Error::EncryptError)?;
        Ok(())
    }
}

fn interleaved() -> Failure {
    fail(
        AlertDescription::UnexpectedMessage,
        PeerMisbehaved::KeyEpochWithPendingFragment,
    )
}

fn unexpected_handshake() -> Failure {
    fail(
        AlertDescription::UnexpectedMessage,
        Error::General("the peer sent a handshake message not allowed after the handshake".into()),
    )
}

/// What the handshake settled, kept before rustls' connection is consumed.
struct Settled {
    /// The protocol agreed through ALPN.
    alpn: Option<Box<[u8]>>,
    peer_certificates: Option<Vec<CertificateDer<'static>>>,
    resumed: bool,
    /// The suite's confidentiality limit, in records per key.
    record_limit: u64,
}

fn describe<Data>(conn: &rustls::unbuffered::UnbufferedConnectionCommon<Data>) -> Settled {
    let limit = match conn.negotiated_cipher_suite() {
        Some(SupportedCipherSuite::Tls13(s)) => s.common.confidentiality_limit,
        Some(SupportedCipherSuite::Tls12(s)) => s.common.confidentiality_limit,
        None => 0,
    };
    Settled {
        alpn: conn.alpn_protocol().map(Box::from),
        peer_certificates: conn.peer_certificates().map(<[_]>::to_vec),
        resumed: conn.handshake_kind() == Some(HandshakeKind::Resumed),
        record_limit: limit,
    }
}

#[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
mod handoff {
    use std::io;

    use super::*;
    use crate::handoff::{invalid, Reader};

    /// Suite identifiers in the state.
    const AES_128_GCM: u8 = 1;
    const AES_256_GCM: u8 = 2;
    const CHACHA20_POLY1305: u8 = 3;

    /// No ALPN protocol, no peer certificates.
    const NONE: u16 = u16::MAX;

    impl Key {
        fn export(&self, out: &mut Vec<u8>) {
            let secret = &self.secret.bytes[..usize::from(self.secret.len)];
            out.push(self.secret.len);
            out.extend_from_slice(secret);
            out.extend_from_slice(&self.iv);
            out.extend_from_slice(&self.seq.to_be_bytes());
        }

        fn import(r: &mut Reader<'_>, algorithm: &'static aead::Algorithm) -> io::Result<Self> {
            let len = usize::from(r.u8()?);
            if len != algorithm.key_len() || len > 32 {
                return Err(invalid("a key of the wrong length"));
            }
            let mut secret = Secret {
                bytes: [0; 32],
                len: len as u8,
            };
            secret.bytes[..len].copy_from_slice(r.take(len)?);
            let iv = r.take(aead::NONCE_LEN)?.try_into().expect("12");
            let seq = r.u64()?;
            Ok(Key {
                // Built at the first record, as after an idle period.
                sealing: None,
                algorithm,
                secret,
                iv,
                seq,
            })
        }
    }

    impl Records {
        /// Whether the connection can be handed over now: no
        /// post-handshake message half received.
        pub(crate) fn can_hand_over(&self) -> bool {
            self.handshake.is_empty()
        }

        /// Appends the state another process needs to go on with the
        /// connection (see `crate::handoff`).
        pub(crate) fn export(&self, out: &mut Vec<u8>) {
            let suite = if *self.rx.algorithm == aead::AES_128_GCM {
                AES_128_GCM
            } else if *self.rx.algorithm == aead::AES_256_GCM {
                AES_256_GCM
            } else {
                CHACHA20_POLY1305
            };
            out.push(u8::from(!self.is_server()));
            out.push(suite);
            out.push(u8::from(self.resumed));
            out.push(self.warnings_left);
            out.extend_from_slice(&self.record_limit.to_be_bytes());
            self.rx.export(out);
            self.tx.export(out);
            match &self.alpn {
                Some(alpn) => {
                    out.extend_from_slice(&(alpn.len() as u16).to_be_bytes());
                    out.extend_from_slice(alpn);
                }
                None => out.extend_from_slice(&NONE.to_be_bytes()),
            }
            match &self.peer_certificates {
                Some(certs) => {
                    out.extend_from_slice(&(certs.len() as u16).to_be_bytes());
                    for cert in certs {
                        out.extend_from_slice(&(cert.len() as u32).to_be_bytes());
                        out.extend_from_slice(cert);
                    }
                }
                None => out.extend_from_slice(&NONE.to_be_bytes()),
            }
            // A server's own key schedule: the two traffic secrets, so that
            // the next process can follow a `KeyUpdate`. Zero: none.
            match &self.peer {
                Peer::Server(schedule) => {
                    out.push(schedule.rx.len);
                    out.extend_from_slice(schedule.rx.get());
                    out.extend_from_slice(schedule.tx.get());
                }
                _ => out.push(0),
            }
        }

        /// The connection [`export`](Self::export) wrote.
        pub(crate) fn import(r: &mut Reader<'_>) -> io::Result<Self> {
            let server = match r.u8()? {
                0 => true,
                1 => false,
                _ => return Err(invalid("an unknown side")),
            };
            let algorithm = match r.u8()? {
                AES_128_GCM => &aead::AES_128_GCM,
                AES_256_GCM => &aead::AES_256_GCM,
                CHACHA20_POLY1305 => &aead::CHACHA20_POLY1305,
                _ => return Err(invalid("an unknown cipher suite")),
            };
            let resumed = r.u8()? != 0;
            let warnings_left = r.u8()?.min(WARNINGS);
            let record_limit = r.u64()?;
            let rx = Key::import(r, algorithm)?;
            let tx = Key::import(r, algorithm)?;
            let alpn = match r.u16()? {
                NONE => None,
                len => Some(Box::from(r.take(usize::from(len))?)),
            };
            let peer_certificates = match r.u16()? {
                NONE => None,
                n => {
                    let mut certs = Vec::with_capacity(usize::from(n).min(16));
                    for _ in 0..n {
                        let len = r.u32()? as usize;
                        certs.push(CertificateDer::from(r.take(len)?.to_vec()));
                    }
                    Some(certs)
                }
            };
            let peer = match usize::from(r.u8()?) {
                0 => Peer::HandedOver { server },
                len => {
                    let hkdf = if *algorithm == aead::AES_256_GCM {
                        hkdf::HKDF_SHA384
                    } else {
                        hkdf::HKDF_SHA256
                    };
                    let hash_len = hkdf.hmac_algorithm().digest_algorithm().output_len();
                    if !server || len != hash_len {
                        return Err(invalid("a key schedule that does not fit the connection"));
                    }
                    let rx = Secret::new(r.take(len)?).expect("48 bytes at most");
                    let tx = Secret::new(r.take(len)?).expect("48 bytes at most");
                    Peer::Server(Schedule {
                        hkdf,
                        aead: algorithm,
                        rx,
                        tx,
                    })
                }
            };
            Ok(Records {
                rx,
                tx,
                peer,
                record_limit,
                handshake: Vec::new(),
                alpn,
                peer_certificates,
                resumed,
                warnings_left,
                key_updates_left: KEY_UPDATES,
                // At most one more answer than the old process would have
                // sent: a key update answered there is already on the wire.
                answered: false,
            })
        }
    }
}

/// Test and fuzzing support: two connections, a client and a server, made
/// by rustls' handshake in memory and taken over by records.
#[cfg(any(test, fuzzing))]
pub(crate) mod harness {
    use rustls::client::UnbufferedClientConnection;
    use rustls::pki_types::ServerName;
    use rustls::server::UnbufferedServerConnection;

    use super::*;
    use crate::user::User;

    /// A client and a server, handshaken: both [`User`]s hold records (when
    /// `records` is true and the suite allows) or rustls.
    pub(crate) struct Pair {
        pub(crate) client: User,
        pub(crate) server: User,
    }

    impl Pair {
        pub(crate) fn new(
            cert_pem: &[u8],
            key_pem: &[u8],
            client_records: bool,
            server_records: bool,
        ) -> Pair {
            let certs =
                crate::Certificates::from_pem(cert_pem, key_pem).expect("the test certificate");
            let acceptor = crate::TlsAcceptor::with_certificates(&certs).expect("an acceptor");
            let connector = crate::TlsConnector::with_root_pem(cert_pem).expect("a connector");
            Self::with(
                acceptor.config.clone(),
                connector.config.clone(),
                client_records,
                server_records,
            )
        }

        pub(crate) fn with(
            server_config: std::sync::Arc<rustls::ServerConfig>,
            client_config: std::sync::Arc<rustls::ClientConfig>,
            client_records: bool,
            server_records: bool,
        ) -> Pair {
            let name = ServerName::try_from("localhost").expect("a name");
            let server = UnbufferedServerConnection::new(server_config)
                .and_then(|c| User::server(c, server_records))
                .expect("a server");
            let client = UnbufferedClientConnection::new(client_config, name)
                .and_then(|c| User::client(c, client_records))
                .expect("a client");
            let mut pair = Pair { client, server };
            for _ in 0..16 {
                let (to_server, to_client) = pair.exchange();
                if to_server == 0 && to_client == 0 {
                    break;
                }
            }
            assert!(!pair.client.is_handshaking() && !pair.server.is_handshaking());
            pair
        }

        /// Moves the records each side has queued to the other; returns
        /// how many bytes went each way. Fails on any error.
        pub(crate) fn exchange(&mut self) -> (usize, usize) {
            let mut wire = Vec::new();
            self.client.write_tls(&mut wire);
            let to_server = wire.len();
            let mut plain = Vec::new();
            if !wire.is_empty() {
                assert!(
                    self.server.read_tls(&wire, &mut plain).is_ok(),
                    "server read"
                );
            }
            wire.clear();
            self.server.write_tls(&mut wire);
            let to_client = wire.len();
            if !wire.is_empty() {
                assert!(
                    self.client.read_tls(&wire, &mut plain).is_ok(),
                    "client read"
                );
            }
            assert!(plain.is_empty(), "no data during the handshake");
            (to_server, to_client)
        }
    }

    /// Seals `inner` (a TLSInnerPlaintext: content, type, padding) as one
    /// record, as no correct sender but a padding one would.
    pub(crate) fn seal_inner(records: &mut Records, inner: &[u8], out: &mut Vec<u8>) {
        let len = inner.len() + TAG;
        let header = [APPLICATION_DATA, 3, 3, (len >> 8) as u8, len as u8];
        let nonce = records.tx.nonce();
        let key = records.tx.aead().expect("a key");
        let start = out.len();
        out.extend_from_slice(&header);
        out.extend_from_slice(inner);
        let tag = key
            .seal_in_place_separate_tag(nonce, Aad::from(header), &mut out[start + 5..])
            .expect("sealed");
        out.extend_from_slice(tag.as_ref());
        records.tx.seq += 1;
    }

    /// Seals a record of type `typ`.
    pub(crate) fn seal(records: &mut Records, typ: u8, payload: &[u8], out: &mut Vec<u8>) {
        records.seal_record(typ, payload, out).expect("sealed");
    }

    /// Sends a KeyUpdate that asks for one back, and moves to the next key.
    pub(crate) fn request_key_update(records: &mut Records, out: &mut Vec<u8>) {
        records
            .seal_record(HANDSHAKE, &[KEY_UPDATE, 0, 0, 1, 1], out)
            .expect("sealed");
        records.tx = records.peer.next_key(true).expect("next key");
    }

    /// Sends a KeyUpdate that asks for none back.
    pub(crate) fn key_update(records: &mut Records, out: &mut Vec<u8>) {
        records.update_sending_key(out).expect("updated");
    }

    /// Moves `sender`'s sending key, and `receiver`'s matching receiving
    /// key, to one record below the suite's limit: the next record of data
    /// changes keys first.
    #[cfg(test)]
    pub(crate) fn at_limit(sender: &mut Records, receiver: &mut Records) {
        sender.tx.seq = sender.record_limit - 1;
        receiver.rx.seq = sender.record_limit - 1;
    }

    /// Forgets the expanded keys, as an idle connection does.
    pub(crate) fn idle(records: &mut Records) {
        records.idle();
    }
}

/// For the fuzz target and the randomised tests: a server whose records
/// read what `input` makes a client send (data, records of any type and
/// content, key updates, padding, corrupted bytes), fed in pieces of the
/// sizes `piece` picks. Never panics; while every record is well-formed, the
/// server reads exactly the data sent, answers a requested key update the
/// client then reads, and a failure is sticky.
#[cfg(any(test, fuzzing))]
pub fn check_records(
    cert_pem: &[u8],
    key_pem: &[u8],
    input: &[u8],
    mut piece: impl FnMut() -> usize,
) {
    use harness::*;

    let mut pair = Pair::new(cert_pem, key_pem, true, true);
    // The server's tickets.
    let _ = pair.exchange();
    let mut wire = Vec::new();
    let mut expected = Vec::new();
    let mut plain = Vec::new();
    let mut tainted = false;
    let mut failed = false;
    // Key updates since the last record of data: past `KEY_UPDATES` in a
    // row the server refuses them, as it should.
    let mut updates_in_a_row = 0u32;
    // Key updates the server sends back: the client reads no data from the
    // server here, so past `KEY_UPDATES` of them it refuses the next.
    let mut answered = 0u32;
    let mut bytes = input.iter().copied();
    let mut deliver = |pair: &mut Pair,
                       wire: &mut Vec<u8>,
                       plain: &mut Vec<u8>,
                       failed: &mut bool,
                       tainted: bool| {
        let mut at = 0;
        while at < wire.len() {
            let n = (piece() % 4096 + 1).min(wire.len() - at);
            let res = pair.server.read_tls(&wire[at..at + n], plain);
            at += n;
            match res {
                Ok(()) => assert!(!*failed, "a failure is sticky"),
                Err(_) => {
                    assert!(tainted, "well-formed records were refused");
                    *failed = true;
                }
            }
        }
        wire.clear();
        // What the server owes the client (a KeyUpdate) reaches it.
        let mut back = Vec::new();
        pair.server.write_tls(&mut back);
        if !back.is_empty() && !*failed {
            let mut nothing = Vec::new();
            assert!(pair.client.read_tls(&back, &mut nothing).is_ok() || tainted);
            assert!(nothing.is_empty() || tainted);
        }
    };
    while let Some(op) = bytes.next() {
        let client = pair.client.records_mut().expect("records took the client");
        match op % 8 {
            0 | 1 => {
                let len = usize::from(bytes.next().unwrap_or(0)) * 97 % 40_000;
                let data: Vec<u8> = (0..len).map(|i| (i * 31 + len) as u8).collect();
                client.seal(&data, &mut wire).expect("sealed");
                expected.extend_from_slice(&data);
                if !data.is_empty() {
                    updates_in_a_row = 0;
                }
            }
            2 => {
                let typ = bytes.next().unwrap_or(0);
                let len = usize::from(bytes.next().unwrap_or(0));
                let payload: Vec<u8> = bytes.by_ref().take(len).collect();
                seal(client, typ, &payload, &mut wire);
                if typ == APPLICATION_DATA {
                    expected.extend_from_slice(&payload);
                    updates_in_a_row = 0;
                } else {
                    tainted = true;
                }
            }
            3 | 4 => {
                if op % 8 == 3 {
                    key_update(client, &mut wire);
                } else {
                    request_key_update(client, &mut wire);
                    answered += 1;
                }
                updates_in_a_row += 1;
                if updates_in_a_row > u32::from(KEY_UPDATES) || answered > u32::from(KEY_UPDATES) {
                    tainted = true;
                }
            }
            5 => {
                // Data with padding after its content type.
                let pad = usize::from(bytes.next().unwrap_or(0)) * 8;
                let mut inner = b"padded".to_vec();
                inner.push(APPLICATION_DATA);
                inner.resize(inner.len() + pad, 0);
                seal_inner(client, &inner, &mut wire);
                expected.extend_from_slice(b"padded");
                updates_in_a_row = 0;
            }
            6 => {
                // A flipped bit, or bytes no record has.
                let at = usize::from(bytes.next().unwrap_or(0)) << 4;
                match wire.get_mut(at) {
                    Some(b) => *b ^= 1 << (op >> 5),
                    None => wire.extend_from_slice(&[op; 7]),
                }
                tainted = true;
            }
            _ => deliver(&mut pair, &mut wire, &mut plain, &mut failed, tainted),
        }
        if op & 0x80 != 0 {
            if let Some(client) = pair.client.records_mut() {
                idle(client);
            }
            if let Some(server) = pair.server.records_mut() {
                idle(server);
            }
        }
    }
    deliver(&mut pair, &mut wire, &mut plain, &mut failed, tainted);
    if !tainted {
        assert!(!failed);
        assert!(plain == expected, "the server read what the client sent");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustls::crypto::{ring as ring_provider, CryptoProvider};
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::PrivateKeyDer;
    use rustls::{ClientConfig, RootCertStore, ServerConfig, SupportedCipherSuite};

    use super::harness::*;
    use super::*;
    use crate::user::User;

    mod attacks;

    fn cert() -> (String, String) {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        (key.cert.pem(), key.key_pair.serialize_pem())
    }

    /// Configurations allowing only `suite` (and its protocol version).
    fn configs(
        (cert, key): &(String, String),
        suite: SupportedCipherSuite,
    ) -> (Arc<ServerConfig>, Arc<ClientConfig>) {
        let provider = Arc::new(CryptoProvider {
            cipher_suites: vec![suite],
            ..ring_provider::default_provider()
        });
        let version = match suite {
            SupportedCipherSuite::Tls12(_) => &rustls::version::TLS12,
            SupportedCipherSuite::Tls13(_) => &rustls::version::TLS13,
        };
        let chain = CertificateDer::pem_slice_iter(cert.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let mut server = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[version])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                chain.clone(),
                PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap(),
            )
            .unwrap();
        server.enable_secret_extraction = true;
        capture::Catcher::install(&mut server);
        let mut roots = RootCertStore::empty();
        roots.add(chain[0].clone()).unwrap();
        let mut client = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[version])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client.enable_secret_extraction = true;
        (Arc::new(server), Arc::new(client))
    }

    /// rustls' `ring` suites for TLS 1.3.
    fn tls13() -> [SupportedCipherSuite; 3] {
        [
            ring_provider::cipher_suite::TLS13_AES_128_GCM_SHA256,
            ring_provider::cipher_suite::TLS13_AES_256_GCM_SHA384,
            ring_provider::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
        ]
    }

    /// `from` encrypts `data` and `to` reads it back.
    fn send(from: &mut User, to: &mut User, data: &[u8]) -> Vec<u8> {
        let mut wire = Vec::new();
        from.encrypt(data, &mut wire).ok().expect("encrypted");
        from.write_tls(&mut wire);
        let mut plain = Vec::new();
        to.read_tls(&wire, &mut plain).ok().expect("decrypted");
        plain
    }

    fn data(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    #[test]
    fn every_tls13_suite_moves_to_records_and_carries_data_both_ways() {
        let cert = cert();
        for suite in tls13() {
            let (server, client) = configs(&cert, suite);
            let mut pair = Pair::with(server, client, true, true);
            assert!(pair.client.records_mut().is_some(), "{suite:?} client");
            assert!(pair.server.records_mut().is_some(), "{suite:?} server");
            // The server keeps the key schedule itself, rustls' connection
            // gone.
            assert!(
                matches!(pair.server.records_mut().unwrap().peer, Peer::Server(_)),
                "{suite:?} server schedule"
            );
            for len in [
                0,
                1,
                100,
                MAX_PLAINTEXT,
                MAX_PLAINTEXT + 1,
                3 * MAX_PLAINTEXT + 17,
            ] {
                let d = data(len);
                assert_eq!(
                    send(&mut pair.client, &mut pair.server, &d),
                    d,
                    "{suite:?} {len}"
                );
                assert_eq!(
                    send(&mut pair.server, &mut pair.client, &d),
                    d,
                    "{suite:?} {len}"
                );
            }
        }
    }

    #[test]
    fn tls12_stays_with_rustls() {
        let cert = cert();
        let suite = ring_provider::cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256;
        let (server, client) = configs(&cert, suite);
        let mut pair = Pair::with(server, client, true, true);
        assert!(pair.client.records_mut().is_none());
        assert!(pair.server.records_mut().is_none());
        let d = data(20_000);
        assert_eq!(send(&mut pair.client, &mut pair.server, &d), d);
        assert_eq!(send(&mut pair.server, &mut pair.client, &d), d);
    }

    #[test]
    fn records_and_rustls_understand_each_other() {
        let cert = cert();
        for suite in tls13() {
            for (client_records, server_records) in [(true, false), (false, true)] {
                let (server, client) = configs(&cert, suite);
                let mut pair = Pair::with(server, client, client_records, server_records);
                let _ = pair.exchange();
                assert_eq!(pair.client.records_mut().is_some(), client_records);
                assert_eq!(pair.server.records_mut().is_some(), server_records);
                let d = data(40_000);
                assert_eq!(send(&mut pair.client, &mut pair.server, &d), d);
                assert_eq!(send(&mut pair.server, &mut pair.client, &d), d);
                // Records ask rustls for a key update; rustls answers with its
                // own, and both sides go on with new keys.
                let (records, rustls) = if client_records {
                    (&mut pair.client, &mut pair.server)
                } else {
                    (&mut pair.server, &mut pair.client)
                };
                let mut wire = Vec::new();
                request_key_update(records.records_mut().unwrap(), &mut wire);
                let mut plain = Vec::new();
                rustls
                    .read_tls(&wire, &mut plain)
                    .ok()
                    .expect("rustls took the key update");
                assert_eq!(send(rustls, records, b"after"), b"after");
                assert_eq!(send(records, rustls, b"after"), b"after");
            }
        }
    }

    /// The server's own key schedule makes the keys rustls makes, through
    /// a chain of key updates both ways, with each suite's hash.
    #[test]
    fn the_servers_own_key_schedule_follows_rustls_through_key_updates() {
        let cert = cert();
        for suite in tls13() {
            let (server, client) = configs(&cert, suite);
            // The client is rustls alone, records and key schedule.
            let mut pair = Pair::with(server, client, false, true);
            let _ = pair.exchange();
            assert!(pair.client.records_mut().is_none());
            assert!(matches!(
                pair.server.records_mut().unwrap().peer,
                Peer::Server(_)
            ));
            for round in 0..5 {
                let mut wire = Vec::new();
                request_key_update(pair.server.records_mut().unwrap(), &mut wire);
                let mut plain = Vec::new();
                pair.client
                    .read_tls(&wire, &mut plain)
                    .ok()
                    .expect("rustls took the key update");
                let d = data(1000 + round);
                assert_eq!(
                    send(&mut pair.client, &mut pair.server, &d),
                    d,
                    "{suite:?} {round}"
                );
                assert_eq!(
                    send(&mut pair.server, &mut pair.client, &d),
                    d,
                    "{suite:?} {round}"
                );
            }
        }
    }

    /// A server handed over to another process keeps its own key schedule:
    /// both directions follow `KeyUpdate`s after the move. Before, a
    /// handed-over connection ended at the first one.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    #[test]
    fn a_handed_over_server_follows_key_updates() {
        let cert = cert();
        for suite in tls13() {
            let (server, client) = configs(&cert, suite);
            let mut pair = Pair::with(server, client, false, true);
            let _ = pair.exchange();
            let records = pair.server.records_mut().unwrap();
            let mut state = Vec::new();
            crate::handoff::header(&mut state);
            records.export(&mut state);
            let mut r = crate::handoff::Reader::new(&state).unwrap();
            let moved = Records::import(&mut r).unwrap();
            assert!(matches!(moved.peer, Peer::Server(_)), "{suite:?}");
            *records = moved;
            for round in 0..3 {
                let mut wire = Vec::new();
                request_key_update(pair.server.records_mut().unwrap(), &mut wire);
                let mut plain = Vec::new();
                pair.client
                    .read_tls(&wire, &mut plain)
                    .ok()
                    .expect("rustls took the key update");
                let d = data(500 + round);
                assert_eq!(send(&mut pair.client, &mut pair.server, &d), d, "{suite:?}");
                assert_eq!(send(&mut pair.server, &mut pair.client, &d), d, "{suite:?}");
            }
        }
    }

    #[test]
    fn a_key_update_both_ways_and_at_the_record_limit() {
        let cert = cert();
        let mut pair = Pair::new(cert.0.as_bytes(), cert.1.as_bytes(), true, true);
        let mut wire = Vec::new();
        request_key_update(pair.client.records_mut().unwrap(), &mut wire);
        let mut plain = Vec::new();
        pair.server.read_tls(&wire, &mut plain).ok().unwrap();
        // The server owes one back: it goes before its next data.
        assert!(pair.server.wants_write());
        assert_eq!(send(&mut pair.server, &mut pair.client, b"one"), b"one");
        assert_eq!(send(&mut pair.client, &mut pair.server, b"two"), b"two");
        at_limit(
            pair.client.records_mut().unwrap(),
            pair.server.records_mut().unwrap(),
        );
        let d = data(2 * MAX_PLAINTEXT);
        assert_eq!(send(&mut pair.client, &mut pair.server, &d), d);
        let seq = pair.client.records_mut().unwrap().tx.seq;
        assert_eq!(seq, 2, "a new key, two records on it");
    }

    #[test]
    fn idle_connections_build_their_keys_again() {
        let cert = cert();
        let mut pair = Pair::new(cert.0.as_bytes(), cert.1.as_bytes(), true, true);
        for _ in 0..3 {
            pair.client.idle();
            pair.server.idle();
            assert!(pair.server.records_mut().unwrap().rx.sealing.is_none());
            assert_eq!(send(&mut pair.client, &mut pair.server, b"ping"), b"ping");
            assert_eq!(send(&mut pair.server, &mut pair.client, b"pong"), b"pong");
        }
    }

    #[test]
    fn sessions_resume_with_tickets_read_by_records() {
        let cert = cert();
        let (server, client) = configs(&cert, tls13()[0]);
        // The server's tickets arrive after the client moved to records.
        let first = Pair::with(server.clone(), client.clone(), true, true);
        assert!(first.client.handshake_kind() == Some(HandshakeKind::Full));
        let second = Pair::with(server, client, true, true);
        assert_eq!(second.client.handshake_kind(), Some(HandshakeKind::Resumed));
    }

    /// The server's answer to bytes the client sent, and the alert it queued.
    fn refused(wire: &[u8]) -> (String, Option<Error>) {
        let cert = cert();
        let mut pair = Pair::new(cert.0.as_bytes(), cert.1.as_bytes(), true, true);
        let _ = pair.exchange();
        let mut plain = Vec::new();
        let err = match pair.server.read_tls(wire, &mut plain) {
            Err(crate::user::ReadError::Tls(e)) => e.to_string(),
            Ok(()) => panic!("accepted"),
            Err(_) => panic!("another error"),
        };
        // A second read fails the same way.
        assert!(pair.server.read_tls(b"", &mut plain).is_err());
        let mut alert = Vec::new();
        pair.server.write_tls(&mut alert);
        let seen = match pair.client.read_tls(&alert, &mut plain) {
            Err(crate::user::ReadError::Tls(e)) => Some(e),
            _ => None,
        };
        (err, seen)
    }

    fn sealed(f: impl FnOnce(&mut Records, &mut Vec<u8>)) -> Vec<u8> {
        // A record sealed by a client of a fresh pair, for `refused` (which
        // makes a pair of its own: the record is then garbage to it, so
        // this is only for shapes that fail before decryption).
        let cert = cert();
        let mut pair = Pair::new(cert.0.as_bytes(), cert.1.as_bytes(), true, true);
        let mut out = Vec::new();
        f(pair.client.records_mut().unwrap(), &mut out);
        out
    }

    #[test]
    fn malformed_records_end_the_connection_with_rustls_alerts() {
        // A record that does not decrypt.
        let mut wire = sealed(|r, out| r.seal(b"hello", out).unwrap());
        let (err, alert) = refused(&wire);
        assert!(err.contains("decrypt"), "{err}");
        assert_eq!(
            alert,
            Some(Error::AlertReceived(AlertDescription::BadRecordMac))
        );
        // A record bigger than TLS 1.3 allows.
        wire[3..5].copy_from_slice(&((MAX_CIPHERTEXT + 1) as u16).to_be_bytes());
        let (err, alert) = refused(&wire);
        assert!(err.contains("record size"), "{err}");
        assert_eq!(
            alert,
            Some(Error::AlertReceived(AlertDescription::RecordOverflow))
        );
        // A record whose outer type is not application data.
        wire[0] = HANDSHAKE;
        let (_, alert) = refused(&wire);
        assert_eq!(
            alert,
            Some(Error::AlertReceived(AlertDescription::UnexpectedMessage))
        );
    }

    #[test]
    fn what_a_client_may_not_send_is_refused() {
        let cert = cert();
        let refuse = |make: &dyn Fn(&mut Records, &mut Vec<u8>)| {
            let mut pair = Pair::new(cert.0.as_bytes(), cert.1.as_bytes(), true, true);
            let _ = pair.exchange();
            let mut wire = Vec::new();
            make(pair.client.records_mut().unwrap(), &mut wire);
            let mut plain = Vec::new();
            match pair.server.read_tls(&wire, &mut plain) {
                Err(crate::user::ReadError::Tls(e)) => e.to_string(),
                Ok(()) => panic!("accepted"),
                Err(_) => panic!("another error"),
            }
        };
        // A session ticket from a client.
        let err = refuse(&|r, out| seal(r, HANDSHAKE, &[NEW_SESSION_TICKET, 0, 0, 0], out));
        assert!(err.contains("not allowed"), "{err}");
        // A KeyUpdate that is not the last message of its record.
        let err = refuse(&|r, out| {
            seal(
                r,
                HANDSHAKE,
                &[KEY_UPDATE, 0, 0, 1, 0, KEY_UPDATE, 0, 0, 1, 0],
                out,
            )
        });
        assert!(err.contains("Key"), "{err}");
        // A KeyUpdate with a request byte that is neither 0 nor 1.
        let err = refuse(&|r, out| seal(r, HANDSHAKE, &[KEY_UPDATE, 0, 0, 1, 2], out));
        assert!(err.contains("KeyUpdate"), "{err}");
        // A record of padding only.
        let err = refuse(&|r, out| seal_inner(r, &[0; 9], out));
        assert!(
            err.contains("inner plaintext") || err.contains("Inner"),
            "{err}"
        );
        // An unknown content type.
        let err = refuse(&|r, out| seal(r, 99, b"x", out));
        assert!(
            err.contains("content type") || err.contains("ContentType"),
            "{err}"
        );
        // A warning other than user_canceled (TLS 1.3 has none).
        let err = refuse(&|r, out| seal(r, ALERT, &[ALERT_WARNING, 42], out));
        assert!(!err.is_empty());
        // A fatal alert.
        let err = refuse(&|r, out| seal(r, ALERT, &[ALERT_FATAL, 40], out));
        assert!(err.contains("received fatal alert"), "{err}");
        // Too many key updates without data between them.
        let err = refuse(&|r, out| {
            for _ in 0..=KEY_UPDATES {
                key_update(r, out);
            }
        });
        assert!(err.contains("Key") || err.contains("key"), "{err}");
    }

    #[test]
    fn close_notify_ends_reading_and_writing() {
        let cert = cert();
        let mut pair = Pair::new(cert.0.as_bytes(), cert.1.as_bytes(), true, true);
        pair.client.send_close_notify();
        let mut wire = Vec::new();
        pair.client.write_tls(&mut wire);
        // Data after close_notify is not read.
        let mut more = Vec::new();
        assert!(matches!(
            pair.client.encrypt(b"late", &mut more),
            Err(crate::user::Refused::Closed)
        ));
        let mut plain = Vec::new();
        pair.server.read_tls(&wire, &mut plain).ok().unwrap();
        assert!(pair.server.peer_closed());
        pair.server.read_tls(b"anything", &mut plain).ok().unwrap();
        assert!(plain.is_empty());
        // user_canceled before it is a warning, which TLS 1.3 tolerates.
        let mut pair = Pair::new(cert.0.as_bytes(), cert.1.as_bytes(), true, true);
        let mut wire = Vec::new();
        seal(
            pair.client.records_mut().unwrap(),
            ALERT,
            &[ALERT_WARNING, USER_CANCELED],
            &mut wire,
        );
        pair.server.read_tls(&wire, &mut plain).ok().unwrap();
        assert!(!pair.server.peer_closed());
    }

    #[test]
    fn records_split_anywhere_read_the_same() {
        let cert = cert();
        let mut pair = Pair::new(cert.0.as_bytes(), cert.1.as_bytes(), true, true);
        let d = data(50_000);
        let mut wire = Vec::new();
        pair.client.encrypt(&d, &mut wire).ok().unwrap();
        let mut plain = Vec::new();
        let mut at = 0;
        let mut n = 1;
        while at < wire.len() {
            let end = (at + n).min(wire.len());
            pair.server
                .read_tls(&wire[at..end], &mut plain)
                .ok()
                .unwrap();
            at = end;
            n = n * 3 % 5003 + 1;
        }
        assert_eq!(plain, d);
        assert_eq!(
            pair.server.partial_capacity(),
            0,
            "an idle connection keeps no buffer"
        );
    }

    #[test]
    fn random_record_streams() {
        let (cert, key) = cert();
        let mut state = 0x9e37_79b9u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        for round in 0..300 {
            let len = (next() % 64) as usize;
            let input: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let mut pieces = next() | 1;
            check_records(cert.as_bytes(), key.as_bytes(), &input, move || {
                pieces ^= pieces << 13;
                pieces ^= pieces >> 17;
                pieces ^= pieces << 5;
                pieces as usize
            });
            let _ = round;
        }
    }

    /// The fuzz target's seeds pass, read the way the target reads them.
    #[test]
    fn fuzz_seeds_pass() {
        let (cert, key) = cert();
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/fuzz/seeds/records");
        // The published crate leaves fuzz/ out.
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut seen = 0;
        for entry in entries {
            let data = std::fs::read(entry.unwrap().path()).unwrap();
            let [seed, input @ ..] = &data[..] else {
                continue;
            };
            let mut state = u32::from(*seed) | 1;
            check_records(cert.as_bytes(), key.as_bytes(), input, move || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as usize
            });
            seen += 1;
        }
        assert!(seen >= 6);
    }
}
