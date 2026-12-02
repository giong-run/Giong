//! Address validation tokens (RFC 9000, 8.1): what a server puts in a
//! Retry packet and finds again in the client's next Initial. Stateless:
//! the token carries the client's first Destination Connection ID and when
//! it was issued, sealed with AES-256-GCM under a key only the server
//! knows, with the client's address as associated data, so a token works
//! only from the address it was sent to and only for a while.

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::rand::{SecureRandom, SystemRandom};

use super::cid::{self, ConnectionId};

/// Seals and opens Retry tokens.
pub struct TokenKey {
    key: LessSafeKey,
    rng: SystemRandom,
}

impl std::fmt::Debug for TokenKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenKey")
    }
}

impl TokenKey {
    /// A key from 32 secret bytes: servers behind one address that share
    /// it accept each other's tokens.
    pub fn new(secret: &[u8; 32]) -> TokenKey {
        TokenKey {
            key: LessSafeKey::new(UnboundKey::new(&AES_256_GCM, secret).expect("32 bytes")),
            rng: SystemRandom::new(),
        }
    }

    /// A random key, for one server process.
    pub fn random() -> TokenKey {
        let rng = SystemRandom::new();
        let mut secret = [0; 32];
        rng.fill(&mut secret).expect("the system's random source");
        TokenKey::new(&secret)
    }

    /// A token for a client at `peer` (its address, as bytes) whose first
    /// Initial went to `odcid`, issued at `now` (seconds on any clock the
    /// server keeps).
    pub fn retry_token(&self, peer: &[u8], odcid: &ConnectionId, now: u64) -> Vec<u8> {
        let mut nonce = [0; NONCE_LEN];
        self.rng
            .fill(&mut nonce)
            .expect("the system's random source");
        let mut token = Vec::with_capacity(NONCE_LEN + 8 + 1 + odcid.len() + 16);
        token.extend_from_slice(&nonce);
        token.extend_from_slice(&now.to_be_bytes());
        token.push(odcid.len() as u8);
        token.extend_from_slice(odcid);
        let mut body = token.split_off(NONCE_LEN);
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(peer),
                &mut body,
            )
            .expect("a short token");
        token.extend_from_slice(&body);
        token
    }

    /// The first Destination Connection ID a token from
    /// [`TokenKey::retry_token`] carries, if it opens for `peer` and was
    /// issued no more than `lifetime` seconds before `now`.
    pub fn validate_retry(
        &self,
        token: &[u8],
        peer: &[u8],
        now: u64,
        lifetime: u64,
    ) -> Option<ConnectionId> {
        if token.len() < NONCE_LEN + 8 + 1 + 16 || token.len() > NONCE_LEN + 8 + 1 + cid::MAX + 16 {
            return None;
        }
        let nonce = Nonce::try_assume_unique_for_key(&token[..NONCE_LEN]).ok()?;
        let mut body = token[NONCE_LEN..].to_vec();
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(peer), &mut body)
            .ok()?;
        let issued = u64::from_be_bytes(plain[..8].try_into().ok()?);
        let len = usize::from(plain[8]);
        if plain.len() != 9 + len || issued > now || now - issued > lifetime {
            return None;
        }
        ConnectionId::new(&plain[9..])
    }
}

/// Makes the stateless reset token of each connection ID (RFC 9000,
/// 10.3): HMAC-SHA256 of the ID under a key only the servers behind one
/// address share, so any of them can reset a connection it does not know.
pub struct ResetKey {
    key: ring::hmac::Key,
}

impl std::fmt::Debug for ResetKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResetKey")
    }
}

impl ResetKey {
    pub fn new(secret: &[u8; 32]) -> ResetKey {
        ResetKey {
            key: ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret),
        }
    }

    /// A random key, for one server process.
    pub fn random() -> ResetKey {
        let mut secret = [0; 32];
        SystemRandom::new()
            .fill(&mut secret)
            .expect("the system's random source");
        ResetKey::new(&secret)
    }

    /// The token of `cid`.
    pub fn token(&self, cid: &[u8]) -> [u8; 16] {
        let tag = ring::hmac::sign(&self.key, cid);
        let mut out = [0; 16];
        out.copy_from_slice(&tag.as_ref()[..16]);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_opens_only_from_its_address_and_in_time() {
        let key = TokenKey::random();
        let odcid = ConnectionId::new(&[7; 8]).unwrap();
        let peer = [127, 0, 0, 1, 0x1f, 0x90];
        let t = key.retry_token(&peer, &odcid, 1000);
        assert_eq!(key.validate_retry(&t, &peer, 1005, 10), Some(odcid));
        assert_eq!(key.validate_retry(&t, &peer, 1011, 10), None, "too old");
        assert_eq!(
            key.validate_retry(&t, &peer, 999, 10),
            None,
            "from the future"
        );
        assert_eq!(
            key.validate_retry(&t, &[127, 0, 0, 2, 0x1f, 0x90], 1005, 10),
            None
        );
        let mut bad = t.clone();
        bad[20] ^= 1;
        assert_eq!(key.validate_retry(&bad, &peer, 1005, 10), None);
        assert_eq!(TokenKey::random().validate_retry(&t, &peer, 1005, 10), None);
        for n in 0..t.len() {
            assert_eq!(key.validate_retry(&t[..n], &peer, 1005, 10), None);
        }
        // Two tokens for the same client differ (random nonces).
        assert_ne!(t, key.retry_token(&peer, &odcid, 1000));
    }

    #[test]
    fn reset_tokens_depend_on_the_id_and_the_key() {
        let key = ResetKey::new(&[3; 32]);
        assert_eq!(key.token(&[1; 8]), ResetKey::new(&[3; 32]).token(&[1; 8]));
        assert_ne!(key.token(&[1; 8]), key.token(&[2; 8]));
        assert_ne!(key.token(&[1; 8]), ResetKey::random().token(&[1; 8]));
    }
}
