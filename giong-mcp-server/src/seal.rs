//! What a call leaves with its client while the user answers: signed, so that
//! it comes back as it was, and not secret.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io::Read;
use std::sync::OnceLock;

use crate::sha256::digest;
use crate::text::{base64, from_base64};

/// Goes before every signed text, so that a key that signs other things too
/// never makes a signature that is good here.
const PURPOSE: &[u8] = b"giong-mcp-server state 1\n";
/// The same for the text [`key_of`] makes a key from.
const KEY_PURPOSE: &[u8] = b"giong-mcp-server key 1\n";

/// The key of a server that was given none: a new one for each process,
/// which its workers share.
pub(crate) fn process_key() -> [u8; 32] {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    *KEY.get_or_init(new_key)
}

fn new_key() -> [u8; 32] {
    // What the standard library offers on every system: 128 random bits from
    // the system behind a keyed hash.
    let random = RandomState::new();
    let mut seed: Vec<u8> = (0..8u64)
        .flat_map(|i| random.hash_one(i).to_le_bytes())
        .collect();
    // And twice as many where they are a file.
    if let Ok(file) = std::fs::File::open("/dev/urandom") {
        let _ = file.take(32).read_to_end(&mut seed);
    }
    digest(&seed)
}

/// The key of the `server` of this name: two servers of a process have one
/// key between them, and may both have a tool of one name.
pub(crate) fn key_of(key: &[u8; 32], server: &str) -> [u8; 32] {
    hmac(key, &[KEY_PURPOSE, server.as_bytes()])
}

/// HMAC-SHA256 (RFC 2104).
fn hmac(key: &[u8; 32], parts: &[&[u8]]) -> [u8; 32] {
    let pad = |with: u8| {
        let mut block = vec![with; 64];
        for (b, k) in block.iter_mut().zip(key) {
            *b ^= k;
        }
        block
    };
    let mut inner = pad(0x36);
    for part in parts {
        inner.extend_from_slice(part);
    }
    let mut outer = pad(0x5c);
    outer.extend_from_slice(&digest(&inner));
    digest(&outer)
}

pub(crate) fn seal(key: &[u8; 32], text: &str) -> String {
    let tag = hmac(key, &[PURPOSE, text.as_bytes()]);
    format!("{}.{}", base64(text.as_bytes()), base64(&tag))
}

/// The text of a `sealed` one, if this key sealed it.
pub(crate) fn open(key: &[u8; 32], sealed: &str) -> Option<String> {
    let (text, tag) = sealed.split_once('.')?;
    let (text, tag) = (from_base64(text)?, from_base64(tag)?);
    let expected = hmac(key, &[PURPOSE, &text]);
    // In the same time wherever they differ, or a tag could be guessed byte
    // after byte.
    let differ = expected.iter().zip(&tag).fold(0, |d, (a, b)| d | (a ^ b));
    let same = tag.len() == expected.len() && std::hint::black_box(differ) == 0;
    if !same {
        return None;
    }
    String::from_utf8(text).ok()
}

/// One digest of several texts, each apart from the next.
pub(crate) fn fingerprint(texts: &[&str]) -> String {
    let mut all = Vec::new();
    for text in texts {
        all.extend_from_slice(&(text.len() as u64).to_be_bytes());
        all.extend_from_slice(text.as_bytes());
    }
    base64(&digest(&all))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_as_ring_has_it() {
        for len in [0, 1, 55, 63, 64, 65, 1000] {
            let (key, text) = ([len as u8; 32], vec![7; len]);
            let by_ring = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key);
            let expected = ring::hmac::sign(&by_ring, &text);
            assert_eq!(
                hmac(&key, &[&text[..len / 2], &text[len / 2..]]),
                expected.as_ref()
            );
        }
    }

    #[test]
    fn only_what_was_sealed_opens() {
        let key = [1; 32];
        let sealed = seal(&key, "Hà Nội");
        assert_eq!(open(&key, &sealed).as_deref(), Some("Hà Nội"));
        assert_eq!(open(&[2; 32], &sealed), None);
        for i in 0..sealed.len() {
            let mut other = sealed.clone().into_bytes();
            other[i] = if other[i] == b'A' { b'B' } else { b'A' };
            let other = String::from_utf8(other).unwrap();
            assert_eq!(open(&key, &other), None, "{other}");
        }
        let (text, tag) = sealed.split_once('.').unwrap();
        // A tag cut short, none, and one with more behind it.
        let short = base64(&from_base64(tag).unwrap()[..16]);
        for tag in ["", &short, &format!("{}{tag}", base64(&[0; 3]))] {
            assert_eq!(open(&key, &format!("{text}.{tag}")), None);
        }
        assert_eq!(open(&key, ""), None);
    }

    #[test]
    fn a_process_has_one_key_of_its_own() {
        assert_ne!(new_key(), new_key());
        let other_worker = std::thread::spawn(process_key).join().unwrap();
        assert_eq!(process_key(), other_worker);
    }

    #[test]
    fn texts_do_not_run_together() {
        assert_ne!(fingerprint(&["ab", "c"]), fingerprint(&["a", "bc"]));
        assert_ne!(fingerprint(&["a"]), fingerprint(&["a", ""]));
    }
}
