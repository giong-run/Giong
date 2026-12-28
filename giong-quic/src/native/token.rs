//! Address validation tokens (RFC 9000, 8.1): what a server puts in a
//! Retry packet and finds again in the client's next Initial. Stateless:
//! the token carries the client's first Destination Connection ID, its
//! address and when it was issued, sealed with AES-256-GCM under a key
//! only the server knows, so a token works only from the address it was
//! sent to and only for a while, and one of ours that no longer works is
//! told from a stranger's.
//!
//! And the tokens a server hands out in NEW_TOKEN frames for a client's
//! next connection (RFC 9000, 8.1.3): the time of issue, sealed the same
//! way with the client's IP address (not its port, which the next
//! connection changes) as associated data. Such a token stays good for
//! much longer than a Retry token, so a [`TokenLog`] sees to it that each
//! is taken once.

use std::sync::Mutex;

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};

use super::cid::{self, ConnectionId};
use super::random;

/// How long a NEW_TOKEN token is on the wire: nonce, time of issue, tag.
/// No Retry token is this short (its sealed part also holds a connection
/// ID of 8 bytes or more), which is how a server tells them apart; the
/// associated data keeps one from ever opening as the other.
pub const ADDRESS_TOKEN: usize = NONCE_LEN + 8 + 16;

/// The most a Retry token seals, with its tag: when, a connection ID, an
/// IPv6 address and a port.
const MAX_RETRY_BODY: usize = 8 + 1 + cid::MAX + 16 + 2 + 16;

/// Leads the associated data of a NEW_TOKEN token.
const ADDRESS_LABEL: &[u8] = b"giong quic new_token";
/// The associated data of a Retry token.
const RETRY_LABEL: &[u8] = b"giong quic retry";

/// A Retry token of this server's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryToken {
    /// Where the client's first Initial went.
    pub original: ConnectionId,
    /// Whether it came from the address it was sent to, in time.
    pub good: bool,
}

/// The associated data of a NEW_TOKEN token: [`ADDRESS_LABEL`] and the
/// client's IP address.
struct AddressAad([u8; ADDRESS_LABEL.len() + 16], usize);

impl AddressAad {
    fn new(ip: &[u8]) -> AddressAad {
        let (label, end) = (ADDRESS_LABEL.len(), ADDRESS_LABEL.len() + ip.len());
        let mut data = [0; ADDRESS_LABEL.len() + 16];
        data[..label].copy_from_slice(ADDRESS_LABEL);
        data[label..end].copy_from_slice(ip);
        AddressAad(data, end)
    }
}

impl AsRef<[u8]> for AddressAad {
    fn as_ref(&self) -> &[u8] {
        &self.0[..self.1]
    }
}

/// Seals and opens Retry tokens and NEW_TOKEN tokens.
pub struct TokenKey {
    key: LessSafeKey,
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
        }
    }

    /// A random key, for one server process.
    pub fn random() -> TokenKey {
        TokenKey::new(&random())
    }

    /// A token for a client at `peer` (its address, as bytes) whose first
    /// Initial went to `odcid`, issued at `now` (seconds on any clock the
    /// server keeps).
    pub fn retry_token(&self, peer: &[u8], odcid: &ConnectionId, now: u64) -> Vec<u8> {
        let nonce: [u8; NONCE_LEN] = random();
        let mut body = Vec::with_capacity(8 + 1 + odcid.len() + peer.len() + 16);
        body.extend_from_slice(&now.to_be_bytes());
        body.push(odcid.len() as u8);
        body.extend_from_slice(odcid);
        body.extend_from_slice(peer);
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(RETRY_LABEL),
                &mut body,
            )
            .expect("a short token");
        [&nonce[..], &body].concat()
    }

    /// `token` if [`TokenKey::retry_token`] made it: good if that was for
    /// `peer`, no more than `lifetime` seconds before `now`.
    pub fn open_retry(
        &self,
        token: &[u8],
        peer: &[u8],
        now: u64,
        lifetime: u64,
    ) -> Option<RetryToken> {
        if token.len() < NONCE_LEN + 8 + 1 + 16 || token.len() > NONCE_LEN + MAX_RETRY_BODY {
            return None;
        }
        let nonce = Nonce::try_assume_unique_for_key(&token[..NONCE_LEN]).ok()?;
        let mut body = token[NONCE_LEN..].to_vec();
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(RETRY_LABEL), &mut body)
            .ok()?;
        let issued = u64::from_be_bytes(plain.get(..8)?.try_into().ok()?);
        let end = 9 + usize::from(*plain.get(8)?);
        Some(RetryToken {
            original: ConnectionId::new(plain.get(9..end)?)?,
            good: plain[end..] == *peer && issued <= now && now - issued <= lifetime,
        })
    }

    /// The first Destination Connection ID a token from
    /// [`TokenKey::retry_token`] carries, if it is good
    /// ([`TokenKey::open_retry`]).
    pub fn validate_retry(
        &self,
        token: &[u8],
        peer: &[u8],
        now: u64,
        lifetime: u64,
    ) -> Option<ConnectionId> {
        self.open_retry(token, peer, now, lifetime)
            .filter(|t| t.good)
            .map(|t| t.original)
    }

    /// A token for the next connection of the client at `ip` (the bytes of
    /// its IP address), issued at `now`: [`ADDRESS_TOKEN`] bytes, with
    /// nothing in them an observer could tie to the connection they were
    /// sent on (RFC 9000, 8.1.3). `nonce` is twelve random bytes, new for
    /// each token: it makes the token unlike any other, and the
    /// [`TokenLog`] counts on its bits being random.
    pub fn address_token(&self, nonce: [u8; NONCE_LEN], ip: &[u8], now: u64) -> Vec<u8> {
        let mut body = now.to_be_bytes();
        let tag = self
            .key
            .seal_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(AddressAad::new(ip)),
                &mut body,
            )
            .expect("a short token");
        let mut token = Vec::with_capacity(ADDRESS_TOKEN);
        token.extend_from_slice(&nonce);
        token.extend_from_slice(&body);
        token.extend_from_slice(tag.as_ref());
        token
    }

    /// Whether `token` is one [`TokenKey::address_token`] made for `ip` no
    /// more than `lifetime` seconds before `now`, and `log` sees it for
    /// the first time.
    pub fn validate_address(
        &self,
        token: &[u8],
        ip: &[u8],
        now: u64,
        lifetime: u64,
        log: &TokenLog,
    ) -> bool {
        self.open_address(token, ip, now, lifetime)
            .is_some_and(|t| log.take(&t, now, lifetime))
    }

    /// `token` if it is one [`TokenKey::address_token`] made for `ip` no
    /// more than `lifetime` seconds before `now`, whether used or not:
    /// [`TokenLog::take`] says that, once the server knows it will use it.
    pub fn open_address(
        &self,
        token: &[u8],
        ip: &[u8],
        now: u64,
        lifetime: u64,
    ) -> Option<AddressToken> {
        if token.len() != ADDRESS_TOKEN {
            return None;
        }
        let id: [u8; NONCE_LEN] = token[..NONCE_LEN].try_into().expect("twelve bytes");
        let mut body = [0; 8 + 16];
        body.copy_from_slice(&token[NONCE_LEN..]);
        let plain = self
            .key
            .open_in_place(
                Nonce::assume_unique_for_key(id),
                Aad::from(AddressAad::new(ip)),
                &mut body,
            )
            .ok()?;
        let issued = u64::from_be_bytes(plain[..8].try_into().expect("eight bytes"));
        if issued > now || now - issued > lifetime {
            return None;
        }
        Some(AddressToken { id, issued })
    }
}

/// An address token that opened: its nonce and when it was issued.
#[derive(Clone, Copy, Debug)]
pub struct AddressToken {
    id: [u8; NONCE_LEN],
    issued: u64,
}

/// The NEW_TOKEN tokens a server took, so that none is taken twice: a
/// token replayed from a forged address would have the server send its
/// whole first flight there, past the limit of three times what it
/// received (RFC 9000, 8.1.4). Shared by the endpoints that share the
/// [`TokenKey`].
///
/// Two Bloom filters, one for the tokens taken lately and one for those
/// before; the older one is dropped when the newer has stood for a
/// token's lifetime, or is full. A token is looked up by its nonce, which
/// is 96 random bits of the server's own choosing (nobody else can make a
/// token that opens), so the nonce's three words are the filter's three
/// hashes. Where the filters err, a token that was not used is refused,
/// and the client's address is validated the usual way; a token that was
/// used is never taken again: tokens issued before the dropped filter's
/// time are refused too, so under a flood of tokens their lifetime
/// shrinks to what the filters hold.
pub struct TokenLog {
    log: Mutex<Log>,
}

struct Log {
    /// Tokens taken since `recent_since`, and how many.
    recent: Vec<u64>,
    taken: usize,
    /// Those taken before.
    older: Vec<u64>,
    recent_since: Option<u64>,
    /// Tokens issued before this were perhaps taken and forgotten.
    not_before: u64,
    /// The latest time any caller gave: the log's own clock never runs
    /// back, whatever order the workers' calls come in.
    latest: u64,
    /// Bits per filter (a power of two).
    bits: usize,
}

impl std::fmt::Debug for TokenLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenLog")
    }
}

impl Default for TokenLog {
    /// Two filters of 1 MiB each, allocated when the first token comes
    /// back: 524,288 tokens per filter.
    fn default() -> TokenLog {
        TokenLog::new(1 << 23)
    }
}

/// Bits of a filter per token it takes before it counts as full: with
/// three bits set per token, a full filter refuses one unused token in
/// 200, two full filters one in 100.
const BITS_PER_TOKEN: usize = 16;

impl TokenLog {
    /// A log whose filters have `bits` bits each (rounded up to a power of
    /// two, 1,024 at least).
    pub fn new(bits: usize) -> TokenLog {
        TokenLog {
            log: Mutex::new(Log {
                recent: Vec::new(),
                taken: 0,
                older: Vec::new(),
                recent_since: None,
                not_before: 0,
                latest: 0,
                bits: bits.max(1024).next_power_of_two(),
            }),
        }
    }

    /// Tokens taken since the filters last turned.
    #[cfg(test)]
    pub(crate) fn taken(&self) -> usize {
        self.log.lock().unwrap().taken
    }

    /// Whether `token` is taken here for the first time; it is taken now.
    pub fn take(&self, token: &AddressToken, now: u64, lifetime: u64) -> bool {
        self.first_use(&token.id, token.issued, now, lifetime)
    }

    fn first_use(&self, id: &[u8; NONCE_LEN], issued: u64, now: u64, lifetime: u64) -> bool {
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        // Two workers' clocks, read before either had the lock, may come
        // in the wrong order; what follows counts on a token taken before
        // a turn having been issued no later than the turn.
        let now = now.max(log.latest);
        log.latest = now;
        let since = *log.recent_since.get_or_insert(now);
        if now.saturating_sub(since) >= lifetime.max(1) {
            log.turn(now);
        }
        if issued < log.not_before || log.holds(id) {
            return false;
        }
        if log.taken >= log.bits / BITS_PER_TOKEN {
            log.turn(now);
            if issued < log.not_before {
                return false;
            }
        }
        log.put(id);
        true
    }
}

impl Log {
    fn places(&self, id: &[u8; NONCE_LEN]) -> [(usize, u64); 3] {
        let mut at = [(0, 0); 3];
        for (place, word) in at.iter_mut().zip(id.chunks_exact(4)) {
            let bit =
                u32::from_le_bytes(word.try_into().expect("four bytes")) as usize & (self.bits - 1);
            *place = (bit / 64, 1 << (bit % 64));
        }
        at
    }

    fn holds(&self, id: &[u8; NONCE_LEN]) -> bool {
        let at = self.places(id);
        [&self.recent, &self.older]
            .iter()
            .any(|f| !f.is_empty() && at.iter().all(|&(word, bit)| f[word] & bit != 0))
    }

    fn put(&mut self, id: &[u8; NONCE_LEN]) {
        if self.recent.is_empty() {
            self.recent = vec![0; self.bits / 64];
        }
        for (word, bit) in self.places(id) {
            self.recent[word] |= bit;
        }
        self.taken += 1;
    }

    /// The older filter goes, the recent one becomes the older. What the
    /// dropped one held was taken no later than `recent_since`, so it was
    /// issued no later either: from now on only tokens issued after that
    /// are taken.
    fn turn(&mut self, now: u64) {
        if !self.older.is_empty() {
            self.not_before = self
                .not_before
                .max(self.recent_since.unwrap_or(now).saturating_add(1));
        }
        self.older = std::mem::take(&mut self.recent);
        self.taken = 0;
        self.recent_since = Some(now);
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
        ResetKey::new(&random())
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
    fn an_address_token_opens_for_its_ip_in_time_and_once() {
        let key = TokenKey::random();
        let ip = [198, 51, 100, 7];
        let day = 86_400;
        let fresh = || TokenLog::default();
        let t = key.address_token(id(1), &ip, 1000);
        assert_eq!(t.len(), ADDRESS_TOKEN);
        assert_ne!(t, key.address_token(id(2), &ip, 1000));
        let log = fresh();
        assert!(key.validate_address(&t, &ip, 1000 + day, day, &log));
        assert!(
            !key.validate_address(&t, &ip, 1000 + day, day, &log),
            "twice"
        );
        assert!(
            !key.validate_address(&t, &ip, 1001 + day, day, &fresh()),
            "too old"
        );
        assert!(
            !key.validate_address(&t, &ip, 999, day, &fresh()),
            "from the future"
        );
        assert!(!key.validate_address(&t, &[198, 51, 100, 8], 1005, day, &fresh()));
        assert!(!TokenKey::random().validate_address(&t, &ip, 1005, day, &fresh()));
        for n in 0..t.len() {
            assert!(!key.validate_address(&t[..n], &ip, 1005, day, &fresh()));
            let mut bad = t.clone();
            bad[n] ^= 1;
            assert!(!key.validate_address(&bad, &ip, 1005, day, &fresh()));
        }
        // A token that did not open was not used.
        let log = fresh();
        assert!(!key.validate_address(&t, &[198, 51, 100, 8], 1005, day, &log));
        assert!(key.validate_address(&t, &ip, 1005, day, &log));
    }

    /// Neither kind of token opens as the other, whatever the lengths.
    #[test]
    fn retry_tokens_and_address_tokens_are_not_each_other() {
        let key = TokenKey::random();
        let ip = [198, 51, 100, 7];
        let peer = [198, 51, 100, 7, 0x1f, 0x90];
        let log = TokenLog::default();
        let a = key.address_token(id(1), &ip, 1000);
        for bound_to in [&ip[..], &peer[..]] {
            assert_eq!(key.validate_retry(&a, bound_to, 1000, 10), None);
        }
        // The shortest Retry token a client could send back is longer.
        let odcid = ConnectionId::new(&[7; 8]).unwrap();
        let r = key.retry_token(&peer, &odcid, 1000);
        assert!(r.len() > ADDRESS_TOKEN);
        for bound_to in [&ip[..], &peer[..]] {
            assert!(!key.validate_address(&r, bound_to, 1000, 10, &log));
            assert!(!key.validate_address(&r[..ADDRESS_TOKEN], bound_to, 1000, 10, &log));
        }
    }

    fn id(n: u64) -> [u8; NONCE_LEN] {
        // Spread as random nonces are.
        let d = ring::digest::digest(&ring::digest::SHA256, &n.to_le_bytes());
        d.as_ref()[..NONCE_LEN].try_into().unwrap()
    }

    #[test]
    fn the_log_forgets_only_what_it_then_refuses() {
        // By time: after a lifetime the older filter goes, and so do the
        // tokens old enough to have been in it.
        let log = TokenLog::new(1024);
        assert!(log.first_use(&id(1), 100, 100, 50));
        assert!(!log.first_use(&id(1), 100, 100, 50));
        assert!(log.first_use(&id(2), 120, 151, 50), "the filters turn");
        assert!(!log.first_use(&id(1), 100, 151, 50), "still in the older");
        assert!(log.first_use(&id(3), 190, 202, 50), "they turn again");
        // The first token is forgotten, and refused for its age: here as a
        // token good for longer would be.
        assert!(!log.first_use(&id(1), 100, 202, 1000));
        assert!(!log.first_use(&id(2), 120, 202, 1000), "in the older");
        assert!(
            !log.first_use(&id(4), 151, 202, 1000),
            "issued before the turn"
        );
        assert!(log.first_use(&id(4), 152, 202, 1000), "issued after it");

        // By number: a filter of 1,024 bits takes 64 tokens. (Tokens whose
        // bits are all their own, so that the filters err on none here.)
        let id = |n: u32| {
            let mut id = [0; NONCE_LEN];
            for (k, word) in id.chunks_exact_mut(4).enumerate() {
                word.copy_from_slice(&(3 * n + k as u32).to_le_bytes());
            }
            id
        };
        let log = TokenLog::new(1024);
        for n in 0..64 {
            assert!(log.first_use(&id(n), 10, 20, 1000));
        }
        // The 65th turns the filters; nothing is forgotten yet.
        assert!(log.first_use(&id(64), 10, 30, 1000));
        for n in 0..=64 {
            assert!(!log.first_use(&id(n), 10, 30, 1000));
        }
        for n in 65..128 {
            assert!(log.first_use(&id(n), 10, 30, 1000));
        }
        // The next turn drops the first 64, taken up to second 30: what
        // was issued by then is refused from now on, used or not.
        assert!(!log.first_use(&id(1000), 30, 40, 1000));
        assert!(!log.first_use(&id(0), 10, 40, 1000));
        assert!(log.first_use(&id(1001), 31, 40, 1000));
    }

    /// A worker whose clock reading is a second behind another's turns
    /// the filters: the token the other just took, issued in the second
    /// between, is still refused once the filters forget it.
    #[test]
    fn the_log_keeps_its_own_time_when_the_callers_disagree() {
        let id = |n: u32| {
            let mut id = [0; NONCE_LEN];
            for (k, word) in id.chunks_exact_mut(4).enumerate() {
                word.copy_from_slice(&(3 * n + k as u32).to_le_bytes());
            }
            id
        };
        let log = TokenLog::new(1024);
        for n in 0..63 {
            assert!(log.first_use(&id(n), 100, 100, 1000));
        }
        // Issued and taken at 101, by a worker a second ahead.
        assert!(log.first_use(&id(63), 101, 101, 1000));
        // The other worker, still at 100, fills a filter and turns them
        // twice.
        for n in 64..128 {
            assert!(log.first_use(&id(n), 100, 100, 1000));
        }
        assert!(!log.first_use(&id(128), 100, 100, 1000));
        // The first filter is gone, and what it held stays refused.
        assert!(!log.first_use(&id(63), 101, 102, 1000));
        assert!(log.first_use(&id(200), 102, 102, 1000));
    }

    /// Whatever comes, in whatever order: no token is taken twice.
    #[test]
    fn the_log_never_takes_a_token_twice() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        for bits in [1024, 4096] {
            let log = TokenLog::new(bits);
            let mut taken = std::collections::HashSet::new();
            let (mut now, mut accepted) = (1000, 0);
            for _ in 0..200_000 {
                now += next(40) / 39;
                // A worker a second behind, now and then.
                let now = now - next(8) / 7;
                // Tokens 0..3000, each issued at a time of its own.
                let n = next(3000);
                let issued = 1000 + n % 600;
                if issued > now {
                    continue;
                }
                let lifetime = [30, 300, 100_000][next(3) as usize];
                if log.first_use(&id(n), issued, now, lifetime) {
                    assert!(taken.insert(n), "token {n} taken twice at {now}");
                    accepted += 1;
                }
            }
            assert!(accepted > 100, "{accepted}");
        }
    }

    #[test]
    fn reset_tokens_depend_on_the_id_and_the_key() {
        let key = ResetKey::new(&[3; 32]);
        assert_eq!(key.token(&[1; 8]), ResetKey::new(&[3; 32]).token(&[1; 8]));
        assert_ne!(key.token(&[1; 8]), key.token(&[2; 8]));
        assert_ne!(key.token(&[1; 8]), ResetKey::random().token(&[1; 8]));
    }

    #[test]
    fn an_address_token_opens_without_being_used() {
        let key = TokenKey::random();
        let ip = [192, 0, 2, 1];
        let t = key.address_token([5; NONCE_LEN], &ip, 1000);
        let log = TokenLog::new(1 << 10);
        // Opened as often as asked: only taking it spends its one use.
        let a = key.open_address(&t, &ip, 1001, 60).unwrap();
        assert!(key.open_address(&t, &ip, 1001, 60).is_some());
        assert!(key.open_address(&t, &[192, 0, 2, 2], 1001, 60).is_none());
        assert!(log.take(&a, 1001, 60));
        assert!(!log.take(&a, 1001, 60));
        assert!(!key.validate_address(&t, &ip, 1001, 60, &log));
    }
}
