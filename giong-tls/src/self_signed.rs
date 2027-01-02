//! A self-signed certificate, for a server whose clients do not check
//! who it is and still want TLS: giong-gateway's endpoint picker, which
//! the proxies of a cluster reach over TLS with verification off, as they
//! do the Gateway API Inference Extension's own.
//!
//! The key is ECDSA P-256, made and used by *ring*; the certificate is
//! X.509 version 3 with the names as its subject alternative names, signed
//! with SHA-256. Reached through the hidden `sibling` module only.

use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};

use crate::receipts::base64;

const BOOLEAN: u8 = 0x01;
pub(crate) const SEQUENCE: u8 = 0x30;
pub(crate) const SET: u8 = 0x31;
pub(crate) const INTEGER: u8 = 0x02;
pub(crate) const BIT_STRING: u8 = 0x03;
pub(crate) const OCTET_STRING: u8 = 0x04;
const UTF8_STRING: u8 = 0x0c;
pub(crate) const UTC_TIME: u8 = 0x17;
pub(crate) const GENERALIZED_TIME: u8 = 0x18;

/// `ecdsa-with-SHA256` (1.2.840.10045.4.3.2), as an object identifier.
const ECDSA_WITH_SHA256: &[u8] = &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
/// `id-ecPublicKey` (1.2.840.10045.2.1).
pub(crate) const EC_PUBLIC_KEY: &[u8] = &[0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
/// `prime256v1` (1.2.840.10045.3.1.7).
const PRIME256V1: &[u8] = &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
/// `id-at-commonName` (2.5.4.3).
const COMMON_NAME: &[u8] = &[0x06, 0x03, 0x55, 0x04, 0x03];
/// `id-ce-subjectAltName` (2.5.29.17).
pub(crate) const SUBJECT_ALT_NAME: &[u8] = &[0x06, 0x03, 0x55, 0x1d, 0x11];

/// `id-pe-acmeIdentifier` (1.3.6.1.5.5.7.1.31, RFC 8737).
const ACME_IDENTIFIER: &[u8] = &[0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x01, 0x1f];

/// One DER value: the tag, the length in its shortest form, the content.
pub(crate) fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 6);
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = len.to_be_bytes();
        let skip = bytes.iter().take_while(|b| **b == 0).count();
        out.push(0x80 | (bytes.len() - skip) as u8);
        out.extend_from_slice(&bytes[skip..]);
    }
    out.extend_from_slice(content);
    out
}

pub(crate) fn sequence(parts: &[&[u8]]) -> Vec<u8> {
    tlv(SEQUENCE, &parts.concat())
}

/// A bit string of whole bytes.
pub(crate) fn bit_string(bytes: &[u8]) -> Vec<u8> {
    let mut content = Vec::with_capacity(bytes.len() + 1);
    content.push(0);
    content.extend_from_slice(bytes);
    tlv(BIT_STRING, &content)
}

/// The civil date of a day counted from 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// A time as X.509 writes it: `UTCTime` up to 2049, `GeneralizedTime`
/// from 2050.
fn time(at: SystemTime) -> Vec<u8> {
    let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let (year, month, day) = civil(secs.div_euclid(86_400));
    let of_day = secs.rem_euclid(86_400);
    let rest = format!(
        "{month:02}{day:02}{:02}{:02}{:02}Z",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60
    );
    if (1950..2050).contains(&year) {
        tlv(UTC_TIME, format!("{:02}{rest}", year % 100).as_bytes())
    } else {
        tlv(GENERALIZED_TIME, format!("{year:04}{rest}").as_bytes())
    }
}

pub(crate) fn pem(label: &str, der: &[u8]) -> String {
    let text = base64(der);
    let mut pem = format!("-----BEGIN {label}-----\n");
    for line in text.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap_or_default());
        pem.push('\n');
    }
    pem.push_str(&format!("-----END {label}-----\n"));
    pem
}

fn failed(what: &str) -> io::Error {
    io::Error::other(format!(
        "a self-signed certificate could not be made: {what}"
    ))
}

/// A new ECDSA P-256 key and a certificate for it, signed by itself:
/// `(certificate, key)`, both PEM, the key as PKCS#8. The certificate's
/// subject is `names[0]`, its subject alternative names are `names` (DNS
/// names), and it is valid from an hour before `now` for `valid_for`.
///
/// # Errors
///
/// When `names` is empty or has a name that is not ASCII without spaces,
/// or the system gives no random bytes.
pub fn self_signed(
    names: &[&str],
    now: SystemTime,
    valid_for: Duration,
) -> io::Result<(String, String)> {
    signed(names, now, valid_for, &[])
}

/// The certificate that answers an ACME server's TLS-ALPN-01 check of
/// `name`: as [`self_signed`], with `digest` (the SHA-256 of the key
/// authorization) in the critical extension RFC 8737 gives it.
pub(crate) fn acme_challenge(
    name: &str,
    digest: &[u8; 32],
    now: SystemTime,
    valid_for: Duration,
) -> io::Result<(String, String)> {
    let extension = sequence(&[
        ACME_IDENTIFIER,
        &tlv(BOOLEAN, &[0xff]),
        &tlv(OCTET_STRING, &tlv(OCTET_STRING, digest)),
    ]);
    signed(&[name], now, valid_for, &extension)
}

/// [`self_signed`] with `extra` extensions, already in DER.
fn signed(
    names: &[&str],
    now: SystemTime,
    valid_for: Duration,
    extra: &[u8],
) -> io::Result<(String, String)> {
    let Some(subject) = names.first() else {
        return Err(failed("no name was given"));
    };
    if names
        .iter()
        .any(|n| n.is_empty() || n.len() > 253 || !n.bytes().all(|b| b.is_ascii_graphic()))
    {
        return Err(failed("a name is not a DNS name"));
    }
    let rng = SystemRandom::new();
    let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .map_err(|_| failed("no key could be generated"))?;
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key.as_ref(), &rng)
        .map_err(|_| failed("the new key could not be read"))?;

    // A positive serial number of 16 bytes.
    let mut serial = [0u8; 16];
    rng.fill(&mut serial)
        .map_err(|_| failed("the system gave no random bytes"))?;
    serial[0] = serial[0] & 0x7f | 0x40;

    let algorithm = sequence(&[ECDSA_WITH_SHA256]);
    let name = sequence(&[&tlv(
        SET,
        &sequence(&[COMMON_NAME, &tlv(UTF8_STRING, subject.as_bytes())]),
    )]);
    let validity = sequence(&[
        &time(now - Duration::from_secs(3600)),
        &time(now + valid_for),
    ]);
    let public_key = sequence(&[
        &sequence(&[EC_PUBLIC_KEY, PRIME256V1]),
        &bit_string(pair.public_key().as_ref()),
    ]);
    // GeneralNames: each a dNSName, context tag 2.
    let alt_names: Vec<u8> = names.iter().flat_map(|n| tlv(0x82, n.as_bytes())).collect();
    let extensions = tlv(
        0xa3,
        &sequence(&[
            &sequence(&[
                SUBJECT_ALT_NAME,
                &tlv(OCTET_STRING, &tlv(SEQUENCE, &alt_names)),
            ]),
            extra,
        ]),
    );
    let to_be_signed = sequence(&[
        // Version 3.
        &tlv(0xa0, &tlv(INTEGER, &[2])),
        &tlv(INTEGER, &serial),
        &algorithm,
        &name,
        &validity,
        &name,
        &public_key,
        &extensions,
    ]);
    let signature = pair
        .sign(&rng, &to_be_signed)
        .map_err(|_| failed("the certificate could not be signed"))?;
    let certificate = sequence(&[&to_be_signed, &algorithm, &bit_string(signature.as_ref())]);
    Ok((
        pem("CERTIFICATE", &certificate),
        pem("PRIVATE KEY", key.as_ref()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_and_times_are_der() {
        assert_eq!(tlv(0x04, &[7; 3]), [0x04, 3, 7, 7, 7]);
        assert_eq!(tlv(0x04, &[0; 0x7f])[..2], [0x04, 0x7f]);
        assert_eq!(tlv(0x04, &[0; 0x80])[..3], [0x04, 0x81, 0x80]);
        assert_eq!(tlv(0x04, &[0; 0x1234])[..4], [0x04, 0x82, 0x12, 0x34]);
        let at = |secs: u64| time(UNIX_EPOCH + Duration::from_secs(secs));
        assert_eq!(at(0)[2..], *b"700101000000Z");
        // 2024-02-29T12:34:56Z, a leap day.
        assert_eq!(at(1_709_210_096)[2..], *b"240229123456Z");
        assert_eq!(at(2_524_607_999)[2..], *b"491231235959Z");
        let later = at(2_524_608_000);
        assert_eq!(
            (later[0], &later[2..]),
            (GENERALIZED_TIME, &b"20500101000000Z"[..])
        );
    }

    #[test]
    fn names_are_checked() {
        let now = SystemTime::now();
        let day = Duration::from_secs(86_400);
        assert!(self_signed(&[], now, day).is_err());
        assert!(self_signed(&["a b"], now, day).is_err());
        assert!(self_signed(&[""], now, day).is_err());
        let (certificate, key) = self_signed(&["epp.models.svc"], now, day).unwrap();
        assert!(certificate.starts_with("-----BEGIN CERTIFICATE-----\n"));
        assert!(key.starts_with("-----BEGIN PRIVATE KEY-----\n"));
    }
    /// The certificate is one a TLS client takes: a handshake with a
    /// client that trusts it by its bytes passes for a name it carries,
    /// and fails for one it does not.
    #[test]
    fn a_client_that_trusts_it_completes_a_handshake() {
        use giong::net::{TcpListener, TcpStream};

        use crate::{Certificates, TlsAcceptor, TlsConnector};

        let (certificate, key) = self_signed(
            &["pool-epp.models.svc", "localhost"],
            SystemTime::now(),
            Duration::from_secs(86_400),
        )
        .unwrap();
        let acceptor = TlsAcceptor::with_certificates(
            &Certificates::from_pem(certificate.as_bytes(), key.as_bytes()).unwrap(),
        )
        .unwrap();
        let connector = TlsConnector::with_root_pem(certificate.as_bytes()).unwrap();
        giong::block_on(async move {
            for (name, passes) in [
                ("localhost", true),
                ("pool-epp.models.svc", true),
                ("other.models.svc", false),
            ] {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let acceptor = acceptor.clone();
                let server = giong::spawn(async move {
                    let tcp = listener.accept().await.unwrap();
                    if let Ok(tls) = acceptor.accept(tcp).await {
                        if let Ok(data) = tls.recv().await {
                            let _ = tls.write_all(data.to_vec()).await;
                        }
                    }
                });
                let tcp = TcpStream::connect(addr).await.unwrap();
                match connector.connect(name, tcp).await {
                    Ok(tls) => {
                        assert!(passes, "{name}");
                        tls.write_all(vec![b'x']).await.0.unwrap();
                        assert_eq!(&tls.recv().await.unwrap()[..], b"x");
                    }
                    Err(e) => assert!(!passes, "{name}: {e}"),
                }
                server.await.unwrap();
            }
        });
    }
}
