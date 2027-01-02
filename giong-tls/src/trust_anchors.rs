//! Merkle Tree Certificates (draft-ietf-plants-merkle-tree-certs-09) among a
//! server's certificates, and the clients that can take one: those that name
//! its authority in the `trust_anchors` extension of their ClientHello
//! (draft-ietf-tls-trust-anchor-ids-08).
//!
//! The list of signature algorithms does not tell them apart: OpenSSL, Go and
//! Node offer ML-DSA and refuse these certificates.
//!
//! rustls knows neither. What is read here comes from the client (the
//! extension) and from the server's own files (the certificate, and the
//! `CERTIFICATE PROPERTIES` an authority may put before it).

use std::io;

use crate::acme::order::from_base64url;
use crate::acme::{client_hello, extensions, Message, Reader};
use crate::bad_certificate_data;
use crate::self_signed::{BIT_STRING, INTEGER, SEQUENCE, SET};

/// `id-alg-mtcProof` (1.3.6.1.5.5.7.6.67): the signature algorithm of a
/// Merkle Tree Certificate.
const MTC_PROOF: &[u8] = &[0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x06, 0x43];
/// `id-rdna-trustAnchorID` (1.3.6.1.5.5.7.25.3): the one attribute of the
/// issuer's name.
const TRUST_ANCHOR_ID: &[u8] = &[0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x19, 0x03];
/// A relative object identifier: a trust anchor ID in DER.
const RELATIVE_OID: u8 = 0x0d;

const SUPPORTED_VERSIONS: [u8; 2] = [0, 43];
/// The extension `trust_anchors`, 51764.
const TRUST_ANCHORS: [u8; 2] = [0xca, 0x34];

/// A component without an upper bound, in a pattern.
const UNBOUNDED: &[u8] = &[0x80];

/// What a client may name to be sent a Merkle Tree Certificate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Anchors {
    /// The trust anchor ID, its components in base 128. Empty for a
    /// certificate no client is sent by its anchor.
    id: Vec<u8>,
    /// Patterns: every ID that one contains will do as well.
    groups: Vec<Vec<u8>>,
}

impl Anchors {
    /// Those of the certificate `der`, whose file is `pem`; `None` for an
    /// ordinary certificate.
    pub(crate) fn of(der: &[u8], pem: &[u8]) -> io::Result<Option<Self>> {
        let stated = properties(pem)?;
        let Some(own) = merkle_tree(der) else {
            return Ok(None);
        };
        if own.id.is_empty() {
            return Ok(Some(own));
        }
        let stated = stated.unwrap_or_default();
        Ok(Some(Self {
            id: stated.id.unwrap_or(own.id),
            groups: stated.groups.unwrap_or(own.groups),
        }))
    }

    /// `true` if the client that asked for `requested` can check the
    /// certificate.
    pub(crate) fn named_in(&self, requested: &Requested) -> bool {
        let mut ids = Reader(&requested.0);
        while let Some(id) = ids.field(1) {
            if id.0 == self.id || self.groups.iter().any(|group| contains(group, id.0)) {
                return true;
            }
        }
        false
    }
}

/// The trust anchor IDs a client named: a list, each after its length. Every
/// one is whole and not empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Requested(Vec<u8>);

/// What the client named in the ClientHello that `received` holds. `None` if
/// it is not whole, names none, or does not offer TLS 1.3, the only version
/// these certificates are for.
pub(crate) fn requested(received: &[u8]) -> Option<Requested> {
    let Message::Hello(hello) = client_hello(received) else {
        return None;
    };
    let mut extensions = extensions(&hello)?;
    let (mut tls13, mut named) = (false, None);
    while !extensions.0.is_empty() {
        let kind = extensions.take(2)?;
        let mut body = extensions.field(2)?;
        if kind == SUPPORTED_VERSIONS {
            tls13 = body.field(1)?.0.chunks_exact(2).any(|v| v == [3, 4]);
        } else if kind == TRUST_ANCHORS {
            let list = body.field(2)?;
            if !body.0.is_empty() {
                return None;
            }
            named = Some(list.0);
        }
    }
    let named = named.filter(|list| tls13 && !list.is_empty())?;
    let mut ids = Reader(named);
    while !ids.0.is_empty() {
        if ids.field(1)?.0.is_empty() {
            return None;
        }
    }
    Some(Requested(named.to_vec()))
}

/// What a Merkle Tree Certificate says of its anchors itself; `None` for any
/// other certificate.
fn merkle_tree(der: &[u8]) -> Option<Anchors> {
    let mut certificate = Reader(der).expect(SEQUENCE)?;
    let mut body = certificate.expect(SEQUENCE)?;
    if certificate.expect(SEQUENCE)?.0 != MTC_PROOF {
        return None;
    }
    // A landmark certificate has no signatures, and only clients that know
    // the landmark can check it: the answer that goes with it in the
    // handshake is not one rustls can send.
    let authority = match cosigned(certificate) {
        Some(true) => authority(&mut body),
        _ => None,
    };
    Some(match authority {
        Some(id) => Anchors {
            groups: vec![landmarks_of(id)],
            id: id.to_vec(),
        },
        None => Anchors::default(),
    })
}

/// Whether the proof at the end of a certificate carries signatures.
fn cosigned(mut rest: Reader<'_>) -> Option<bool> {
    let mut proof = rest.expect(BIT_STRING)?;
    proof.take(1)?; // unused bits
    proof.field(2)?; // extensions
    proof.take(6 + 6)?; // the subtree's start and end
    proof.field(2)?; // inclusion proof
    Some(!proof.field(3)?.0.is_empty())
}

/// The ID that is the name of the certificate's issuer.
fn authority<'a>(body: &mut Reader<'a>) -> Option<&'a [u8]> {
    body.expect(0xa0)?; // version
    body.expect(INTEGER)?; // serial number
    body.expect(SEQUENCE)?; // signature algorithm
    let mut name = body.expect(SEQUENCE)?.expect(SET)?.expect(SEQUENCE)?;
    if name.take(TRUST_ANCHOR_ID.len())? != TRUST_ANCHOR_ID {
        return None;
    }
    let id = name.expect(RELATIVE_OID)?.0;
    let mut rest = id;
    while !rest.is_empty() {
        component(&mut rest)?;
    }
    (1..=32).contains(&id.len()).then_some(id)
}

/// The pattern `id.2.{0-}.{0-}`: a client that names a landmark of the
/// authority `id`, of any log, trusts that authority.
fn landmarks_of(id: &[u8]) -> Vec<u8> {
    let mut pattern = Vec::with_capacity(2 * id.len() + 6);
    let mut rest = id;
    while let Some(part) = component(&mut rest) {
        pattern.extend_from_slice(part);
        pattern.extend_from_slice(part);
    }
    pattern.extend_from_slice(&[2, 2, 0, UNBOUNDED[0], 0, UNBOUNDED[0]]);
    pattern
}

/// Takes one component of an ID off `rest`: a number in base 128, in its
/// shortest form, of any size.
fn component<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = rest.iter().position(|b| b & 0x80 == 0)? + 1;
    let (part, after) = rest.split_at(len);
    *rest = after;
    (part[0] != 0x80).then_some(part)
}

/// The bounds of the next component in a pattern: the least number, and the
/// greatest or [`UNBOUNDED`].
fn bounds<'a>(rest: &mut &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
    let least = component(rest)?;
    if let Some(after) = rest.strip_prefix(UNBOUNDED) {
        *rest = after;
        return Some((least, UNBOUNDED));
    }
    Some((least, component(rest)?))
}

/// `true` if `pattern` contains `id`: as many components, each within its
/// bounds.
fn contains(mut pattern: &[u8], mut id: &[u8]) -> bool {
    // Numbers in their shortest form: the longer is the greater.
    let order = |n: &[u8], m: &[u8]| (n.len(), n).cmp(&(m.len(), m));
    while !pattern.is_empty() {
        let (Some((least, greatest)), Some(n)) = (bounds(&mut pattern), component(&mut id)) else {
            return false;
        };
        if order(n, least).is_lt() || (greatest != UNBOUNDED && order(n, greatest).is_gt()) {
            return false;
        }
    }
    id.is_empty()
}

/// What an authority says of a certificate beside it.
#[derive(Debug, Default, PartialEq, Eq)]
struct Properties {
    id: Option<Vec<u8>>,
    groups: Option<Vec<Vec<u8>>>,
}

/// The `CERTIFICATE PROPERTIES` in a PEM file, if it has them.
fn properties(pem: &[u8]) -> io::Result<Option<Properties>> {
    const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE PROPERTIES-----";
    const END: &[u8] = b"-----END CERTIFICATE PROPERTIES-----";
    let find = |text: &[u8], mark: &[u8]| text.windows(mark.len()).position(|w| w == mark);
    let Some(at) = find(pem, BEGIN) else {
        return Ok(None);
    };
    let text = &pem[at + BEGIN.len()..];
    find(text, END)
        .and_then(|end| from_base64(&text[..end]))
        .and_then(|list| read_properties(&list))
        .map(Some)
        .ok_or_else(|| {
            bad_certificate_data("the CERTIFICATE PROPERTIES in the PEM data are broken")
        })
}

/// The bytes of base64 text with line ends in it.
fn from_base64(text: &[u8]) -> Option<Vec<u8>> {
    let text = text.iter().filter(|c| !c.is_ascii_whitespace());
    let text: Option<String> = text
        .map(|c| match c {
            b'+' => Some('-'),
            b'/' => Some('_'),
            b'-' | b'_' => None,
            c => Some(char::from(*c)),
        })
        .collect();
    from_base64url(&text?)
}

/// Reads a `CertificatePropertyList`.
fn read_properties(list: &[u8]) -> Option<Properties> {
    let mut all = Reader(list);
    let mut list = all.field(2)?;
    if !all.0.is_empty() {
        return None;
    }
    let (mut found, mut last) = (Properties::default(), None);
    while !list.0.is_empty() {
        let kind = list.take(2)?;
        let mut data = list.field(2)?;
        // In order, each kind once.
        if last.is_some_and(|last| last >= kind) {
            return None;
        }
        last = Some(kind);
        match kind {
            [0, 0] => {
                let mut rest = data.0;
                while !rest.is_empty() {
                    component(&mut rest)?;
                }
                if !(1..=32).contains(&data.0.len()) {
                    return None;
                }
                found.id = Some(data.0.to_vec());
            }
            [0, 1] => {
                let mut patterns = data.field(2)?;
                if patterns.0.is_empty() || !data.0.is_empty() {
                    return None;
                }
                let mut groups = Vec::new();
                while !patterns.0.is_empty() {
                    let pattern = patterns.field(1)?.0;
                    let mut rest = pattern;
                    while !rest.is_empty() {
                        bounds(&mut rest)?;
                    }
                    groups.push(pattern.to_vec());
                }
                found.groups = Some(groups);
            }
            _ => {}
        }
    }
    Some(found)
}

/// Reads `data` as each thing this module reads: never panics, and a pattern
/// contains an ID exactly if the numbers say so.
#[cfg(any(test, fuzzing))]
pub fn check_trust_anchors(data: &[u8]) {
    let requested = requested(data).unwrap_or_else(|| Requested(data.to_vec()));
    let pem = data;
    for der in [data, &data[data.len() / 2..]] {
        if let Ok(Some(anchors)) = Anchors::of(der, pem) {
            anchors.named_in(&requested);
        }
    }
    if let Some(Properties {
        groups: Some(groups),
        ..
    }) = read_properties(data)
    {
        assert!(!groups.is_empty());
    }
    let Some((&at, rest)) = data.split_first() else {
        return;
    };
    let (pattern, id) = rest.split_at(usize::from(at).min(rest.len()));
    let number = |part: &[u8]| {
        let digits = part.iter().map(|b| u128::from(b & 0x7f));
        (part.len() <= 18).then(|| digits.fold(0, |n, digit| n << 7 | digit))
    };
    let (mut left, mut limits) = (pattern, Vec::new());
    while !left.is_empty() {
        let Some((least, greatest)) = bounds(&mut left) else {
            return assert!(!contains(pattern, id));
        };
        let greatest = match greatest {
            UNBOUNDED => Some(u128::MAX),
            n => number(n),
        };
        let (Some(least), Some(greatest)) = (number(least), greatest) else {
            return;
        };
        limits.push(least..=greatest);
    }
    let (mut left, mut numbers) = (id, Vec::new());
    while !left.is_empty() {
        let Some(part) = component(&mut left) else {
            return assert!(!contains(pattern, id));
        };
        let Some(n) = number(part) else {
            return;
        };
        numbers.push(n);
    }
    let within =
        limits.len() == numbers.len() && limits.iter().zip(&numbers).all(|(l, n)| l.contains(n));
    assert_eq!(contains(pattern, id), within, "{limits:?} {numbers:?}");
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::self_signed::{bit_string, sequence, tlv, OCTET_STRING, SUBJECT_ALT_NAME, UTC_TIME};

    /// `text`, such as `32473.1`, in base 128.
    pub(crate) fn id(text: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for part in text.split('.') {
            let n: u64 = part.parse().unwrap();
            let digits = (1..10).find(|d| n >> (7 * d) == 0).unwrap();
            for d in (0..digits).rev() {
                out.push((n >> (7 * d)) as u8 & 0x7f | if d > 0 { 0x80 } else { 0 });
            }
        }
        out
    }

    fn field(width: usize, body: &[u8]) -> Vec<u8> {
        let mut out = body.len().to_be_bytes()[8 - width..].to_vec();
        out.extend_from_slice(body);
        out
    }

    /// A certificate of the authority `issuer` for `name`, in the form of the
    /// draft's section 6.2. Its hashes and signatures are zeros.
    pub(crate) fn certificate(issuer: &str, name: &str, spki: &[u8], signatures: usize) -> Vec<u8> {
        let issuer = id(issuer);
        let attribute = sequence(&[TRUST_ANCHOR_ID, &tlv(RELATIVE_OID, &issuer)]);
        let time = |text: &[u8]| tlv(UTC_TIME, text);
        let names = tlv(OCTET_STRING, &sequence(&[&tlv(0x82, name.as_bytes())]));
        let critical = [1, 1, 0xff];
        let extensions = sequence(&[&sequence(&[SUBJECT_ALT_NAME, &critical, &names])]);
        let body = sequence(&[
            &tlv(0xa0, &tlv(INTEGER, &[2])),
            &tlv(INTEGER, &[1, 0, 0, 0, 0, 0, 2]),
            &sequence(&[MTC_PROOF]),
            &sequence(&[&tlv(SET, &attribute)]),
            &sequence(&[&time(b"260101000000Z"), &time(b"490101000000Z")]),
            &sequence(&[]),
            spki,
            &tlv(0xa3, &extensions),
        ]);
        let signature = [field(1, &issuer), field(2, &[0; 2420])].concat();
        let proof = [
            vec![0; 2],
            vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4],
            field(2, &[0; 64]),
            field(3, &signature.repeat(signatures)),
        ];
        sequence(&[&body, &sequence(&[MTC_PROOF]), &bit_string(&proof.concat())])
    }

    /// `hello`, a ClientHello in one record, with one more extension that
    /// names `ids`.
    pub(crate) fn naming(hello: &[u8], ids: &[&str]) -> Vec<u8> {
        let list: Vec<u8> = ids.iter().flat_map(|i| field(1, &id(i))).collect();
        let more = [TRUST_ANCHORS.to_vec(), field(2, &field(2, &list))].concat();
        let mut message = hello[9..].to_vec();
        let session = 35 + usize::from(message[34]);
        let at = |m: &[u8], i: usize| usize::from(u16::from_be_bytes([m[i], m[i + 1]]));
        let suites = session + 2 + at(&message, session);
        let start = suites + 1 + usize::from(message[suites]);
        let len = (at(&message, start) + more.len()) as u16;
        message[start..start + 2].copy_from_slice(&len.to_be_bytes());
        // First, since a pre-shared key has to come last.
        message.splice(start + 2..start + 2, more);
        let message = [vec![1], field(3, &message)].concat();
        [vec![22, 3, 1], field(2, &message)].concat()
    }

    fn named(anchors: &Anchors, ids: &[&str]) -> bool {
        let list = ids.iter().flat_map(|i| field(1, &id(i))).collect();
        anchors.named_in(&Requested(list))
    }

    /// The examples of draft-ietf-tls-trust-anchor-ids-08.
    #[test]
    fn a_pattern_contains_what_the_draft_says() {
        let pattern = b"\x81\xfd\x59\x81\xfd\x59\x7b\x83\x48\x86\x15\x80";
        for (text, within) in [
            ("32473.123.789", true),
            ("32473.300.900", true),
            ("32473.456.99999", true),
            ("32473.456.9999999999999", true),
            ("32473.123", false),
            ("32473.123.789.0", false),
            ("32474.123.789", false),
            ("32473.500.789", false),
            ("32473.122.789", false),
            ("32473.123.788", false),
        ] {
            assert_eq!(contains(pattern, &id(text)), within, "{text}");
        }
        // Numbers of any size: this one has 300 bits.
        let mut huge = id("32473.123");
        huge.extend([0xff; 42]);
        huge.push(0x7f);
        assert!(contains(pattern, &huge));
        assert!(!contains(&pattern[..11], &huge), "a pattern cut short");
    }

    #[test]
    fn a_standalone_certificate_is_named_by_its_authority_or_a_landmark() {
        let key = sequence(&[]);
        let der = certificate("44947.3.1", "localhost", &key, 2);
        let anchors = Anchors::of(&der, b"").unwrap().unwrap();
        assert!(named(&anchors, &["44947.3.1"]));
        assert!(named(&anchors, &["44947.2.1", "44947.3.1.2.1.700"]));
        for other in ["44947.3", "44947.3.1.1", "44947.3.2", "44947.3.1.1.1.700"] {
            assert!(!named(&anchors, &[other]), "{other}");
        }
        // A landmark certificate needs an answer rustls cannot send.
        let der = certificate("44947.3.1", "localhost", &key, 0);
        let anchors = Anchors::of(&der, b"").unwrap().unwrap();
        assert!(!named(&anchors, &["44947.3.1", "44947.3.1.2.1.700"]));
        // An ordinary certificate.
        let plain = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        assert_eq!(Anchors::of(plain.cert.der(), b"").unwrap(), None);
    }

    #[test]
    fn anchors_are_read_from_a_whole_hello_that_offers_tls_1_3() {
        // version, random, no session, one suite, no compression; then the
        // extensions: supported_versions alone, so far.
        let hello = |version: u8| {
            let versions = [vec![0, 43], field(2, &field(1, &[3, version]))].concat();
            let suites = [field(1, &[]), field(2, &[0x13, 1]), field(1, &[0])].concat();
            let body = [vec![3; 34], suites, field(2, &versions)].concat();
            let message = [vec![1], field(3, &body)].concat();
            [vec![22, 3, 1], field(2, &message)].concat()
        };
        let good = naming(&hello(4), &["44947.3.1"]);
        let list = Requested(field(1, &id("44947.3.1")));
        assert_eq!(requested(&good), Some(list.clone()));
        assert_eq!(requested(&good[..good.len() - 1]), None);
        // The same message, a few bytes a record.
        let records = good[5..].chunks(7).flat_map(|part| {
            let header = [22, 3, 1];
            [header.to_vec(), field(2, part)].concat()
        });
        assert_eq!(requested(&records.collect::<Vec<_>>()), Some(list));
        assert_eq!(requested(&naming(&hello(3), &["44947.3.1"])), None);
        assert_eq!(requested(&naming(&hello(4), &[])), None);
        assert_eq!(requested(&hello(4)), None);
    }

    /// The draft's example: 32473.1, 2187.2.{100-200} and
    /// 32473.3.{42-}.{100-200}.
    const EXAMPLE: &str = "ACYAAAAEgf1ZAQABABoAGAmRC5ELAgJkgUgNgf1Zgf1ZAwMqgGSBSA==";

    fn block(body: &str) -> String {
        let (begin, end) = ("-----BEGIN", "-----END");
        format!("{begin} CERTIFICATE PROPERTIES-----\n{body}\n{end} CERTIFICATE PROPERTIES-----\n")
    }

    #[test]
    fn properties_say_what_a_certificate_is_named_by() {
        let der = certificate("44947.3.1", "localhost", &sequence(&[]), 1);
        let (head, tail) = EXAMPLE.split_at(20);
        let pem = block(&format!("{head}\r\n{tail}"));
        let anchors = Anchors::of(&der, pem.as_bytes()).unwrap().unwrap();
        for id in ["32473.1", "2187.2.150", "32473.3.42.100"] {
            assert!(named(&anchors, &[id]), "{id}");
        }
        for id in ["44947.3.1", "2187.2.99", "32473.3.41.100"] {
            assert!(!named(&anchors, &[id]), "{id}");
        }
        // An empty list says nothing.
        let anchors = Anchors::of(&der, block("AAA=").as_bytes())
            .unwrap()
            .unwrap();
        assert!(named(&anchors, &["44947.3.1"]));
    }

    #[test]
    fn broken_properties_are_refused() {
        let broken = [
            "AAE=",             // longer than it is
            "AAYAAQACAAA=",     // no pattern
            "AAQAAAAA",         // an empty ID
            "AAoAAAABAQAAAAEB", // one kind twice
            "AAUAAAABgQ==",     // an ID cut short
            "A-A=",
            "!",
        ];
        for body in broken {
            let error = properties(block(body).as_bytes()).unwrap_err();
            let code = giong::error::code(&error);
            assert_eq!(code, Some(giong::error::Code::BadCertificateData), "{body}");
        }
        assert!(properties(b"-----BEGIN CERTIFICATE PROPERTIES-----\nAAA=").is_err());
        // A kind from a later draft is passed over.
        let later = properties(block("AAUAZAABBw==").as_bytes()).unwrap();
        assert_eq!(later, Some(Properties::default()));
    }

    #[test]
    fn any_bytes_are_read_without_a_panic() {
        let der = certificate("44947.3.1", "localhost", &sequence(&[]), 1);
        let example = crate::trust_anchors::from_base64(EXAMPLE.as_bytes()).unwrap();
        for good in [&der[..], &example, block(EXAMPLE).as_bytes()] {
            for at in 0..good.len().min(400) {
                check_trust_anchors(&good[..at]);
                for flip in [1, 0x80, 0xff] {
                    let mut bad = good.to_vec();
                    bad[at] ^= flip;
                    check_trust_anchors(&bad);
                }
            }
        }
        // Patterns and IDs of few numbers, every shape of them.
        let mut random = 1u32;
        for _ in 0..20_000 {
            let mut data = Vec::new();
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            for i in 0..random >> 28 {
                let byte = random.rotate_left(i * 5) as u8;
                data.push([byte & 3, byte & 0x83, 0x80, byte][byte as usize >> 6]);
            }
            check_trust_anchors(&data);
        }
    }
}
