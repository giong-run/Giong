//! The gateway's own API keys: which key, if any, a request carries.
//!
//! The configuration holds only the SHA-256 of each key. A request's key is
//! hashed and its digest compared with every digest the gateway has, in
//! constant time, so neither the time taken nor which comparison ran says
//! how much of a key was right.

use giong_http::Request;

use crate::error::{Error, ErrorKind};
use crate::sha256;

/// The digests of the keys clients may call with.
#[derive(Debug, Default)]
pub(crate) struct Keys {
    digests: Vec<[u8; 32]>,
}

impl Keys {
    /// The keys from their digests in hex, already checked by
    /// [`digest_from_hex`].
    pub(crate) fn new(hex: &[String]) -> Keys {
        Keys {
            digests: hex.iter().filter_map(|h| digest_from_hex(h)).collect(),
        }
    }

    /// Whether the gateway has keys (and so checks them).
    pub(crate) fn any(&self) -> bool {
        !self.digests.is_empty()
    }

    /// How many keys: each has its own rate limit buckets.
    pub(crate) fn len(&self) -> usize {
        self.digests.len()
    }

    /// Which key `req` carries, by its place in the configuration; `0`
    /// when the gateway has no keys.
    ///
    /// # Errors
    ///
    /// `GIONG-E4407` when the gateway has keys and the request carries
    /// none, or one that is not among them.
    pub(crate) fn check(&self, req: &Request) -> Result<usize, Error> {
        if self.digests.is_empty() {
            return Ok(0);
        }
        let Some(key) = presented(req) else {
            return Err(Error::new(
                ErrorKind::Unauthorized,
                "the request has no API key (send `Authorization: Bearer KEY` or `x-api-key: KEY`)",
            ));
        };
        let got = sha256::digest(key);
        let mut found = usize::MAX;
        for (i, d) in self.digests.iter().enumerate() {
            // Every digest is compared, whole: no early way out.
            let mut diff = 0u8;
            for (a, b) in d.iter().zip(got.iter()) {
                diff |= a ^ b;
            }
            let hit = usize::from(diff == 0);
            // found = i when hit (keys are distinct digests, so at most one).
            found ^= (found ^ i) & hit.wrapping_neg();
        }
        if found == usize::MAX {
            return Err(Error::new(
                ErrorKind::Unauthorized,
                "the request's API key is not one of the gateway's",
            ));
        }
        Ok(found)
    }
}

/// The key a request carries: `Authorization: Bearer KEY` (any case of
/// `Bearer`), else `x-api-key: KEY`.
fn presented(req: &Request) -> Option<&[u8]> {
    if let Some(v) = req.header("authorization") {
        let v = trim(v);
        if v.len() > 7 && v[..7].eq_ignore_ascii_case(b"bearer ") {
            let key = trim(&v[7..]);
            if !key.is_empty() {
                return Some(key);
            }
        }
    }
    req.header("x-api-key").map(trim).filter(|k| !k.is_empty())
}

fn trim(mut v: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = v {
        v = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = v {
        v = rest;
    }
    v
}

/// The 32 bytes of a SHA-256 written in 64 hex digits (either case).
pub(crate) fn digest_from_hex(hex: &str) -> Option<[u8; 32]> {
    let hex = hex.as_bytes();
    if hex.len() != 64 {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (i, pair) in hex.chunks_exact(2).enumerate() {
        out[i] = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_digests_in_hex() {
        let hex = sha256::hex(b"test");
        assert_eq!(digest_from_hex(&hex), Some(sha256::digest(b"test")));
        assert_eq!(
            digest_from_hex(&hex.to_uppercase()),
            Some(sha256::digest(b"test"))
        );
        assert_eq!(digest_from_hex(&hex[1..]), None);
        assert_eq!(digest_from_hex(&format!("{}z", &hex[1..])), None);
    }

    #[test]
    fn trims_blanks() {
        assert_eq!(trim(b" \tk \t"), b"k");
        assert_eq!(trim(b"   "), b"");
    }
}
