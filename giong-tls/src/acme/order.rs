//! What an ACME client signs and reads: the account's key, the request for
//! a certificate, and the dates and names of the certificate that comes
//! back. *ring* does the cryptography; the DER is written and read here.

use std::io;
use std::net::IpAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::rand::SystemRandom;
use ring::signature::{
    EcdsaKeyPair, EcdsaSigningAlgorithm, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING,
    ECDSA_P384_SHA384_ASN1_SIGNING,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

use super::Reader;
use crate::self_signed::{
    bit_string, pem, sequence, tlv, EC_PUBLIC_KEY, GENERALIZED_TIME, INTEGER, OCTET_STRING,
    SEQUENCE, SET, SUBJECT_ALT_NAME, UTC_TIME,
};

/// `secp384r1` (1.3.132.0.34).
const SECP384R1: &[u8] = &[0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x22];
/// `ecdsa-with-SHA384` (1.2.840.10045.4.3.3).
const ECDSA_WITH_SHA384: &[u8] = &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
/// `extensionRequest` (1.2.840.113549.1.9.14).
const EXTENSION_REQUEST: &[u8] = &[
    0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x0e,
];
/// `id-ce-authorityKeyIdentifier` (2.5.29.35).
const AUTHORITY_KEY_IDENTIFIER: &[u8] = &[0x06, 0x03, 0x55, 0x1d, 0x23];

const URL_SAFE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn no_random(_: ring::error::Unspecified) -> io::Error {
    io::Error::other("the system gave no random bytes for a new key")
}

/// Base64url without padding (RFC 7515, 2).
pub fn base64url(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for group in data.chunks(3) {
        let n = (0..3).fold(0, |n, i| {
            n << 8 | u32::from(group.get(i).copied().unwrap_or(0))
        });
        for i in 0..=group.len() {
            out.push(char::from(URL_SAFE[(n >> (18 - 6 * i)) as usize & 63]));
        }
    }
    out
}

/// The bytes of a base64url text, with or without padding.
pub fn from_base64url(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=').as_bytes();
    if text.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    for group in text.chunks(4) {
        let mut n = 0;
        for i in 0..4 {
            let digit = match group.get(i) {
                Some(c) => URL_SAFE.iter().position(|a| a == c)?,
                None => 0,
            };
            n = n << 6 | digit;
        }
        out.extend_from_slice(&(n as u32).to_be_bytes()[1..group.len()]);
    }
    Some(out)
}

/// SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    crate::receipts::Sha256::digest(data)
}

/// HMAC-SHA-256 of `data`, for an external account's binding.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ring::hmac::sign(&key, data).as_ref().to_vec()
}

/// A new key of `algorithm`, as PKCS#8.
fn new_key(algorithm: &'static EcdsaSigningAlgorithm) -> io::Result<Vec<u8>> {
    let key = EcdsaKeyPair::generate_pkcs8(algorithm, &SystemRandom::new()).map_err(no_random)?;
    Ok(key.as_ref().to_vec())
}

fn key_pair(algorithm: &'static EcdsaSigningAlgorithm, pkcs8: &[u8]) -> io::Result<EcdsaKeyPair> {
    EcdsaKeyPair::from_pkcs8(algorithm, pkcs8, &SystemRandom::new())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// The key of an ACME account: ECDSA P-256, which every authority takes
/// (RFC 8555, 6.2).
pub struct AccountKey {
    pkcs8: Vec<u8>,
    pair: EcdsaKeyPair,
}

impl AccountKey {
    /// A new key.
    pub fn generate() -> io::Result<Self> {
        let pkcs8 = new_key(&ECDSA_P256_SHA256_FIXED_SIGNING)?;
        let pair = key_pair(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8)?;
        Ok(Self { pkcs8, pair })
    }

    /// The key [`to_pem`](Self::to_pem) wrote.
    pub fn from_pem(pem: &[u8]) -> io::Result<Self> {
        let key = PrivatePkcs8KeyDer::from_pem_slice(pem)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let pkcs8 = key.secret_pkcs8_der().to_vec();
        let pair = key_pair(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8)?;
        Ok(Self { pkcs8, pair })
    }

    /// The key as PKCS#8 in PEM.
    pub fn to_pem(&self) -> String {
        pem("PRIVATE KEY", &self.pkcs8)
    }

    /// The public key as a JSON Web Key, its members in the order and the
    /// form that [`thumbprint`](Self::thumbprint) is taken of (RFC 7638).
    pub fn jwk(&self) -> String {
        // An uncompressed point: 4, x, y.
        let point = self.pair.public_key().as_ref();
        let (x, y) = point[1..].split_at(32);
        format!(
            r#"{{"crv":"P-256","kty":"EC","x":"{}","y":"{}"}}"#,
            base64url(x),
            base64url(y)
        )
    }

    /// The SHA-256 of the public key, in base64url.
    pub fn thumbprint(&self) -> String {
        base64url(&sha256(self.jwk().as_bytes()))
    }

    /// The ES256 signature of `message`.
    pub fn sign(&self, message: &[u8]) -> io::Result<Vec<u8>> {
        let signature = self.pair.sign(&SystemRandom::new(), message);
        Ok(signature.map_err(no_random)?.as_ref().to_vec())
    }
}

/// A key and the request for its certificate.
pub struct Request {
    /// The new private key, PKCS#8 in PEM.
    pub key_pem: String,
    /// The certificate signing request (PKCS#10), in DER.
    pub csr: Vec<u8>,
}

/// A new ECDSA P-384 key and the request of a certificate for the DNS
/// names `names`, which are its subject alternative names; it has no
/// subject.
pub fn certificate_request(names: &[String]) -> io::Result<Request> {
    let pkcs8 = new_key(&ECDSA_P384_SHA384_ASN1_SIGNING)?;
    let pair = key_pair(&ECDSA_P384_SHA384_ASN1_SIGNING, &pkcs8)?;
    let alt_names: Vec<u8> = names.iter().flat_map(|n| tlv(0x82, n.as_bytes())).collect();
    let extensions = sequence(&[&sequence(&[
        SUBJECT_ALT_NAME,
        &tlv(OCTET_STRING, &tlv(SEQUENCE, &alt_names)),
    ])]);
    let request = sequence(&[
        &tlv(INTEGER, &[0]),
        &sequence(&[]),
        &sequence(&[
            &sequence(&[EC_PUBLIC_KEY, SECP384R1]),
            &bit_string(pair.public_key().as_ref()),
        ]),
        &tlv(
            0xa0,
            &sequence(&[EXTENSION_REQUEST, &tlv(SET, &extensions)]),
        ),
    ]);
    let signature = pair.sign(&SystemRandom::new(), &request);
    let signature = signature.map_err(no_random)?;
    Ok(Request {
        key_pem: pem("PRIVATE KEY", &pkcs8),
        csr: sequence(&[
            &request,
            &sequence(&[ECDSA_WITH_SHA384]),
            &bit_string(signature.as_ref()),
        ]),
    })
}

/// What renewing a certificate needs to know of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issued {
    /// The first moment it is valid.
    pub not_before: SystemTime,
    /// The last moment it is valid.
    pub not_after: SystemTime,
    /// Its DNS names, in lower case.
    pub names: Vec<String>,
    /// Its name in ACME Renewal Information (RFC 9773, 4.1), if it says
    /// which key signed it.
    pub renewal_id: Option<String>,
}

/// Reads the first certificate of a PEM chain. Checks no signature.
pub fn read_certificate(chain_pem: &[u8]) -> io::Result<Issued> {
    let leaf = CertificateDer::from_pem_slice(chain_pem)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    issued(&leaf).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the certificate is not a well-formed X.509 certificate",
        )
    })
}

impl<'a> Reader<'a> {
    /// The next DER value: its tag and its content.
    pub(crate) fn der(&mut self) -> Option<(u8, Reader<'a>)> {
        let [tag, len] = *self.take(2)? else {
            return None;
        };
        let len = match len {
            0..=0x7f => usize::from(len),
            0x81..=0x84 => {
                let bytes = self.take(usize::from(len & 0x7f))?;
                bytes.iter().fold(0, |n, b| n << 8 | usize::from(*b))
            }
            _ => return None,
        };
        Some((tag, Reader(self.take(len)?)))
    }

    /// The content of the next DER value, which has to have the tag `tag`.
    pub(crate) fn expect(&mut self, tag: u8) -> Option<Reader<'a>> {
        self.der().filter(|(t, _)| *t == tag).map(|(_, body)| body)
    }
}

fn issued(certificate: &[u8]) -> Option<Issued> {
    let mut body = Reader(certificate).expect(SEQUENCE)?.expect(SEQUENCE)?;
    let (mut tag, mut serial) = body.der()?;
    if tag == 0xa0 {
        (tag, serial) = body.der()?;
    }
    if tag != INTEGER {
        return None;
    }
    body.expect(SEQUENCE)?; // signature algorithm
    body.expect(SEQUENCE)?; // issuer
    let mut validity = body.expect(SEQUENCE)?;
    let (not_before, not_after) = (read_time(&mut validity)?, read_time(&mut validity)?);
    body.expect(SEQUENCE)?; // subject
    body.expect(SEQUENCE)?; // public key
    let (mut names, mut authority_key) = (Vec::new(), None);
    while !body.0.is_empty() {
        let (0xa3, mut extensions) = body.der()? else {
            continue; // unique identifiers
        };
        let mut extensions = extensions.expect(SEQUENCE)?;
        while !extensions.0.is_empty() {
            let mut extension = extensions.expect(SEQUENCE)?;
            let is = |id: &[u8]| extension.0.starts_with(id);
            let (alt_names, authority) = (is(SUBJECT_ALT_NAME), is(AUTHORITY_KEY_IDENTIFIER));
            if !alt_names && !authority {
                continue;
            }
            extension.der()?;
            let value = match extension.der()? {
                (0x01, _) => extension.expect(OCTET_STRING)?, // critical
                (OCTET_STRING, value) => value,
                _ => return None,
            };
            let mut value = Reader(value.0).expect(SEQUENCE)?;
            while !value.0.is_empty() {
                match value.der()? {
                    // dNSName
                    (0x82, name) if alt_names => {
                        names.push(std::str::from_utf8(name.0).ok()?.to_ascii_lowercase());
                    }
                    // keyIdentifier
                    (0x80, key) if authority => authority_key = Some(key.0),
                    _ => {}
                }
            }
        }
    }
    Some(Issued {
        not_before,
        not_after,
        names,
        renewal_id: authority_key.map(|k| format!("{}.{}", base64url(k), base64url(serial.0))),
    })
}

/// A `UTCTime` or `GeneralizedTime` as RFC 5280 has them written: to the
/// second, in UTC.
fn read_time(reader: &mut Reader<'_>) -> Option<SystemTime> {
    let (tag, text) = reader.der()?;
    let text = std::str::from_utf8(text.0).ok()?.strip_suffix('Z')?;
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (year, rest) = match (tag, text.len()) {
        (UTC_TIME, 12) => {
            let year = text[..2].parse::<i64>().ok()?;
            (if year < 50 { 2000 } else { 1900 } + year, &text[2..])
        }
        (GENERALIZED_TIME, 14) => (text[..4].parse().ok()?, &text[4..]),
        _ => return None,
    };
    let part = |i: usize| rest[2 * i..2 * i + 2].parse::<u8>().ok();
    utc(year, [part(0)?, part(1)?, part(2)?, part(3)?, part(4)?])
}

/// The time that is `[month, day, hour, minute, second]` of `year` in UTC;
/// 1970 for one before.
pub fn utc(year: i64, [month, day, hour, minute, second]: [u8; 5]) -> Option<SystemTime> {
    if !(0..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let [month, day, hour, minute, second] = [month, day, hour, minute, second].map(i64::from);
    // Howard Hinnant's `days_from_civil`.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second;
    UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(secs).unwrap_or(0)))
}

/// Reads any bytes as a certificate: never panics.
#[cfg(any(test, fuzzing))]
pub fn check_certificate(data: &[u8]) {
    if let Some(issued) = issued(data) {
        if let Some(id) = issued.renewal_id {
            let (key, serial) = id.split_once('.').unwrap();
            assert!(from_base64url(key).is_some() && from_base64url(serial).is_some());
        }
    }
}

/// `name` in lower case if it is a DNS name a certificate can be ordered
/// for: letters, digits and hyphens in at least two labels. A name in
/// another script goes in its `xn--` form.
pub fn dns_name(name: &str) -> Option<String> {
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    let fits = name.len() <= 253 && name.contains('.') && name.split('.').all(label);
    (fits && name.parse::<IpAddr>().is_err()).then(|| name.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_both_ways() {
        // RFC 4648, 10, without the padding, and the two letters of its own.
        for (plain, coded) in [
            (&b""[..], ""),
            (b"f", "Zg"),
            (b"fo", "Zm8"),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg"),
            (b"\xfb\xff\xfe", "-__-"),
        ] {
            assert_eq!(base64url(plain), coded);
            assert_eq!(from_base64url(coded).unwrap(), plain);
        }
        assert_eq!(from_base64url("Zm8=").unwrap(), b"fo");
        for bad in ["Z", "Zm9vY", "Zm+v", "Zm/v", "Zm 9"] {
            assert_eq!(from_base64url(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_account_key_is_kept_and_signs() {
        let key = AccountKey::generate().unwrap();
        let again = AccountKey::from_pem(key.to_pem().as_bytes()).unwrap();
        assert_eq!(key.jwk(), again.jwk());
        let public = key.pair.public_key().as_ref();
        ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, public)
            .verify(b"message", &again.sign(b"message").unwrap())
            .unwrap();
        assert!(AccountKey::from_pem(b"nonsense").is_err());
    }

    /// The request holds the key and the names, signed by the key; the
    /// names and the dates come back out of a certificate rcgen makes for
    /// the same key. (CI's run against Pebble has an authority read the
    /// request.)
    #[test]
    fn a_request_becomes_a_certificate_for_its_names() {
        let names = ["example.com".to_owned(), "www.example.com".to_owned()];
        let request = certificate_request(&names).unwrap();
        let key = rcgen::KeyPair::from_pem(&request.key_pem).unwrap();
        let mut whole = Reader(&request.csr).expect(SEQUENCE).unwrap();
        let signed = tlv(SEQUENCE, whole.expect(SEQUENCE).unwrap().0);
        whole.expect(SEQUENCE).unwrap();
        let signature = &whole.expect(0x03).unwrap().0[1..];
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P384_SHA384_ASN1,
            key.public_key_raw(),
        )
        .verify(&signed, signature)
        .unwrap();
        let has = |part: &[u8]| signed.windows(part.len()).any(|w| w == part);
        assert!(has(key.public_key_raw()));
        assert!(names.iter().all(|n| has(&tlv(0x82, n.as_bytes()))));

        let mut params = rcgen::CertificateParams::new(names.to_vec()).unwrap();
        params.not_before = rcgen::date_time_ymd(2024, 2, 29);
        params.not_after = rcgen::date_time_ymd(2051, 1, 1);
        params.serial_number = Some(rcgen::SerialNumber::from_slice(&[0x87, 0x65, 0x43]));
        params.use_authority_key_identifier_extension = true;
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca = rcgen::CertificateParams::new(Vec::new()).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca.key_identifier_method = rcgen::KeyIdMethod::PreSpecified(
            from_base64url("aYhba4dGQEHhs3uEe6CuLN4ByNQ").unwrap(),
        );
        let ca = ca.self_signed(&ca_key).unwrap();
        let certificate = params.signed_by(&key, &ca, &ca_key).unwrap();
        let issued = read_certificate(certificate.pem().as_bytes()).unwrap();
        assert_eq!(issued.names, names);
        let secs = |t: SystemTime| t.duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs(issued.not_before), 1_709_164_800);
        assert_eq!(secs(issued.not_after), 2_556_144_000);
        // The example of RFC 9773, 4.1.
        assert_eq!(
            issued.renewal_id.unwrap(),
            "aYhba4dGQEHhs3uEe6CuLN4ByNQ.AIdlQw"
        );
        // The key fits the certificate, and the acceptor takes both.
        crate::Certificates::from_pem(certificate.pem().as_bytes(), request.key_pem.as_bytes())
            .unwrap();
        // Cut anywhere, or with a byte changed: an error at most.
        let der = certificate.der();
        for at in 0..der.len() {
            check_certificate(&der[..at]);
            for flip in [1, 0x80, 0xff] {
                let mut bad = der.to_vec();
                bad[at] ^= flip;
                check_certificate(&bad);
            }
        }
    }

    #[test]
    fn dns_names_only() {
        assert_eq!(dns_name("Example.COM").as_deref(), Some("example.com"));
        assert!(dns_name("a-b.xn--giong-xyz.example").is_some());
        for bad in [
            "",
            "localhost",
            "*.example.com",
            "example.com.",
            ".example.com",
            "a..b",
            "-a.com",
            "a-.com",
            "a_b.com",
            "gióng.vn",
            "192.0.2.1",
            "example.com:443",
            "https://example.com",
        ] {
            assert_eq!(dns_name(bad), None, "{bad}");
        }
        assert_eq!(dns_name(&format!("{}.com", "a".repeat(64))), None);
    }
}
