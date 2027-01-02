//! Certificates that an ACME client keeps renewed (giong-http's `acme`
//! feature): a set that starts empty, and the answer to the certificate
//! authority's TLS-ALPN-01 check (RFC 8737) on the port that serves
//! everyone else.
//!
//! The authority connects to port 443, asks for the name through SNI and
//! offers the one protocol `acme-tls/1`. The answer is a self-signed
//! certificate for the name that holds the hash of the authority's token.
//! The connection then ends: it never carries data.
//!
//! None of this runs for a set made from PEM.

pub(crate) mod order;

use std::borrow::Cow;
use std::io;
use std::ops::Deref;
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use giong::error::{code, Code};
use giong::net::TcpStream;
use giong::time::timeout;
use giong::RecvBuf;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::PrivateKeyDer;
use rustls::server::{ClientHello, NoServerSessionStorage, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::ServerConfig;

use crate::{
    bad_key, coded, handshake_eof, handshake_timed_out, mismatched_key, Certificates, TlsAcceptor,
    TlsStream,
};

/// The protocol the authority offers, and nothing else beside it.
pub(crate) const ALPN: &[u8] = b"acme-tls/1";

/// The hash to answer with for a name, if the authority is checking it.
pub(crate) type Answer =
    Arc<dyn Fn(&str) -> Option<[u8; 32]> + Send + Sync + UnwindSafe + RefUnwindSafe>;

/// The longest ClientHello read before the handshake starts. A longer one
/// is left to rustls, which has its own limit.
const MAX_HELLO: usize = 64 * 1024;

/// How long the end of a check may take to send.
const GOODBYE: Duration = Duration::from_secs(1);

/// What the start of a connection says.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Hello {
    /// The ClientHello goes on in bytes not received yet.
    Incomplete,
    /// An authority checks this name.
    Check(String),
    /// Anything else, a broken ClientHello included: rustls answers it.
    Other,
}

/// Reads fields off a byte string; `None` once it is too short.
pub(crate) struct Reader<'a>(pub(crate) &'a [u8]);

impl<'a> Reader<'a> {
    pub(crate) fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = (self.0.get(..n)?, self.0.get(n..)?);
        self.0 = rest;
        Some(head)
    }

    /// A field after its length, a number of `width` bytes.
    pub(crate) fn field(&mut self, width: usize) -> Option<Reader<'a>> {
        let len = self.take(width)?;
        let len = len.iter().fold(0, |n, b| n << 8 | usize::from(*b));
        self.take(len).map(Reader)
    }
}

/// Reads `received`, everything the client has sent so far.
pub(crate) fn read_hello(received: &[u8]) -> Hello {
    match client_hello(received) {
        Message::Incomplete => Hello::Incomplete,
        Message::Other => Hello::Other,
        Message::Hello(hello) => checked_name(&hello).map_or(Hello::Other, Hello::Check),
    }
}

/// The message a connection starts with.
pub(crate) enum Message<'a> {
    /// It goes on in bytes not received yet.
    Incomplete,
    /// The body of a ClientHello.
    Hello(Cow<'a, [u8]>),
    /// Not a ClientHello, or a longer one than is read here.
    Other,
}

/// The ClientHello in `received`, out of its records.
pub(crate) fn client_hello(received: &[u8]) -> Message<'_> {
    let mut message: Cow<'_, [u8]> = Cow::Borrowed(&[]);
    let mut records = received;
    loop {
        if let Some(header) = message.get(..4) {
            if header[0] != 1 {
                return Message::Other;
            }
            let len =
                usize::from(header[1]) << 16 | usize::from(header[2]) << 8 | usize::from(header[3]);
            if len > MAX_HELLO {
                return Message::Other;
            }
            if message.len() >= 4 + len {
                return Message::Hello(match message {
                    Cow::Borrowed(message) => Cow::Borrowed(&message[4..4 + len]),
                    Cow::Owned(message) => Cow::Owned(message[4..4 + len].to_vec()),
                });
            }
        }
        if records.first().is_some_and(|t| *t != 22) {
            return Message::Other;
        }
        let mut reader = Reader(records);
        let Some(payload) = reader.take(3).and_then(|_| reader.field(2)) else {
            return if received.len() > MAX_HELLO {
                Message::Other
            } else {
                Message::Incomplete
            };
        };
        if payload.0.is_empty() {
            return Message::Other;
        }
        records = reader.0;
        if message.is_empty() {
            message = Cow::Borrowed(payload.0);
        } else {
            message.to_mut().extend_from_slice(payload.0);
        }
    }
}

/// The extensions of a ClientHello: each its type, then its body after its
/// length.
pub(crate) fn extensions(hello: &[u8]) -> Option<Reader<'_>> {
    let mut hello = Reader(hello);
    hello.take(2 + 32)?; // version, random
    hello.field(1)?; // session id
    hello.field(2)?; // cipher suites
    hello.field(1)?; // compression methods
    hello.field(2)
}

/// The name of a ClientHello that offers `acme-tls/1` alone.
fn checked_name(hello: &[u8]) -> Option<String> {
    let mut extensions = extensions(hello)?;
    let (mut name, mut check) = (None, false);
    while !extensions.0.is_empty() {
        let kind = extensions.take(2)?;
        let mut body = extensions.field(2)?;
        match kind {
            // server_name: a list of (type, name); type 0 is a DNS name.
            [0, 0] => {
                let mut list = body.field(2)?;
                if list.take(1)? == [0] {
                    name = std::str::from_utf8(list.field(2)?.0).ok();
                }
            }
            // application_layer_protocol_negotiation
            [0, 16] => {
                let mut list = body.field(2)?;
                check = list.field(1)?.0 == ALPN && list.0.is_empty();
            }
            _ => {}
        }
    }
    if check {
        // A name with its trailing dot is the same name, to rustls too.
        name.map(|name| name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase())
    } else {
        None
    }
}

/// The first bytes of a connection, read before its handshake starts.
pub(crate) enum Start {
    /// As the socket gave them.
    Received(RecvBuf),
    /// Joined, for a ClientHello that came in pieces.
    Joined(Vec<u8>),
}

impl Deref for Start {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Received(buf) => buf,
            Self::Joined(bytes) => bytes,
        }
    }
}

/// Receives while what has come, `first` and more, is not `enough`, and returns
/// all of it, for the handshake.
///
/// Gives each receive buffer back before it waits for the next: a client
/// that sends a byte at a time would hold thousands.
pub(crate) async fn receive_enough(
    tcp: &TcpStream,
    first: RecvBuf,
    started: Instant,
    limit: Duration,
    enough: impl Fn(&[u8]) -> bool,
) -> io::Result<Start> {
    if enough(&first) {
        return Ok(Start::Received(first));
    }
    let mut received = first.to_vec();
    drop(first);
    while !enough(&received) {
        let left = limit.saturating_sub(started.elapsed());
        let next = match timeout(left, tcp.recv()).await {
            Ok(next) => next?,
            Err(_) => return Err(handshake_timed_out(limit)),
        };
        if next.is_empty() {
            return Err(handshake_eof());
        }
        received.extend_from_slice(&next);
    }
    Ok(Start::Joined(received))
}

/// The configuration that answers `hello`, when it is a check of a name an
/// order is open for.
pub(crate) fn config_for(
    certificates: &Certificates,
    hello: &Hello,
) -> io::Result<Option<Arc<ServerConfig>>> {
    let Hello::Check(name) = hello else {
        return Ok(None);
    };
    let Some(digest) = certificates.answer(name) else {
        return Ok(None);
    };
    let (chain, key) = crate::self_signed::acme_challenge(
        name,
        &digest,
        SystemTime::now(),
        Duration::from_secs(3600),
    )?;
    let chain = crate::pem_certs(chain.as_bytes())?;
    let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).map_err(bad_key)?;
    let key = crate::provider().key_provider.load_private_key(key);
    // Not `CertifiedKey::from_der`: its comparison of the pair, made here
    // together, fails on a critical extension it does not know.
    let key = CertifiedKey::new(chain, key.map_err(mismatched_key)?);
    // Never asks for a client certificate, whatever the acceptor does: the
    // authority has none.
    let verifier = rustls::server::WebPkiClientVerifier::no_client_auth();
    let [mut config, ..] = crate::server_configs(Arc::new(One(Arc::new(key))), verifier)?;
    config.alpn_protocols = vec![ALPN.to_vec()];
    config.send_tls13_tickets = 0;
    config.session_storage = Arc::new(NoServerSessionStorage {});
    Ok(Some(Arc::new(config)))
}

/// Presents one certificate.
#[derive(Debug)]
struct One(Arc<CertifiedKey>);

impl ResolvesServerCert for One {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }
}

/// [`TlsAcceptor::accept`] for a set an ACME client keeps.
pub(crate) async fn accept(
    acceptor: &TlsAcceptor,
    certificates: &Certificates,
    tcp: TcpStream,
) -> io::Result<TlsStream> {
    match acceptor.handshake(tcp, Some(certificates)).await {
        Ok(tls) if tls.alpn_protocol().as_deref() == Some(ALPN) => {
            let _ = timeout(GOODBYE, tls.shutdown()).await;
            Err(coded(
                Code::AcmeCheck,
                "the certificate authority checked a name of this server; the connection has \
                 done its work and carries no data",
                "nothing to fix: go on accepting. A connection like this comes with each \
                 certificate ordered.",
            ))
        }
        Err(e) if certificates.is_empty() && code(&e) == Some(Code::TlsProtocol) => Err(coded(
            Code::AcmeNoCertificate,
            "a client connected before the server's first certificate was issued, and was \
             refused",
            "wait for giong_http::acme::Renewer::ready before telling clients about the server; \
             if it never resolves, Renewer::status has the authority's answer.",
        )),
        other => other,
    }
}

/// An empty set for an ACME client to fill with
/// [`replace_pem`](Certificates::replace_pem). `answer` gives the SHA-256 of
/// the key authorization for a name (in lower case) that the authority is
/// to check; it is called on the worker, for handshakes that offer
/// `acme-tls/1` only.
pub fn certificates(
    answer: impl Fn(&str) -> Option<[u8; 32]> + Send + Sync + UnwindSafe + RefUnwindSafe + 'static,
) -> Certificates {
    Certificates::answering(Arc::new(answer))
}

/// Reads `sent` here and with rustls. Never panics, and both see the same
/// check: the name and the one protocol of a ClientHello that rustls takes.
#[cfg(any(test, fuzzing))]
pub fn check_hello(sent: &[u8]) {
    let hello = read_hello(sent);
    let mut acceptor = rustls::server::Acceptor::default();
    let mut rest = sent;
    while !rest.is_empty() {
        if acceptor.read_tls(&mut rest).is_err() {
            return;
        }
        let accepted = match acceptor.accept() {
            Ok(None) => continue,
            Ok(Some(accepted)) => accepted,
            Err(_) => return,
        };
        let theirs = accepted.client_hello();
        let alone = theirs.alpn().is_some_and(|protocols| protocols.eq([ALPN]));
        match theirs.server_name() {
            Some(name) if alone => assert_eq!(hello, Hello::Check(name.to_ascii_lowercase())),
            _ => assert!(!matches!(hello, Hello::Check(_)), "{hello:?}"),
        }
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(width: usize, body: &[u8]) -> Vec<u8> {
        let mut out = body.len().to_be_bytes()[8 - width..].to_vec();
        out.extend_from_slice(body);
        out
    }

    /// A ClientHello message for `name` offering `protocols`.
    fn hello(name: &str, protocols: &[&[u8]]) -> Vec<u8> {
        let mut server_name = vec![0];
        server_name.extend(field(2, name.as_bytes()));
        let protocols: Vec<u8> = protocols.iter().flat_map(|p| field(1, p)).collect();
        let mut extensions = vec![0, 0];
        extensions.extend(field(2, &field(2, &server_name)));
        extensions.extend([0, 51]); // a key share, to be skipped
        extensions.extend(field(2, &[7; 1200]));
        extensions.extend([0, 16]);
        extensions.extend(field(2, &field(2, &protocols)));
        let mut body = vec![3, 3];
        body.extend([7; 32]);
        body.extend(field(1, &[9; 32]));
        body.extend(field(2, &[0x13, 0x01]));
        body.extend(field(1, &[0]));
        body.extend(field(2, &extensions));
        let mut message = vec![1];
        message.extend(field(3, &body));
        message
    }

    /// `message` in records of at most `size` bytes.
    fn records(message: &[u8], size: usize) -> Vec<u8> {
        message
            .chunks(size)
            .flat_map(|part| {
                let mut record = vec![22, 3, 1];
                record.extend(field(2, part));
                record
            })
            .collect()
    }

    #[test]
    fn a_check_is_told_from_other_clients_wherever_the_bytes_are_cut() {
        let check = hello("API.example.com", &[ALPN]);
        for size in [1, 7, 500, 16_384] {
            let sent = records(&check, size);
            for cut in 0..sent.len() {
                assert_eq!(read_hello(&sent[..cut]), Hello::Incomplete, "{size} {cut}");
            }
            let whole = Hello::Check("api.example.com".into());
            assert_eq!(read_hello(&sent), whole, "{size}");
            // Bytes after it change nothing.
            let mut more = sent;
            more.extend([20, 3, 3, 0, 1, 1]);
            assert_eq!(read_hello(&more), whole, "{size}");
        }
    }

    #[test]
    fn a_trailing_dot_is_not_part_of_the_name() {
        for name in ["example.co.", "EXAMPLE.co."] {
            let sent = records(&hello(name, &[ALPN]), 16_384);
            assert_eq!(read_hello(&sent), Hello::Check("example.co".into()));
            check_hello(&sent);
        }
        // Two dots are no name to rustls.
        check_hello(&records(&hello("example.co..", &[ALPN]), 16_384));
        check_hello(&records(&hello(".", &[ALPN]), 16_384));
    }

    #[test]
    fn only_acme_tls_alone_is_a_check() {
        for protocols in [
            &[&b"h2"[..], b"http/1.1"][..],
            &[ALPN, b"h2"],
            &[b"h2", ALPN],
            &[b"acme-tls/2"],
            &[],
        ] {
            let sent = records(&hello("example.com", protocols), 16_384);
            assert_eq!(read_hello(&sent), Hello::Other, "{protocols:?}");
        }
    }

    #[test]
    fn what_is_not_a_client_hello_is_left_to_rustls() {
        // Plain HTTP, an alert, a ServerHello, an empty record, a message
        // that says it is 16 MiB long, and records that never end one.
        assert_eq!(read_hello(b"GET / HTTP/1.1\r\n"), Hello::Other);
        assert_eq!(read_hello(&[21, 3, 3, 0, 2, 2, 40]), Hello::Other);
        assert_eq!(read_hello(&records(&[2, 0, 0, 1, 0], 99)), Hello::Other);
        assert_eq!(read_hello(&[22, 3, 1, 0, 0]), Hello::Other);
        assert_eq!(
            read_hello(&records(&[1, 0xff, 0xff, 0xff], 99)),
            Hello::Other
        );
        // A ClientHello with one byte changed: what rustls makes of it.
        let good = hello("example.com", &[ALPN]);
        for at in 0..good.len() {
            for flip in [1, 0x80, 0xff] {
                let mut bad = good.clone();
                bad[at] ^= flip;
                check_hello(&records(&bad, 16_384));
            }
        }
    }
}
