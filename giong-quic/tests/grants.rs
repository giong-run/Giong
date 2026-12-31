//! What work under a capability grant leaves with an endpoint that is not
//! its own (giong's `unstable-grants`; this crate has no feature for it).
//! The endpoint's driver runs under the grants of whoever made it, here none.

use std::cell::Cell;
#[cfg(feature = "unstable-rustls")]
use std::fmt;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::pin;
use std::rc::Rc;
#[cfg(feature = "unstable-rustls")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Wake, Waker};
use std::time::Duration;

use bytes::Bytes;
use giong::error::{code, Code};
use giong::grant::{is_refusal, Grant};
use giong::net::{TcpListener, UdpSocket};
use giong_quic::{ClientConfig, Connection, Endpoint, SendStream, ServerConfig, TransportConfig};
use rustls_pki_types::{CertificateDer, PrivatePkcs8KeyDer};

const ALPN: &[&[u8]] = &[b"giong-test"];

/// Code of granted work that ends up in the driver: it tries to listen, and
/// notes what it is and whether the grant refused it.
#[derive(Clone, Debug, Default)]
struct Tries(Arc<Mutex<Vec<(&'static str, bool)>>>);

impl Tries {
    fn now(&self, what: &'static str) {
        let got = TcpListener::bind("127.0.0.1:0");
        let refused = got.is_err_and(|e| code(&e) == Some(Code::GrantDenied));
        self.0.lock().unwrap().push((what, refused));
    }

    /// How many times `what` ran.
    #[cfg(feature = "unstable-rustls")]
    fn count(&self, what: &str) -> usize {
        let seen = self.0.lock().unwrap();
        seen.iter().filter(|(w, _)| *w == what).count()
    }

    /// Waits until each of `what` ran, and gives how all that ran fared:
    /// `Some` whether it was refused, `None` if some was and some not.
    async fn refused(&self, what: &[&str]) -> Option<bool> {
        loop {
            let seen = self.0.lock().unwrap().clone();
            if what.iter().all(|w| seen.iter().any(|(s, _)| s == w)) {
                let first = seen[0].1;
                let alike = seen.iter().all(|&(_, refused)| refused == first);
                return alike.then_some(first);
            }
            giong::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// Bytes with an owner that tries on being dropped, and then panics with a
/// value that tries as well.
struct Owner(Tries);

impl AsRef<[u8]> for Owner {
    fn as_ref(&self) -> &[u8] {
        b"a chunk"
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.0.now("owner dropped");
        std::panic::panic_any(Thrown(self.0.clone()));
    }
}

struct Thrown(Tries);

impl Drop for Thrown {
    fn drop(&mut self) {
        self.0.now("panic value dropped");
    }
}

impl Wake for Tries {
    fn wake(self: Arc<Self>) {
        self.now("woken");
    }
}

fn identity() -> (CertificateDer<'static>, PrivatePkcs8KeyDer<'static>) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    (cert.cert.der().clone(), key)
}

/// A server that answers every stream with the number of bytes it got.
fn serve(config: ServerConfig) -> SocketAddr {
    let server = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
    let addr = server.local_addr().unwrap();
    drop(giong::spawn(async move {
        while let Some(conn) = server.accept().await {
            drop(giong::spawn(async move {
                while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                    let got = recv.read_to_end(1 << 20).await.unwrap();
                    let _ = send.write_all(got.len().to_string().as_bytes()).await;
                    let _ = send.finish();
                }
            }));
        }
    }));
    addr
}

fn client() -> Endpoint {
    Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap()
}

/// `work` under a grant of nothing.
async fn granted<T>(work: impl Future<Output = io::Result<T>>) -> T {
    let nothing = Grant::builder("nothing").build().unwrap();
    nothing.scope(|| work).await.unwrap()
}

/// `work` under a grant to connect to `to` alone.
async fn granted_to<T>(to: impl ToString, work: impl Future<Output = io::Result<T>>) -> T {
    let grant = Grant::builder("one server").connect(&to.to_string());
    grant.build().unwrap().scope(|| work).await.unwrap()
}

/// Sends `question` on a stream of its own: the answer.
async fn answer(conn: &Connection, question: &[u8]) -> io::Result<Vec<u8>> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(question).await?;
    send.finish()?;
    recv.read_to_end(64).await
}

/// Runs a test, which waits for ever if the driver has gone.
fn run(test: impl Future<Output = ()>) {
    let limit = Duration::from_secs(30);
    giong::block_on(async { giong::time::timeout(limit, test).await.unwrap() });
}

/// The driver of an endpoint sends for whoever uses it. Who connects needs a
/// rule for the address, whoever made the endpoint, and nothing goes there
/// without one.
#[test]
fn a_connection_needs_the_grant_of_whoever_asks_for_it() {
    run(async {
        let (cert, key) = identity();
        let config = || {
            let config = ServerConfig::with_single_cert(vec![cert.clone()], key.clone_key().into());
            config.unwrap().alpn(ALPN).early_data(true)
        };
        let to = serve(config());
        let trusts = ClientConfig::with_roots([cert.clone()]).unwrap();
        let trusts = &trusts.alpn(ALPN).early_data(true);
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let elsewhere = silent.local_addr().unwrap();
        let client = &client();
        let refused = |r: io::Result<Connection>| -> io::Result<()> {
            let e = r.err().expect("connected without a rule");
            assert_eq!(code(&e), Some(Code::GrantDenied), "{e}");
            assert!(is_refusal(&e), "{e}");
            assert!(e.to_string().contains(&elsewhere.to_string()), "{e}");
            Ok(())
        };
        // Leaves a ticket: with one, `connect_early` does not wait for the
        // server.
        let first = client.connect(to, "localhost", trusts).await.unwrap();
        assert_eq!(answer(&first, b"one").await.unwrap(), b"3");

        granted_to(to, async {
            let early = client.connect_early(elsewhere, "localhost", trusts);
            refused(early.await)?;
            refused(client.connect(elsewhere, "localhost", trusts).await)?;
            // An endpoint of its own, and one that is a server, are no other.
            let own = Endpoint::client("127.0.0.1:0".parse().unwrap())?;
            refused(own.connect(elsewhere, "localhost", trusts).await)?;
            assert_eq!(answer(&first, b"goes on").await?, b"7");
            let conn = client.connect(to, "localhost", trusts).await?;
            assert_eq!(answer(&conn, b"two").await?, b"3");
            let conn = client.connect_early(to, "localhost", trusts).await?;
            assert_eq!(answer(&conn, b"three").await?, b"5");
            assert!(conn.handshake().await?, "no early data was sent");
            Ok(())
        })
        .await;
        let listens = Grant::builder("server").listen("127.0.0.1:0").build();
        let serves = async {
            let server = Endpoint::server("127.0.0.1:0".parse().unwrap(), config())?;
            refused(server.connect(elsewhere, "localhost", trusts).await)
        };
        listens.unwrap().scope(|| serves).await.unwrap();

        // The driver has sent what it had since; the ticket is there for the
        // next one, which does go out.
        let marker = silent.send_to(&b"nothing yet"[..], elsewhere).await;
        marker.0.unwrap();
        assert_eq!(&*silent.recv_from().await.unwrap().0, b"nothing yet");
        let _early = client
            .connect_early(elsewhere, "localhost", trusts)
            .await
            .unwrap();
        let hello = silent.recv_from().await.unwrap().0;
        assert!(hello.len() >= 1200, "{hello:?}");
    });
}

/// A server needs the rule to listen on port 0 too, as over TCP. Without it
/// the server would be there and answer nobody, and a grant in audit mode
/// would not say what is missing. A client's socket only sends, and needs none.
#[test]
fn a_server_on_any_port_needs_the_rule_to_listen() {
    run(async {
        let (cert, key) = identity();
        let serves = |at: &str| {
            let config = ServerConfig::with_single_cert(vec![cert.clone()], key.clone_key().into());
            Endpoint::server(at.parse().unwrap(), config.unwrap().alpn(ALPN))
        };
        for on in [None, Some("[::1]:0"), Some("127.0.0.1:9")] {
            let grant = Grant::builder("no server").connect("127.0.0.1:9");
            let grant = on.into_iter().fold(grant, |grant, on| grant.listen(on));
            let work = async {
                client();
                let e = serves("127.0.0.1:0").err().expect("no rule");
                assert_eq!(code(&e), Some(Code::GrantDenied), "{e}");
                assert!(e.to_string().contains("listen 127.0.0.1:0"), "{e}");
            };
            grant.build().unwrap().scope(|| work).await;
        }
        // Either way it is asked for once.
        let free = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        for at in ["127.0.0.1:0", &free] {
            let audits = Grant::builder("audits").audit().build().unwrap();
            audits.scope(|| async { serves(at) }).await.unwrap();
            assert_eq!(audits.stats().audited, 1, "{at}");
        }
    });
}

/// What the grants of an endpoint do not let its driver send is refused at
/// once, also to work that may connect there itself: it would wait for the
/// handshake until the idle timeout.
#[test]
fn an_endpoint_goes_only_where_its_own_grants_let_it() {
    run(async {
        let (cert, key) = identity();
        let config = ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
        let to = serve(config.alpn(ALPN));
        let config = &ClientConfig::with_roots([cert]).unwrap().alpn(ALPN);
        let elsewhere = SocketAddr::from(([127, 0, 0, 2], to.port()));
        // A job whose grant is another one in each run, and that keeps the
        // endpoint of its first.
        let first = async {
            let kept = client();
            let conn = kept.connect(to, "localhost", config).await?;
            assert_eq!(answer(&conn, b"one").await?, b"3");
            Ok(kept)
        };
        let kept = &granted_to(to, first).await;
        let refused = |r: io::Result<Connection>| {
            let e = r.err().expect("connected past the grants of the endpoint");
            assert_eq!(code(&e), Some(Code::GrantDenied), "{e}");
            assert!(e.to_string().contains(&elsewhere.to_string()), "{e}");
        };
        granted_to(elsewhere, async {
            refused(kept.connect(elsewhere, "localhost", config).await);
            refused(kept.connect_early(elsewhere, "localhost", config).await);
            Ok(())
        })
        .await;
        refused(kept.connect(elsewhere, "localhost", config).await);
        // Where its grants let it go it does, for anybody who may.
        let conn = kept.connect(to, "localhost", config).await.unwrap();
        assert_eq!(answer(&conn, b"three").await.unwrap(), b"5");
    });
}

/// Where a granted name leads is asked for by address, as after every lookup
/// by giong.
#[test]
fn a_rule_for_a_name_is_one_for_where_it_leads() {
    run(async {
        let (cert, key) = identity();
        let config = ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
        let to = serve(config.alpn(ALPN));
        let config = ClientConfig::with_roots([cert]).unwrap().alpn(ALPN);
        let outside = client();
        granted_to(format!("localhost:{}", to.port()), async {
            let refused = outside.connect(to, "localhost", &config).await;
            assert_eq!(code(&refused.err().unwrap()), Some(Code::GrantDenied));
            let mut addrs = giong::net::lookup_host(("localhost", to.port())).await?;
            addrs.retain(SocketAddr::is_ipv4);
            assert_eq!(addrs, [to]);
            for endpoint in [&outside, &client()] {
                let conn = endpoint.connect(to, "localhost", &config).await?;
                assert_eq!(answer(&conn, b"hello").await?, b"5");
            }
            Ok(())
        })
        .await;
    });
}

/// A stream keeps the bytes it is given until the peer has them: an owner of
/// granted work has the grant when it goes, and its panic neither gets out
/// of it nor ends the driver, which others use.
#[test]
fn a_chunk_is_dropped_under_the_grant_of_whoever_wrote_it() {
    run(async {
        let (cert, key) = identity();
        let config = ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
        let to = serve(config.alpn(ALPN));
        let config = ClientConfig::with_roots([cert]).unwrap().alpn(ALPN);
        let client = client();
        let conn = client.connect(to, "localhost", &config).await.unwrap();
        let tries = Tries::default();

        let (send, mut recv) = conn.open_bi().await.unwrap();
        let chunk = Bytes::from_owner(Owner(tries.clone()));
        granted(async move {
            let mut send: SendStream = send;
            send.write_chunk(chunk).await?;
            send.finish()
        })
        .await;
        assert_eq!(recv.read_to_end(16).await.unwrap(), b"7");
        let both = ["owner dropped", "panic value dropped"];
        assert_eq!(tries.refused(&both).await, Some(true));

        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(b"still there").await.unwrap();
        send.finish().unwrap();
        assert_eq!(recv.read_to_end(16).await.unwrap(), b"11");
    });
}

/// The driver wakes what waits for a stream, here a waker of granted work
/// that polled a read made outside.
#[test]
fn a_waker_a_stream_keeps_has_the_grant() {
    run(async {
        let (cert, key) = identity();
        let config = ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
        let to = serve(config.alpn(ALPN));
        let config = ClientConfig::with_roots([cert]).unwrap().alpn(ALPN);
        let client = client();
        let conn = client.connect(to, "localhost", &config).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let tries = Tries::default();
        let waker = Waker::from(Arc::new(tries.clone()));
        let mut read = pin!(recv.read());
        granted(async {
            let polled = read.as_mut().poll(&mut Context::from_waker(&waker));
            assert!(polled.is_pending());
            Ok(())
        })
        .await;
        send.write_all(b"x").await.unwrap();
        send.finish().unwrap();
        assert_eq!(tries.refused(&["woken"]).await, Some(true));
    });
}

/// So has one that waits for room to write: for the peer to read, or, on
/// giong's own engine, for the peer to acknowledge what the connection holds.
#[test]
fn a_waker_that_waits_to_write_has_the_grant() {
    run(async {
        for windows in [1 << 20, 32 << 20] {
            let (cert, key) = identity();
            let config = ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
            let takes = TransportConfig::default().windows(windows, windows);
            let here = "127.0.0.1:0".parse().unwrap();
            let server = Endpoint::server(here, config.alpn(ALPN).transport(takes)).unwrap();
            let to = server.local_addr().unwrap();
            let config = ClientConfig::with_roots([cert]).unwrap().alpn(ALPN);
            let client = client();
            let conn = client.connect(to, "localhost", &config).await.unwrap();
            let theirs = server.accept().await.unwrap();
            let mut send = conn.open_uni().await.unwrap();
            let much = vec![7; 32 << 20];
            let tries = Tries::default();
            let waker = Waker::from(Arc::new(tries.clone()));
            let mut write = pin!(send.write_all(&much));
            granted(async {
                let polled = write.as_mut().poll(&mut Context::from_waker(&waker));
                assert!(polled.is_pending());
                Ok(())
            })
            .await;
            let reads = giong::spawn(async move {
                let mut recv = theirs.accept_uni().await.unwrap();
                while let Ok(Some(_)) = recv.read().await {}
            });
            assert_eq!(tries.refused(&["woken"]).await, Some(true));
            drop(reads);
        }
    });
}

/// The tasks that ask an endpoint in turns are each in its list of those that
/// wait once or twice, also when it keeps their wakers with a grant, which each
/// is called under; and wakers that panic, with a grant or without, end neither
/// the driver nor the wait of others.
#[test]
fn a_waker_is_kept_once_and_may_panic() {
    struct Panics;
    impl Wake for Panics {
        fn wake(self: Arc<Self>) {
            panic!("this waker panics");
        }
    }
    run(async {
        let (cert, key) = identity();
        let config = ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
        let here = "127.0.0.1:0".parse().unwrap();
        let server = Endpoint::server(here, config.alpn(ALPN)).unwrap();
        let tasks: Vec<_> = (0..20).map(|_| Arc::new(Panics)).collect();
        let ask = |task: &Arc<Panics>| {
            let waker = Waker::from(task.clone());
            let polled = pin!(server.accept()).poll(&mut Context::from_waker(&waker));
            assert!(polled.is_pending());
        };
        granted(async {
            tasks.iter().cycle().take(2000).for_each(ask);
            Ok(())
        })
        .await;
        let kept: usize = tasks.iter().map(|t| Arc::strong_count(t) - 1).sum();
        assert!(kept <= 2 * tasks.len(), "{kept} wakers of {}", tasks.len());
        ask(&tasks[0]);
        let tries = Tries::default();
        let waker = Waker::from(Arc::new(tries.clone()));
        granted(async {
            let polled = pin!(server.accept()).poll(&mut Context::from_waker(&waker));
            assert!(polled.is_pending());
            Ok(())
        })
        .await;

        let to = server.local_addr().unwrap();
        let config = ClientConfig::with_roots([cert]).unwrap().alpn(ALPN);
        let client = client();
        let _conn = client.connect(to, "localhost", &config).await.unwrap();
        assert_eq!(tries.refused(&["woken"]).await, Some(true));
        assert!(server.accept().await.is_some());
    });
}

/// A configuration can bring code for the handshake and the cipher: the
/// driver runs it, from the first packet of the peer to the last, and drops
/// it.
#[cfg(feature = "unstable-rustls")]
#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
mod configuration {
    use super::*;
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::client::{
        ClientSessionMemoryCache, ClientSessionStore, ResolvesClientCert, Resumption,
        Tls12ClientSessionValue, Tls13ClientSessionValue,
    };
    use rustls::crypto::cipher::{AeadKey, Iv};
    use rustls::crypto::{ring, CryptoProvider};
    use rustls::pki_types::{ServerName, UnixTime};
    use rustls::quic::{Algorithm, HeaderProtectionKey, PacketKey, Tag};
    use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
    use rustls::server::{
        ClientHello, ResolvesServerCert, ServerSessionMemoryCache, StoresServerSessions,
        WebPkiClientVerifier,
    };
    use rustls::sign::CertifiedKey;
    use rustls::version::TLS13;
    use rustls::{
        CipherSuite, DigitallySignedStruct, DistinguishedName, Error, NamedGroup, OtherError,
        RootCertStore, SignatureScheme, SupportedCipherSuite, Tls13CipherSuite,
    };

    #[derive(Debug)]
    struct Mine(Tries);

    impl Drop for Mine {
        fn drop(&mut self) {
            self.0.now("configuration dropped");
        }
    }

    impl ServerCertVerifier for Mine {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            self.0.now("certificate verified");
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            unreachable!("QUIC has TLS 1.3 only")
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.now("greeting written");
            ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    impl ResolvesClientCert for Mine {
        fn resolve(&self, _: &[&[u8]], _: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
            self.0.now("own certificate chosen");
            None
        }

        fn has_certs(&self) -> bool {
            true
        }
    }

    /// AES-128-GCM as ring has it, with keys that try whenever they are used
    /// and when they go.
    struct Cipher(&'static dyn Algorithm, Tries, Arc<AtomicBool>);

    impl Algorithm for Cipher {
        fn packet_key(&self, key: AeadKey, iv: Iv) -> Box<dyn PacketKey> {
            self.1.now("key made");
            let key = self.0.packet_key(key, iv);
            Box::new(Key(key, self.1.clone(), self.2.clone()))
        }

        fn header_protection_key(&self, key: AeadKey) -> Box<dyn HeaderProtectionKey> {
            self.0.header_protection_key(key)
        }

        fn aead_key_len(&self) -> usize {
            self.0.aead_key_len()
        }
    }

    /// It panics once when it is told to, in the driver, which ends with that.
    struct Key(Box<dyn PacketKey>, Tries, Arc<AtomicBool>);

    impl Drop for Key {
        fn drop(&mut self) {
            self.1.now("key dropped");
        }
    }

    impl PacketKey for Key {
        fn encrypt_in_place(
            &self,
            number: u64,
            header: &[u8],
            payload: &mut [u8],
        ) -> Result<Tag, Error> {
            self.1.now("packet sealed");
            if self.2.swap(false, Ordering::Relaxed) {
                std::panic::panic_any(Thrown(self.1.clone()));
            }
            self.0.encrypt_in_place(number, header, payload)
        }

        fn decrypt_in_place<'a>(
            &self,
            number: u64,
            header: &[u8],
            payload: &'a mut [u8],
        ) -> Result<&'a [u8], Error> {
            self.1.now("packet opened");
            self.0.decrypt_in_place(number, header, payload)
        }

        fn tag_len(&self) -> usize {
            self.0.tag_len()
        }

        /// Less than it is, so that a connection soon has new keys, but more
        /// than the 10,000 packets that quinn-proto keeps from it: with
        /// less, each update begins the next at once. If the machine stops
        /// for a moment, that is before the peer has seen a packet with the
        /// new keys (RFC 9001, 6.1 forbids it), and the peer can read no
        /// packet any more.
        fn confidentiality_limit(&self) -> u64 {
            match std::env::var_os("GIONG_QUIC_ENGINE").is_none_or(|e| e != "quinn") {
                true => 2_000,
                false => 10_200,
            }
        }

        fn integrity_limit(&self) -> u64 {
            self.0.integrity_limit()
        }
    }

    fn provider(tries: &Tries, breaks: &Arc<AtomicBool>) -> CryptoProvider {
        let mut provider = ring::default_provider();
        let suites = provider.cipher_suites.iter().filter_map(|s| s.tls13());
        let suite = { suites }
            .find(|s| s.common.suite == CipherSuite::TLS13_AES_128_GCM_SHA256)
            .unwrap();
        // rustls wants both for as long as the program runs.
        let quic = Cipher(suite.quic.unwrap(), tries.clone(), breaks.clone());
        let quic = Box::leak(Box::new(quic));
        let suite = Tls13CipherSuite {
            common: rustls::crypto::CipherSuiteCommon {
                suite: suite.common.suite,
                hash_provider: suite.common.hash_provider,
                confidentiality_limit: suite.common.confidentiality_limit,
            },
            hkdf_provider: suite.hkdf_provider,
            aead_alg: suite.aead_alg,
            quic: Some(quic),
        };
        provider.cipher_suites = vec![SupportedCipherSuite::Tls13(Box::leak(Box::new(suite)))];
        provider
    }

    fn config(tries: &Tries) -> io::Result<ClientConfig> {
        config_that(tries, &Arc::default(), |_| {})
    }

    /// The same, whose keys panic once when `breaks` says so, with what
    /// `change` does to it.
    fn config_that(
        tries: &Tries,
        breaks: &Arc<AtomicBool>,
        change: impl FnOnce(&mut rustls::ClientConfig),
    ) -> io::Result<ClientConfig> {
        let provider = Arc::new(provider(tries, breaks));
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Mine(tries.clone())))
            .with_no_client_auth();
        tls.client_auth_cert_resolver = Arc::new(Mine(tries.clone()));
        tls.alpn_protocols = vec![ALPN[0].to_vec()];
        change(&mut tls);
        ClientConfig::new(tls)
    }

    /// Connects with `config`, asks once and leaves.
    async fn ask(client: &Endpoint, to: SocketAddr, config: ClientConfig) -> io::Result<()> {
        ask_on(&client.connect(to, "localhost", &config).await?).await
    }

    async fn ask_on(conn: &Connection) -> io::Result<()> {
        assert_eq!(answer(conn, b"hello").await?, b"5");
        Ok(())
    }

    #[test]
    fn a_configuration_runs_under_the_grants_it_was_made_under() {
        run(async {
            let (cert, key) = identity();
            let mut roots = RootCertStore::empty();
            roots.add(cert.clone()).unwrap();
            let ring = Arc::new(ring::default_provider());
            // It asks for a certificate, and does without.
            let asks = WebPkiClientVerifier::builder_with_provider(roots.into(), ring.clone())
                .allow_unauthenticated()
                .build()
                .unwrap();
            let mut tls = rustls::ServerConfig::builder_with_provider(ring)
                .with_protocol_versions(&[&TLS13])
                .unwrap()
                .with_client_cert_verifier(asks)
                .with_single_cert(vec![cert], key.into())
                .unwrap();
            tls.alpn_protocols = vec![ALPN[0].to_vec()];
            let to = serve(ServerConfig::new(tls).unwrap());
            let client = client();
            let all = [
                "greeting written",
                "certificate verified",
                "own certificate chosen",
                "key made",
                "packet sealed",
                "packet opened",
                "key dropped",
                "configuration dropped",
            ];

            // All of it granted work's.
            let tries = Tries::default();
            granted_to(to, async { ask(&client, to, config(&tries)?).await }).await;
            assert_eq!(tries.refused(&all).await, Some(true));

            // Its configuration in the hands of other work, as in a client
            // of HTTP/3 that it made.
            let tries = Tries::default();
            let theirs = granted(async { config(&tries) }).await;
            ask(&client, to, theirs).await.unwrap();
            assert_eq!(tries.refused(&all).await, Some(true));

            // And the other way round: nothing of what the operator checks
            // is refused because granted work connects.
            let tries = Tries::default();
            let ours = config(&tries).unwrap();
            granted_to(to, ask(&client, to, ours)).await;
            assert_eq!(tries.refused(&all).await, Some(false));
        });
    }

    #[derive(Debug)]
    struct Chooses(Mine, Arc<CertifiedKey>);

    impl ResolvesServerCert for Chooses {
        fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            self.0 .0.now("certificate chosen");
            Some(self.1.clone())
        }
    }

    fn server_config(tries: &Tries, identity: Arc<CertifiedKey>) -> io::Result<ServerConfig> {
        server_config_that(tries, &Arc::default(), identity, |_| {})
    }

    /// As [`config_that`].
    fn server_config_that(
        tries: &Tries,
        breaks: &Arc<AtomicBool>,
        identity: Arc<CertifiedKey>,
        change: impl FnOnce(&mut rustls::ServerConfig),
    ) -> io::Result<ServerConfig> {
        let chooses = Arc::new(Chooses(Mine(tries.clone()), identity));
        let provider = Arc::new(provider(tries, breaks));
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(chooses);
        tls.alpn_protocols = vec![ALPN[0].to_vec()];
        change(&mut tls);
        ServerConfig::new(tls)
    }

    fn certified() -> (CertificateDer<'static>, Arc<CertifiedKey>) {
        let (cert, key) = identity();
        let key = ring::sign::any_supported_type(&key.into()).unwrap();
        (cert.clone(), Arc::new(CertifiedKey::new(vec![cert], key)))
    }

    /// A server that has one client and refuses the next, and then goes.
    async fn serve_one(at: SocketAddr, config: ServerConfig, cert: &CertificateDer<'static>) {
        let work = async { Endpoint::server(at, config) };
        // Its own grant, if any, is one to listen here alone.
        let server = match at.port() {
            0 => work.await,
            _ => {
                let listens = Grant::builder("server").listen(&at.to_string());
                listens.build().unwrap().scope(|| work).await
            }
        };
        let server = server.unwrap();
        let to = server.local_addr().unwrap();
        let config = ClientConfig::with_roots([cert.clone()]).unwrap();
        let (config, client) = (config.alpn(ALPN), client());
        let conn = client.connect(to, "localhost", &config).await.unwrap();
        let theirs = server.accept().await.unwrap();
        drop(server);
        assert!(client.connect(to, "localhost", &config).await.is_err());
        drop((conn, theirs));
    }

    #[test]
    fn so_does_the_configuration_of_a_server() {
        run(async {
            let (cert, identity) = certified();
            let all = [
                "certificate chosen",
                "key made",
                "packet sealed",
                "packet opened",
                "key dropped",
                "configuration dropped",
            ];

            // Granted work's, in the endpoint of other work.
            let tries = Tries::default();
            let theirs = granted(async { server_config(&tries, identity.clone()) }).await;
            serve_one("127.0.0.1:0".parse().unwrap(), theirs, &cert).await;
            assert_eq!(tries.refused(&all).await, Some(true));

            // The operator's, in the endpoint of granted work.
            let tries = Tries::default();
            let ours = server_config(&tries, identity.clone()).unwrap();
            let free = std::net::UdpSocket::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap();
            serve_one(free, ours, &cert).await;
            assert_eq!(tries.refused(&all).await, Some(false));

            // Granted work's, which nobody used.
            let tries = Tries::default();
            drop(granted(async { server_config(&tries, identity) }).await);
            drop(granted(async { config(&tries) }).await);
            assert_eq!(tries.refused(&all[5..]).await, Some(true));
            assert_eq!(tries.count(all[5]), 3);
        });
    }

    /// The keys that new ones replaced are kept for packets that come late.
    /// quinn-proto drops them on a timer, while nothing arrives. giong's own
    /// engine drops the one it sealed with at once, and the other one when
    /// the next packet comes after its time.
    #[test]
    fn a_key_that_a_timer_drops_has_the_grant() {
        run(async {
            let (cert, key) = identity();
            let to = serve(
                ServerConfig::with_single_cert(vec![cert], key.into())
                    .unwrap()
                    .alpn(ALPN),
            );
            let tries = Tries::default();
            let theirs = granted(async { config(&tries) }).await;
            let client = client();
            let conn = client.connect(to, "localhost", &theirs).await.unwrap();
            ask_on(&conn).await.unwrap();
            let made = tries.count("key made");
            while tries.count("key made") == made {
                ask_on(&conn).await.unwrap();
            }
            let dropped = tries.count("key dropped");
            while tries.count("key dropped") < dropped + 2 {
                giong::time::sleep(Duration::from_millis(20)).await;
                // The keys may be there long before they are used.
                for _ in 0..20 {
                    ask_on(&conn).await.unwrap();
                }
            }
            assert_eq!(tries.refused(&["key dropped"]).await, Some(true));
        });
    }

    /// Gióng's own engine puts a silent connection away, and keys with code of
    /// their own with it. Whoever uses it next brings it back: the driver when
    /// a packet comes, or a task that writes, which has other grants or none.
    #[test]
    fn a_connection_that_comes_back_from_rest_has_its_grants() {
        // It is looked at for silence every second, and needs two looks.
        let native = std::env::var_os("GIONG_QUIC_ENGINE").is_none_or(|e| e != "quinn");
        let silence = Duration::from_millis(if native { 3500 } else { 10 });
        run(async {
            let (cert, identity) = certified();
            let tries = Tries::default();
            let theirs = granted(async { server_config(&tries, identity) }).await;
            let server = Endpoint::server("127.0.0.1:0".parse().unwrap(), theirs).unwrap();
            let to = server.local_addr().unwrap();
            let config = ClientConfig::with_roots([cert]).unwrap().alpn(ALPN);
            let client = client();
            let mut conns = Vec::new();
            for _ in 0..2 {
                let ours = client.connect(to, "localhost", &config).await.unwrap();
                let theirs = server.accept().await.unwrap();
                let (mut up, down) = ours.open_bi().await.unwrap();
                up.write_all(b"one").await.unwrap();
                let (send, mut recv) = theirs.accept_bi().await.unwrap();
                assert_eq!(recv.read().await.unwrap().unwrap(), "one");
                conns.push((ours, up, down, theirs, send, recv));
            }
            let ran = ["packet sealed", "packet opened"];
            let mut writes = true;
            for (_, up, down, _, send, recv) in &mut conns {
                giong::time::sleep(silence).await;
                tries.0.lock().unwrap().clear();
                if writes {
                    send.write_all(b"two").await.unwrap();
                    assert_eq!(down.read().await.unwrap().unwrap(), "two");
                } else {
                    up.write_all(b"two").await.unwrap();
                    assert_eq!(recv.read().await.unwrap().unwrap(), "two");
                }
                assert_eq!(tries.refused(&ran).await, Some(true), "it writes: {writes}");
                writes = false;
            }
            // As are the keys of one that closes at rest.
            giong::time::sleep(silence).await;
            tries.0.lock().unwrap().clear();
            drop(conns);
            assert_eq!(tries.refused(&["key dropped"]).await, Some(true));
        });
    }

    /// Where a client keeps its tickets and a server its sessions.
    #[derive(Debug)]
    struct Keeps(
        Mine,
        ClientSessionMemoryCache,
        Arc<ServerSessionMemoryCache>,
    );

    impl Keeps {
        fn new(tries: &Tries) -> Arc<Self> {
            let (tickets, sessions) = (
                ClientSessionMemoryCache::new(8),
                ServerSessionMemoryCache::new(8),
            );
            Arc::new(Keeps(Mine(tries.clone()), tickets, sessions))
        }
    }

    impl ClientSessionStore for Keeps {
        fn set_kx_hint(&self, name: ServerName<'static>, group: NamedGroup) {
            self.1.set_kx_hint(name, group);
        }

        fn kx_hint(&self, name: &ServerName<'_>) -> Option<NamedGroup> {
            self.1.kx_hint(name)
        }

        fn set_tls12_session(&self, _: ServerName<'static>, _: Tls12ClientSessionValue) {
            unreachable!("QUIC has TLS 1.3 only")
        }

        fn tls12_session(&self, _: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
            None
        }

        fn remove_tls12_session(&self, _: &ServerName<'static>) {}

        fn insert_tls13_ticket(&self, name: ServerName<'static>, ticket: Tls13ClientSessionValue) {
            self.0 .0.now("ticket kept");
            self.1.insert_tls13_ticket(name, ticket);
        }

        fn take_tls13_ticket(&self, name: &ServerName<'static>) -> Option<Tls13ClientSessionValue> {
            self.0 .0.now("ticket taken");
            self.1.take_tls13_ticket(name)
        }
    }

    impl StoresServerSessions for Keeps {
        fn put(&self, key: Vec<u8>, value: Vec<u8>) -> bool {
            self.0 .0.now("session kept");
            self.2.put(key, value)
        }

        fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
            self.2.get(key)
        }

        fn take(&self, key: &[u8]) -> Option<Vec<u8>> {
            self.0 .0.now("session taken");
            self.2.take(key)
        }

        fn can_cache(&self) -> bool {
            true
        }
    }

    /// Early data needs both: they are asked when a connection comes, and
    /// given something after the handshake.
    #[test]
    fn tickets_and_sessions_are_kept_under_the_grants_too() {
        run(async {
            let (_, identity) = certified();
            let (theirs, ours) = (Tries::default(), Tries::default());
            let off = &Arc::default();
            let server = granted(async {
                let keeps = Keeps::new(&theirs);
                let config =
                    server_config_that(&theirs, off, identity, |tls| tls.session_storage = keeps)?;
                Ok(config.early_data(true))
            });
            let to = serve(server.await);
            let config = granted(async {
                let keeps = Keeps::new(&ours);
                let config = config_that(&ours, off, |tls| {
                    tls.resumption = Resumption::store(keeps);
                })?;
                Ok(config.early_data(true))
            });
            let (config, client) = (config.await, client());
            ask(&client, to, config.clone()).await.unwrap();
            let conn = client.connect_early(to, "localhost", &config).await;
            let conn = conn.unwrap();
            ask_on(&conn).await.unwrap();
            assert!(conn.handshake().await.unwrap(), "no early data was sent");
            drop((conn, config));
            let client_did = ["ticket kept", "ticket taken", "packet sealed"];
            assert_eq!(ours.refused(&client_did).await, Some(true));
            let server_did = ["session kept", "session taken", "packet opened"];
            assert_eq!(theirs.refused(&server_did).await, Some(true));
        });
    }

    /// What a verifier does that takes no certificate.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Fails {
        Panics,
        /// It gives an error whose text panics, or whose destructor does.
        TextPanics,
        DropPanics,
    }

    impl Fails {
        const ALL: [Fails; 3] = [Fails::Panics, Fails::TextPanics, Fails::DropPanics];

        fn now<T>(self, tries: &Tries) -> Result<T, Error> {
            tries.now("about to fail");
            if self == Fails::Panics {
                std::panic::panic_any(Thrown(tries.clone()));
            }
            Err(OtherError(Arc::new(Refusal(tries.clone(), self))).into())
        }

        /// What runs of it, and then goes with the connection.
        fn runs(self) -> &'static [&'static str] {
            match self {
                Fails::Panics => &["about to fail", "panic value dropped"],
                _ => &[
                    "about to fail",
                    "text written",
                    "error dropped",
                    "panic value dropped",
                ],
            }
        }
    }

    #[derive(Debug)]
    struct Refusal(Tries, Fails);

    impl fmt::Display for Refusal {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.now("text written");
            if self.1 == Fails::TextPanics {
                std::panic::panic_any(Thrown(self.0.clone()));
            }
            f.write_str("not this one")
        }
    }

    impl std::error::Error for Refusal {}

    impl Drop for Refusal {
        fn drop(&mut self) {
            self.0.now("error dropped");
            if self.1 == Fails::DropPanics {
                std::panic::panic_any(Thrown(self.0.clone()));
            }
        }
    }

    /// Takes no certificate, of a server or of a client that shows one.
    #[derive(Debug)]
    struct Refuses(Mine, Fails);

    impl ServerCertVerifier for Refuses {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            self.1.now(&self.0 .0)
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            self.0.verify_tls12_signature(message, cert, dss)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            self.0.verify_tls13_signature(message, cert, dss)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.supported_verify_schemes()
        }
    }

    impl ClientCertVerifier for Refuses {
        fn client_auth_mandatory(&self) -> bool {
            false
        }

        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }

        fn verify_client_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: UnixTime,
        ) -> Result<ClientCertVerified, Error> {
            self.1.now(&self.0 .0)
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            self.0.verify_tls12_signature(message, cert, dss)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            self.0.verify_tls13_signature(message, cert, dss)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.supported_verify_schemes()
        }
    }

    /// A panic of granted code in the handshake costs that connection, and
    /// no other of the endpoint, also one of an error that the code gave.
    /// What it panicked with is the granted work's too, and goes under its
    /// grant.
    #[test]
    fn a_panic_of_granted_code_ends_its_own_connection() {
        run(async {
            let (cert, key) = identity();
            let to = serve(
                ServerConfig::with_single_cert(vec![cert], key.into())
                    .unwrap()
                    .alpn(ALPN),
            );
            let client = client();
            let ours = config(&Tries::default()).unwrap();
            let other = client.connect(to, "localhost", &ours).await.unwrap();
            for fails in Fails::ALL {
                let tries = Tries::default();
                let refuses = granted(async {
                    config_that(&tries, &Arc::default(), |tls| {
                        let verifier = Arc::new(Refuses(Mine(tries.clone()), fails));
                        tls.dangerous().set_certificate_verifier(verifier);
                    })
                });
                let refuses = refuses.await;
                let e = client.connect(to, "localhost", &refuses).await.err();
                assert_eq!(code(&e.expect("it failed")), Some(Code::QuicConnect));
                drop(refuses);
                let all = [fails.runs(), &["configuration dropped"]].concat();
                assert_eq!(tries.refused(&all).await, Some(true), "{fails:?}");
                ask_on(&other).await.expect("the other connection is lost");
            }
        });
    }

    /// The same of a server, whose clients choose when its code runs: by the
    /// certificate they show.
    #[test]
    fn a_client_that_is_refused_ends_its_own_connection() {
        run(async {
            let (cert, identity) = certified();
            let (shown, key) = super::identity();
            let ring = Arc::new(ring::default_provider());
            let mut roots = RootCertStore::empty();
            roots.add(cert).unwrap();
            let mut shows = rustls::ClientConfig::builder_with_provider(ring.clone())
                .with_protocol_versions(&[&TLS13])
                .unwrap()
                .with_root_certificates(roots)
                .with_client_auth_cert(vec![shown], key.into())
                .unwrap();
            shows.alpn_protocols = vec![ALPN[0].to_vec()];
            let mut shows_none = shows.clone();
            shows_none.client_auth_cert_resolver = Arc::new(Mine(Tries::default()));
            let shows = ClientConfig::new(shows).unwrap();
            let shows_none = ClientConfig::new(shows_none).unwrap();
            for fails in Fails::ALL {
                let tries = Tries::default();
                let config = granted(async {
                    let mut tls = rustls::ServerConfig::builder_with_provider(ring.clone())
                        .with_protocol_versions(&[&TLS13])
                        .unwrap()
                        .with_client_cert_verifier(Arc::new(Refuses(Mine(tries.clone()), fails)))
                        .with_cert_resolver(Arc::new(Chooses(
                            Mine(tries.clone()),
                            identity.clone(),
                        )));
                    tls.alpn_protocols = vec![ALPN[0].to_vec()];
                    ServerConfig::new(tls)
                });
                let to = serve(config.await);
                let client = client();
                let other = client.connect(to, "localhost", &shows_none).await.unwrap();
                ask_on(&other).await.unwrap();
                // Its own handshake may be over before the server reads the
                // certificate.
                if let Ok(conn) = client.connect(to, "localhost", &shows).await {
                    assert!(conn.accept_uni().await.is_err());
                }
                assert_eq!(tries.refused(fails.runs()).await, Some(true), "{fails:?}");
                ask_on(&other).await.expect("the other connection is lost");
            }
        });
    }

    /// Whether the driver of the client that `conn` is a connection of may
    /// not listen: how a waker fares that it calls and that has no grant.
    async fn the_driver_is_refused(conn: &Connection) -> bool {
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let tries = Tries::default();
        let waker = Waker::from(Arc::new(tries.clone()));
        let polled = pin!(recv.read()).poll(&mut Context::from_waker(&waker));
        assert!(polled.is_pending());
        send.finish().unwrap();
        tries.refused(&["woken"]).await.unwrap()
    }

    /// The driver that takes over after a panic has the grants of the one
    /// that panicked, for what it calls itself and for the socket: a client
    /// goes where the first one went, and nowhere else.
    #[test]
    fn the_next_driver_of_a_client_has_the_grants_of_the_first() {
        run(async {
            let (cert, key) = identity();
            let to = serve(
                ServerConfig::with_single_cert(vec![cert], key.into())
                    .unwrap()
                    .alpn(ALPN),
            );
            let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let elsewhere = silent.local_addr().unwrap();
            let (tries, breaks) = (Tries::default(), Arc::default());
            // Made under a rule that allows what it tries, and no other.
            let listens = Grant::builder("listens").listen("127.0.0.1:0").build();
            let config = async { config_that(&tries, &breaks, |_| {}) };
            let config = &listens.unwrap().scope(|| config).await.unwrap();
            let endpoint = &granted_to(to, async { Ok(client()) }).await;
            for _ in 0..3 {
                let conn = endpoint.connect(to, "localhost", config).await.unwrap();
                assert!(the_driver_is_refused(&conn).await);
                let e = endpoint.connect(elsewhere, "localhost", config).await.err();
                assert_eq!(code(&e.expect("no rule")), Some(Code::GrantDenied));
                breaks.store(true, Ordering::Relaxed);
                conn.open_uni()
                    .await
                    .unwrap()
                    .write_all(b"x")
                    .await
                    .unwrap();
                let e = conn.accept_uni().await.err().expect("no driver panicked");
                assert!(e.to_string().contains("panicked"), "{e}");
            }
            // The code of the configuration goes on with its own, and so does
            // what it panicked with.
            let ran = ["packet sealed", "panic value dropped"];
            assert_eq!(tries.refused(&ran).await, Some(false));
        });
    }

    /// The same of a server: the next driver answers whoever asks, with the
    /// rule to listen alone, and the configuration keeps its grants there.
    #[test]
    fn the_next_driver_of_a_server_has_the_grants_of_the_first() {
        run(async {
            let (cert, identity) = certified();
            let (tries, breaks) = (Tries::default(), Arc::default());
            let config = granted(async {
                let change = |_: &mut rustls::ServerConfig| {};
                server_config_that(&tries, &breaks, identity, change)
            });
            let config = config.await;
            // A rule under which what the configuration tries is allowed.
            let listens = Grant::builder("server").listen("127.0.0.1:0").build();
            let to = listens.unwrap().scope(|| async { serve(config) }).await;
            let config = ClientConfig::with_roots([cert]).unwrap().alpn(ALPN);
            let client = client();
            for panics in 1..=3 {
                let conn = client.connect(to, "localhost", &config).await.unwrap();
                ask_on(&conn).await.unwrap();
                breaks.store(true, Ordering::Relaxed);
                // The next driver does not know the connection, and says so.
                let e = answer(&conn, b"lost").await.unwrap_err();
                assert_eq!(code(&e), Some(Code::QuicConnectionLost), "{e}");
                assert_eq!(tries.count("panic value dropped"), panics);
            }
            let ran = ["certificate chosen", "packet sealed", "key dropped"];
            assert_eq!(tries.refused(&ran).await, Some(true));
        });
    }
}

/// What a server says to somebody who has no connection is an answer as well:
/// that it does not speak the version asked for, here.
#[test]
fn a_server_that_may_listen_answers_strangers() {
    run(async {
        let (cert, key) = identity();
        let config = ServerConfig::with_single_cert(vec![cert], key.into()).unwrap();
        let config = config.alpn(ALPN);
        let listens = Grant::builder("server").listen("127.0.0.1:0").build();
        let server = listens.unwrap().scope(|| async { serve(config) }).await;
        let asks = UdpSocket::bind("127.0.0.1:0").unwrap();
        // A long header with a version kept for this (RFC 9000, 15), and
        // connection IDs of eight bytes.
        let mut hello = vec![0xc0, 0x1a, 0x2a, 0x3a, 0x4a, 8, 1, 2, 3, 4, 5, 6, 7, 8, 8];
        hello.extend([9; 8]);
        hello.resize(1200, 0);
        asks.send_to(hello, server).await.0.unwrap();
        let (answer, from) = asks.recv_from().await.unwrap();
        assert_eq!((from, &answer[1..5]), (server, &[0; 4][..]));
    });
}

/// The first datagram says where the client is: the server answers it there,
/// and waits for no other. This client gets nothing more to it before that.
#[test]
fn a_server_that_may_listen_answers_the_first_datagram() {
    run(async {
        let (cert, key) = identity();
        let config = ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
        let config = config.alpn(ALPN);
        let listens = Grant::builder("server").listen("127.0.0.1:0").build();
        let server = listens.unwrap().scope(|| async { serve(config) }).await;
        let bind = || Rc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let (front, back) = (bind(), bind());
        let at = front.local_addr().unwrap();
        let (client_at, answered) = (Rc::new(Cell::new(None)), Rc::new(Cell::new(false)));
        drop(giong::spawn({
            let (front, back) = (front.clone(), back.clone());
            let (client_at, answered) = (client_at.clone(), answered.clone());
            async move {
                while let Ok((datagram, _)) = back.recv_from().await {
                    answered.set(true);
                    let to = client_at.get().unwrap();
                    front.send_to(datagram.to_vec(), to).await.0.unwrap();
                }
            }
        }));
        drop(giong::spawn(async move {
            while let Ok((datagram, from)) = front.recv_from().await {
                if client_at.replace(Some(from)).is_none() || answered.get() {
                    back.send_to(datagram.to_vec(), server).await.0.unwrap();
                }
            }
        }));
        let config = ClientConfig::with_roots([cert]).unwrap().alpn(ALPN);
        let conn = client().connect(at, "localhost", &config).await.unwrap();
        assert_eq!(answer(&conn, b"hello").await.unwrap(), b"5");
    });
}

/// A rule to listen is all a server needs, as over TCP: it answers whoever
/// asks it, also a client that goes on from another address. The rule does not
/// let it ask anybody itself.
#[test]
fn a_server_that_may_listen_answers_its_clients() {
    asks_through_a_relay(&[0, 1], 0);
}

/// Somebody who sees a client's datagrams sends each of them again, from more
/// addresses than a connection remembers: the server goes on with its client.
#[test]
fn copies_of_a_clients_datagrams_do_not_silence_a_server() {
    asks_through_a_relay(&[0; 10], 8);
}

/// Asks a server that may only listen once for each of `through`: the one of
/// two sockets of a relay that is the client's address meanwhile, where
/// nothing that goes to the other arrives. Each of the client's datagrams goes
/// to the server from `copies` other addresses too.
fn asks_through_a_relay(through: &'static [usize], copies: usize) {
    run(async move {
        let (cert, key) = identity();
        let config = ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
        let config = config.alpn(ALPN);
        let listens = Grant::builder("server").listen("127.0.0.1:0").build();
        let server = listens.unwrap().scope(|| async { serve(config) }).await;

        let bind = || Rc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let (front, back) = (bind(), [bind(), bind()]);
        let at = front.local_addr().unwrap();
        let (now, client_at) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(None)));
        for (which, from_server) in back.clone().into_iter().enumerate() {
            let (front, client_at, now) = (front.clone(), client_at.clone(), now.clone());
            drop(giong::spawn(async move {
                while let Ok((datagram, _)) = from_server.recv_from().await {
                    if now.get() == which {
                        let to = client_at.get().unwrap();
                        front.send_to(datagram.to_vec(), to).await.0.unwrap();
                    }
                }
            }));
        }
        let which = now.clone();
        let others: Vec<_> = (0..copies).map(|_| bind()).collect();
        drop(giong::spawn(async move {
            while let Ok((datagram, from)) = front.recv_from().await {
                client_at.set(Some(from));
                for out in [&back[which.get()]].into_iter().chain(&others) {
                    out.send_to(datagram.to_vec(), server).await.0.unwrap();
                }
            }
        }));

        let config = ClientConfig::with_roots([cert]).unwrap().alpn(ALPN);
        let conn = client().connect(at, "localhost", &config).await.unwrap();
        for socket in through {
            now.set(*socket);
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"a question").await.unwrap();
            send.finish().unwrap();
            assert_eq!(recv.read_to_end(64).await.unwrap(), b"10");
        }
    });
}

/// All of the above on quinn-proto, which a process picks for itself.
#[test]
fn it_is_the_same_on_quinn() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--skip", "it_is_the_same_on_quinn"])
        .env("GIONG_QUIC_ENGINE", "quinn")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
}
