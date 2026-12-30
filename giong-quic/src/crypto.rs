//! The TLS sessions quinn-proto runs, with what it and rustls leave open:
//! the check of a client's transport parameters that RFC 9001 asks of a
//! server (see [`crate::native::hello`]), and a panic in the application's
//! part of the TLS configuration, which ends the one connection.

use std::any::Any;
use std::sync::Arc;

use quinn_proto::crypto::{
    self, ExportKeyingMaterialError, HeaderKey, KeyPair, Keys, PacketKey, Session,
    UnsupportedVersion,
};
use quinn_proto::transport_parameters::TransportParameters;
use quinn_proto::{ConnectError, ConnectionId, Side, TransportError, TransportErrorCode};

use crate::engine::quietly;
use crate::native::hello::{self, Params};

/// QUIC version 1 (RFC 9000). The drafts quinn-proto also speaks carry
/// their parameters under the draft codepoint, rightly.
const VERSION_1: u32 = 1;

/// The `missing_extension` alert (RFC 8446, section 6.2).
const MISSING_EXTENSION: u8 = 109;

/// The `internal_error` alert.
const INTERNAL_ERROR: u8 = 80;

/// Why a connection ends whose handshake ran into a panic: the message of
/// the panic is for the operator, who has it from the panic hook, and not
/// for the peer.
pub(crate) const PANICKED: &str = "code of the TLS configuration panicked";

/// A server's TLS configuration whose sessions refuse a version 1
/// ClientHello that has its transport parameters only under the codepoint
/// of the drafts.
pub(crate) struct ServerCrypto<C> {
    pub(crate) all: Arc<C>,
    /// See [`crate::config::ServerTls`].
    pub(crate) fast_curves: Option<Arc<C>>,
}

impl<C: crypto::ServerConfig + 'static> crypto::ServerConfig for ServerCrypto<C> {
    fn initial_keys(
        &self,
        version: u32,
        dst_cid: &ConnectionId,
    ) -> Result<Keys, UnsupportedVersion> {
        self.all.initial_keys(version, dst_cid)
    }

    fn retry_tag(&self, version: u32, orig_dst_cid: &ConnectionId, packet: &[u8]) -> [u8; 16] {
        self.all.retry_tag(version, orig_dst_cid, packet)
    }

    fn start_session(
        self: Arc<Self>,
        version: u32,
        params: &TransportParameters,
    ) -> Box<dyn Session> {
        let params = *params;
        let config = self.all.clone();
        let start = move |hello: &[u8]| {
            let config = match &self.fast_curves {
                Some(other) if crate::pq::wants_fast_curve(hello) => other,
                _ => &self.all,
            };
            // rustls asks the application here already, whether a client is to
            // show a certificate.
            quietly(|| config.clone().start_session(version, &params))
        };
        Box::new(Checked {
            inner: Box::new(Unmade {
                config,
                version,
                hello: Vec::new(),
            }),
            start: Some(Box::new(start)),
            checking: version == VERSION_1,
            held: Vec::new(),
        })
    }
}

/// Stands for the session of a server until the client's first message is
/// there, by which its configuration is chosen, and after that if a panic
/// kept the session from being made: enough for quinn-proto to take the
/// message and to answer it with the error of a panic.
struct Unmade<C> {
    config: Arc<C>,
    version: u32,
    /// The ClientHello as far as it has come.
    hello: Vec<u8>,
}

impl<C: crypto::ServerConfig + 'static> Session for Unmade<C> {
    fn initial_keys(&self, dst_cid: &ConnectionId, _side: Side) -> Keys {
        self.config
            .initial_keys(self.version, dst_cid)
            .unwrap_or_else(|_| unreachable!("the client's packet was opened with these"))
    }

    fn handshake_data(&self) -> Option<Box<dyn Any>> {
        None
    }

    fn peer_identity(&self) -> Option<Box<dyn Any>> {
        None
    }

    fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn PacketKey>)> {
        None
    }

    fn early_data_accepted(&self) -> Option<bool> {
        None
    }

    fn is_handshaking(&self) -> bool {
        true
    }

    /// Fails once the ClientHello is whole, as a session does. A connection
    /// whose first packet fails is forgotten by quinn-proto at once, which
    /// would take the packet with the rest of the ClientHello for a new
    /// client.
    fn read_handshake(&mut self, buf: &[u8]) -> Result<bool, TransportError> {
        self.hello.extend_from_slice(buf);
        match hello::params(&self.hello) {
            Params::Incomplete => Ok(false),
            _ => Err(panicked()),
        }
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        Ok(None)
    }

    fn write_handshake(&mut self, _buf: &mut Vec<u8>) -> Option<Keys> {
        None
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn PacketKey>>> {
        None
    }

    fn is_valid_retry(&self, _: &ConnectionId, _header: &[u8], _payload: &[u8]) -> bool {
        false
    }

    fn export_keying_material(
        &self,
        _output: &mut [u8],
        _label: &[u8],
        _context: &[u8],
    ) -> Result<(), ExportKeyingMaterialError> {
        Err(ExportKeyingMaterialError)
    }
}

/// The error a connection ends with when code of the TLS configuration
/// panicked.
fn panicked() -> TransportError {
    TransportError {
        code: TransportErrorCode::crypto(INTERNAL_ERROR),
        frame: None,
        reason: PANICKED.into(),
    }
}

/// A client's TLS configuration whose sessions stand a panic.
pub(crate) struct ClientCrypto<C>(pub(crate) Arc<C>);

impl<C: crypto::ClientConfig + 'static> crypto::ClientConfig for ClientCrypto<C> {
    /// Runs in the task that connects: a panic here is that task's.
    fn start_session(
        self: Arc<Self>,
        version: u32,
        server_name: &str,
        params: &TransportParameters,
    ) -> Result<Box<dyn Session>, ConnectError> {
        let inner = self.0.clone().start_session(version, server_name, params)?;
        Ok(Box::new(Checked {
            inner,
            start: None,
            checking: false,
            held: Vec::new(),
        }))
    }
}

/// A session as quinn-proto calls it, from the driver of its endpoint.
///
/// rustls runs the application's code while it reads the peer's messages:
/// what chooses the certificate and signs with its key, checks the peer's,
/// logs the secrets and keeps the sessions and tickets. A panic there would
/// unwind through quinn-proto, out of the driver, and take every connection
/// of the endpoint along. Caught here, it is a handshake that failed.
struct Checked {
    inner: Box<dyn Session>,
    /// Makes a server's session, by the ClientHello; `inner` is
    /// [`Unmade`] until then. `None` if a panic keeps it from being made.
    start: Option<Box<Start>>,
    /// The ClientHello has not been seen whole yet.
    checking: bool,
    /// Its bytes so far, when it came in more than one piece.
    held: Vec<u8>,
}

type Start = dyn FnOnce(&[u8]) -> Option<Box<dyn Session>> + Send + Sync;

impl Checked {
    /// `None` until the ClientHello is whole. Then what was held of it, `buf`
    /// included; nothing if all of it is in `buf`.
    fn check(&mut self, buf: &[u8]) -> Result<Option<Vec<u8>>, TransportError> {
        let found = if self.held.is_empty() {
            hello::params(buf)
        } else {
            self.held.extend_from_slice(buf);
            hello::params(&self.held)
        };
        match found {
            Params::Incomplete => {
                if self.held.is_empty() {
                    self.held.extend_from_slice(buf);
                }
                // `params` judges a message at `MAX_HELLO` and four bytes
                // at the latest, so this is all that is ever held.
                debug_assert!(self.held.len() < hello::MAX_HELLO + 4);
                return Ok(None);
            }
            Params::DraftOnly => {
                return Err(TransportError {
                    code: TransportErrorCode::crypto(MISSING_EXTENSION),
                    frame: None,
                    reason: "the ClientHello has no quic_transport_parameters extension, only \
                             the one of the QUIC drafts"
                        .into(),
                });
            }
            // rustls refuses these with the alert that fits each.
            Params::Final | Params::Neither | Params::Malformed => {}
        }
        self.checking = false;
        Ok(Some(std::mem::take(&mut self.held)))
    }
}

impl Session for Checked {
    fn initial_keys(&self, dst_cid: &ConnectionId, side: Side) -> Keys {
        self.inner.initial_keys(dst_cid, side)
    }

    fn handshake_data(&self) -> Option<Box<dyn Any>> {
        self.inner.handshake_data()
    }

    fn peer_identity(&self) -> Option<Box<dyn Any>> {
        self.inner.peer_identity()
    }

    fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn PacketKey>)> {
        self.inner.early_crypto()
    }

    fn early_data_accepted(&self) -> Option<bool> {
        self.inner.early_data_accepted()
    }

    fn is_handshaking(&self) -> bool {
        self.inner.is_handshaking()
    }

    fn read_handshake(&mut self, buf: &[u8]) -> Result<bool, TransportError> {
        // A server's session gets the ClientHello in one piece, which says by
        // which configuration it is made.
        let held = if self.checking {
            match self.check(buf)? {
                Some(held) => held,
                None => return Ok(false),
            }
        } else {
            Vec::new()
        };
        let buf = if held.is_empty() { buf } else { &held };
        if let Some(made) = self.start.take().and_then(|start| start(buf)) {
            self.inner = made;
        }
        // A panic leaves the session half way. The error ends the connection:
        // nothing drives it any more.
        quietly(|| self.inner.read_handshake(buf)).unwrap_or_else(|| Err(panicked()))
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        self.inner.transport_parameters()
    }

    fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
        self.inner.write_handshake(buf)
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn PacketKey>>> {
        self.inner.next_1rtt_keys()
    }

    fn is_valid_retry(&self, orig_dst_cid: &ConnectionId, header: &[u8], payload: &[u8]) -> bool {
        self.inner.is_valid_retry(orig_dst_cid, header, payload)
    }

    fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), ExportKeyingMaterialError> {
        self.inner.export_keying_material(output, label, context)
    }
}

/// A client that writes the frames of a packet itself, which quinn-proto's
/// own client never would.
#[cfg(test)]
pub(crate) mod forger {
    use std::sync::Mutex;

    use bytes::BytesMut;
    use quinn_proto::crypto::CryptoError;
    use quinn_proto::ConnectError;

    use super::*;

    /// The frames that take the place of the next packet's.
    pub(crate) type Frames = Arc<Mutex<Option<Vec<u8>>>>;

    pub(crate) struct Forger<C>(pub(crate) Arc<C>, pub(crate) Frames);

    impl<C: crypto::ClientConfig + 'static> crypto::ClientConfig for Forger<C> {
        fn start_session(
            self: Arc<Self>,
            version: u32,
            server_name: &str,
            params: &TransportParameters,
        ) -> Result<Box<dyn Session>, ConnectError> {
            let inner = self.0.clone().start_session(version, server_name, params)?;
            Ok(Box::new(Client(inner, self.1.clone())))
        }
    }

    struct Client(Box<dyn Session>, Frames);

    impl Client {
        fn key(&self, key: Box<dyn PacketKey>) -> Box<dyn PacketKey> {
            Box::new(Key(key, self.1.clone()))
        }
    }

    impl Session for Client {
        fn initial_keys(&self, dst_cid: &ConnectionId, side: Side) -> Keys {
            self.0.initial_keys(dst_cid, side)
        }

        fn handshake_data(&self) -> Option<Box<dyn Any>> {
            self.0.handshake_data()
        }

        fn peer_identity(&self) -> Option<Box<dyn Any>> {
            self.0.peer_identity()
        }

        fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn PacketKey>)> {
            self.0.early_crypto()
        }

        fn early_data_accepted(&self) -> Option<bool> {
            self.0.early_data_accepted()
        }

        fn is_handshaking(&self) -> bool {
            self.0.is_handshaking()
        }

        fn read_handshake(&mut self, buf: &[u8]) -> Result<bool, TransportError> {
            self.0.read_handshake(buf)
        }

        fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
            self.0.transport_parameters()
        }

        fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
            let mut keys = self.0.write_handshake(buf)?;
            keys.packet.local = self.key(keys.packet.local);
            Some(keys)
        }

        fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn PacketKey>>> {
            let mut keys = self.0.next_1rtt_keys()?;
            keys.local = self.key(keys.local);
            Some(keys)
        }

        fn is_valid_retry(&self, cid: &ConnectionId, header: &[u8], payload: &[u8]) -> bool {
            self.0.is_valid_retry(cid, header, payload)
        }

        fn export_keying_material(
            &self,
            output: &mut [u8],
            label: &[u8],
            context: &[u8],
        ) -> Result<(), ExportKeyingMaterialError> {
            self.0.export_keying_material(output, label, context)
        }
    }

    struct Key(Box<dyn PacketKey>, Frames);

    impl PacketKey for Key {
        fn encrypt(&self, packet: u64, buf: &mut [u8], header_len: usize) {
            if let Some(frames) = self.1.lock().unwrap().take() {
                let end = buf.len() - self.0.tag_len();
                let payload = &mut buf[header_len..end];
                payload.fill(0); // PADDING
                payload[..frames.len()].copy_from_slice(&frames);
            }
            self.0.encrypt(packet, buf, header_len);
        }

        fn decrypt(
            &self,
            packet: u64,
            header: &[u8],
            payload: &mut BytesMut,
        ) -> Result<(), CryptoError> {
            self.0.decrypt(packet, header, payload)
        }

        fn tag_len(&self) -> usize {
            self.0.tag_len()
        }

        fn confidentiality_limit(&self) -> u64 {
            self.0.confidentiality_limit()
        }

        fn integrity_limit(&self) -> u64 {
            self.0.integrity_limit()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quinn_proto::crypto::rustls::QuicServerConfig;
    use quinn_proto::crypto::ServerConfig as _;
    use rustls::quic::Version;

    fn provider() -> Arc<rustls::crypto::CryptoProvider> {
        Arc::new(crate::config::ring_provider())
    }

    fn server() -> Arc<ServerCrypto<QuicServerConfig>> {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key.into())
            .unwrap();
        tls.alpn_protocols = vec![b"t".to_vec()];
        Arc::new(ServerCrypto {
            all: Arc::new(QuicServerConfig::try_from(tls).unwrap()),
            fast_curves: None,
        })
    }

    /// The ClientHello rustls writes for QUIC `version`: the final
    /// codepoint for `V1`, the draft one for `V1Draft`.
    fn client_hello(version: Version) -> Vec<u8> {
        let mut tls = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"t".to_vec()];
        // Transport parameters of a client: just initial_source_connection_id.
        let params = vec![0x0f, 0x00];
        let mut conn = rustls::quic::ClientConnection::new(
            Arc::new(tls),
            version,
            "localhost".try_into().unwrap(),
            params,
        )
        .unwrap();
        let mut out = Vec::new();
        conn.write_hs(&mut out);
        out
    }

    /// Transport parameters for the server to send: all at their defaults.
    fn params() -> TransportParameters {
        TransportParameters::read(Side::Server, &mut &[][..]).unwrap()
    }

    fn feed(hello: &[u8], pieces: usize) -> Result<bool, TransportError> {
        let mut session = server().start_session(VERSION_1, &params());
        let size = hello.len().div_ceil(pieces);
        let mut last = Ok(false);
        for piece in hello.chunks(size) {
            last = session.read_handshake(piece);
            if last.is_err() {
                break;
            }
        }
        last
    }

    #[test]
    fn a_hello_with_only_the_draft_extension_gets_missing_extension() {
        let draft = client_hello(Version::V1Draft);
        assert_eq!(hello::params(&draft), Params::DraftOnly);
        for pieces in [1, 2, 3, 50] {
            let error = feed(&draft, pieces).unwrap_err();
            assert_eq!(
                error.code,
                TransportErrorCode::crypto(MISSING_EXTENSION),
                "{pieces}: {error}"
            );
        }
    }

    #[test]
    fn a_version_1_hello_is_read_as_before() {
        let v1 = client_hello(Version::V1);
        assert_eq!(hello::params(&v1), Params::Final);
        for pieces in [1, 2, 3, 50] {
            feed(&v1, pieces).unwrap_or_else(|e| panic!("{pieces}: {e}"));
        }
    }

    #[test]
    fn a_draft_version_keeps_its_own_codepoint() {
        let draft = client_hello(Version::V1Draft);
        let mut session = server().start_session(0xff00_001d, &params());
        session.read_handshake(&draft).unwrap();
    }
}
