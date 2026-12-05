//! A giong server cannot be steered off the post-quantum key exchange by a
//! ClientHello that prefers X25519MLKEM768 but carries only an X25519 key
//! share.
//!
//! That is the shape RUSTSEC-2026-0349 produced in rustls clients: after
//! an unauthenticated ServerHello chose X25519, later ClientHellos to that
//! server still listed X25519MLKEM768 first in `supported_groups` but sent
//! only an X25519 share, and a server that took the share finished with
//! classical key exchange only ("harvest now, decrypt later"). The answer
//! the server owes such a client is a HelloRetryRequest for the group it
//! listed first (RFC 9846, section 4.1.4; draft-ietf-tls-key-share-prediction,
//! section 4). The ClientHellos are written byte by byte here, so the test
//! depends on no client's behaviour.

use giong::net::{TcpListener, TcpStream};
use giong_tls::{Certificates, TlsAcceptor};

const X25519: u16 = 0x001d;
const X25519_MLKEM768: u16 = 0x11ec;
const SECP256R1: u16 = 0x0017;

/// SHA-256 of "HelloRetryRequest": the random of a HelloRetryRequest
/// (RFC 9846, section 4.1.3).
const RETRY_RANDOM: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91,
    0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];

/// An X25519 public key (RFC 7748, section 6.1, Alice's).
const X25519_PUBLIC: [u8; 32] = [
    0x85, 0x20, 0xf0, 0x09, 0x89, 0x30, 0xa7, 0x54, 0x74, 0x8b, 0x7d, 0xdc, 0xb4, 0x3e, 0xf7, 0x5a,
    0x0d, 0xbf, 0x3a, 0x0d, 0x26, 0x38, 0x1a, 0xf4, 0xeb, 0xa4, 0xa9, 0x8e, 0xaa, 0x9b, 0x4e, 0x6a,
];

fn u16be(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

/// `body` behind a length of `width` bytes.
fn framed(out: &mut Vec<u8>, width: usize, body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes()[4 - width..]);
    out.extend_from_slice(body);
}

fn extension(out: &mut Vec<u8>, kind: u16, body: &[u8]) {
    u16be(out, kind);
    framed(out, 2, body);
}

/// A TLS 1.3 ClientHello for `localhost` listing `groups` in that order
/// and sending one X25519 key share, in its record.
fn client_hello(groups: &[u16]) -> Vec<u8> {
    let mut exts = Vec::new();
    let mut name = vec![0];
    framed(&mut name, 2, b"localhost");
    let mut names = Vec::new();
    framed(&mut names, 2, &name);
    extension(&mut exts, 0x0000, &names); // server_name
    extension(&mut exts, 0x002b, &[2, 0x03, 0x04]); // supported_versions: TLS 1.3
    let mut list = Vec::new();
    for &g in groups {
        u16be(&mut list, g);
    }
    let mut body = Vec::new();
    framed(&mut body, 2, &list);
    extension(&mut exts, 0x000a, &body); // supported_groups
    let mut schemes = Vec::new();
    for s in [0x0403u16, 0x0804, 0x0807] {
        u16be(&mut schemes, s);
    }
    let mut body = Vec::new();
    framed(&mut body, 2, &schemes);
    extension(&mut exts, 0x000d, &body); // signature_algorithms
    let mut share = Vec::new();
    u16be(&mut share, X25519);
    framed(&mut share, 2, &X25519_PUBLIC);
    let mut body = Vec::new();
    framed(&mut body, 2, &share);
    extension(&mut exts, 0x0033, &body); // key_share: X25519 only

    let mut hello = vec![0x03, 0x03];
    hello.extend_from_slice(&[0x5a; 32]); // random
    framed(&mut hello, 1, &[0x11; 32]); // legacy_session_id
    framed(&mut hello, 2, &[0x13, 0x01]); // TLS_AES_128_GCM_SHA256
    framed(&mut hello, 1, &[0]); // no compression
    framed(&mut hello, 2, &exts);
    let mut handshake = vec![1]; // client_hello
    framed(&mut handshake, 3, &hello);
    let mut record = vec![0x16, 0x03, 0x01];
    framed(&mut record, 2, &handshake);
    record
}

/// What the server answered: whether it was a HelloRetryRequest, and the
/// group its key_share extension names.
#[derive(Debug, PartialEq)]
struct Answer {
    retry: bool,
    group: u16,
}

fn read_answer(bytes: &[u8]) -> Answer {
    assert_eq!(
        bytes[0], 0x16,
        "the server answered with a record that is no handshake"
    );
    let record = &bytes[5..5 + usize::from(u16::from_be_bytes([bytes[3], bytes[4]]))];
    assert_eq!(
        record[0], 2,
        "the first handshake message is no ServerHello"
    );
    let hello = &record[4..];
    let retry = hello[2..34] == RETRY_RANDOM;
    let session = usize::from(hello[34]);
    let mut at = 35 + session + 2 + 1; // cipher suite, compression
    let end = at + 2 + usize::from(u16::from_be_bytes([hello[at], hello[at + 1]]));
    at += 2;
    while at < end {
        let kind = u16::from_be_bytes([hello[at], hello[at + 1]]);
        let len = usize::from(u16::from_be_bytes([hello[at + 2], hello[at + 3]]));
        if kind == 0x0033 {
            let group = u16::from_be_bytes([hello[at + 4], hello[at + 5]]);
            return Answer { retry, group };
        }
        at += 4 + len;
    }
    panic!("the ServerHello has no key_share extension");
}

/// Sends a ClientHello listing `groups` to a giong server and returns its
/// answer.
fn ask(groups: &[u16]) -> Answer {
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let certs =
        Certificates::from_pem(cert.pem().as_bytes(), key.serialize_pem().as_bytes()).unwrap();
    let acceptor = TlsAcceptor::with_certificates(&certs).unwrap();
    let hello = client_hello(groups);
    giong::block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        giong::spawn(async move {
            let tcp = listener.accept().await.unwrap();
            // The handshake cannot finish: the client stops after hello.
            let _ = acceptor.accept(tcp).await;
        });
        let tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(hello).await.0.unwrap();
        let mut answer = Vec::new();
        // A ServerHello or HelloRetryRequest is one record; read until it
        // is whole.
        while answer.len() < 5
            || answer.len() < 5 + usize::from(u16::from_be_bytes([answer[3], answer[4]]))
        {
            let (n, buf) = tcp.read(vec![0u8; 4096]).await;
            let n = n.unwrap();
            assert!(
                n > 0,
                "the server closed the connection after {answer:02x?}"
            );
            answer.extend_from_slice(&buf[..n]);
        }
        read_answer(&answer)
    })
}

#[test]
fn a_client_preferring_the_hybrid_with_only_an_x25519_share_is_asked_again() {
    // GIONG_TLS_KX=classical moves X25519 first on purpose; the test is
    // about the default.
    if std::env::var_os("GIONG_TLS_KX").is_some() {
        return;
    }
    assert_eq!(
        ask(&[X25519_MLKEM768, X25519, SECP256R1]),
        Answer {
            retry: true,
            group: X25519_MLKEM768
        },
        "a giong server took a classical share from a client that prefers the post-quantum group"
    );
}

#[test]
fn a_client_preferring_x25519_gets_x25519_at_once() {
    // The other side of the same rule: the client's order decides, so a
    // client that lists X25519 first is not sent a HelloRetryRequest it did
    // not need (and the first test does not pass by always asking again).
    assert_eq!(
        ask(&[X25519, X25519_MLKEM768]),
        Answer {
            retry: false,
            group: X25519
        }
    );
}
