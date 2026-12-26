//! QUIC packet protection keys that can be put away and made again.
//!
//! An expanded AES-GCM key takes ring 576 bytes and a header protection key
//! 256, so the 1-RTT keys of a connection, with those of the next key phase
//! that wait for a key update, take 2.8 KB, most of what an idle connection
//! holds. What they are made of is 32 bytes or less and an IV. rustls hands
//! over only the expanded ones, so the cipher suites [`suites`] gives it make
//! them here: the same calls of ring as rustls' own, with a copy of what each
//! was made of left for the connection to pick up ([`Raw::of`]). A connection
//! whose TLS configuration has other suites keeps its keys expanded
//! ([`super::conn::Connection::rest`]).

use std::cell::RefCell;
use std::sync::OnceLock;

use ring::aead;
use rustls::crypto::cipher::{AeadKey, Iv, Nonce};
use rustls::quic::{self, DirectionalKeys, HeaderProtectionKey, Keys, PacketKey, PacketKeySet};
use rustls::{CipherSuite, CipherSuiteCommon, Error, SupportedCipherSuite, Tls13CipherSuite};

/// The longest key: AES-256's and ChaCha20's.
const MAX_KEY: usize = 32;
const IV: usize = 12;

/// One suite's algorithms, and how many packets one key may protect (RFC
/// 9001, section 6.6 and appendix B).
pub struct Suite {
    packet: &'static aead::Algorithm,
    header: &'static aead::quic::Algorithm,
    confidentiality_limit: u64,
    integrity_limit: u64,
}

static AES_128: Suite = Suite {
    packet: &aead::AES_128_GCM,
    header: &aead::quic::AES_128,
    confidentiality_limit: 1 << 23,
    integrity_limit: 1 << 52,
};
static AES_256: Suite = Suite {
    packet: &aead::AES_256_GCM,
    header: &aead::quic::AES_256,
    confidentiality_limit: 1 << 23,
    integrity_limit: 1 << 52,
};
static CHACHA20: Suite = Suite {
    packet: &aead::CHACHA20_POLY1305,
    header: &aead::quic::CHACHA20,
    confidentiality_limit: u64::MAX,
    integrity_limit: 1 << 36,
};

static SUITES: [&Suite; 3] = [&AES_128, &AES_256, &CHACHA20];

/// Where `suite` is in [`SUITES`].
fn index(suite: CipherSuite) -> Option<usize> {
    match suite {
        CipherSuite::TLS13_AES_128_GCM_SHA256 => Some(0),
        CipherSuite::TLS13_AES_256_GCM_SHA384 => Some(1),
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => Some(2),
        _ => None,
    }
}

/// `given` with the QUIC keys of its TLS 1.3 suites made here; a suite this
/// module does not know stays as it is.
pub fn suites(given: Vec<SupportedCipherSuite>) -> Vec<SupportedCipherSuite> {
    static OURS: [OnceLock<Tls13CipherSuite>; 3] = [const { OnceLock::new() }; 3];
    given
        .into_iter()
        .map(|s| {
            let (Some(t), Some(at)) = (s.tls13(), index(s.suite())) else {
                return s;
            };
            SupportedCipherSuite::Tls13(OURS[at].get_or_init(|| Tls13CipherSuite {
                common: CipherSuiteCommon {
                    suite: t.common.suite,
                    hash_provider: t.common.hash_provider,
                    confidentiality_limit: t.common.confidentiality_limit,
                },
                hkdf_provider: t.hkdf_provider,
                aead_alg: t.aead_alg,
                quic: Some(&SUITES[at]),
            }))
        })
        .collect()
}

/// Bytes a key is made of, wiped when dropped.
#[derive(Clone)]
struct Secret<const N: usize>([u8; N]);

impl<const N: usize> Secret<N> {
    fn of(bytes: &[u8]) -> Secret<N> {
        let mut s = Secret([0; N]);
        s.0[..bytes.len()].copy_from_slice(bytes);
        s
    }
}

impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// Overwrites `bytes`, which nothing reads again.
pub fn wipe(bytes: &mut [u8]) {
    bytes.fill(0);
    std::hint::black_box(bytes);
}

/// What one key made here was made of, by the address of the key.
enum Made {
    Packet(usize, Secret<MAX_KEY>, Secret<IV>),
    Header(usize, Secret<MAX_KEY>),
}

/// Keys whose secrets wait to be picked up: a key change makes four at most
/// (both directions' packet and header keys), and they are picked up right
/// after it, on the thread that made them.
const WAITING: usize = 4;

thread_local! {
    static MADE: RefCell<Vec<Made>> = const { RefCell::new(Vec::new()) };
}

fn leave(m: Made) {
    MADE.with_borrow_mut(|made| {
        if made.len() == WAITING {
            made.remove(0);
        }
        made.push(m);
    });
}

/// Wipes the secrets nobody picked up.
pub fn forget_made() {
    MADE.with_borrow_mut(Vec::clear);
}

/// How many secrets wait.
#[cfg(test)]
pub fn made() -> usize {
    MADE.with_borrow(Vec::len)
}

fn address<T: ?Sized>(key: &T) -> usize {
    (key as *const T).cast::<()>() as usize
}

struct Packet {
    key: aead::LessSafeKey,
    iv: Iv,
    suite: &'static Suite,
}

impl Suite {
    fn packet(&'static self, key: &[u8], iv: Iv) -> Packet {
        let key = aead::UnboundKey::new(self.packet, key).expect("a key of the suite's length");
        Packet {
            key: aead::LessSafeKey::new(key),
            iv,
            suite: self,
        }
    }

    fn header(&'static self, key: &[u8]) -> Header {
        let key = aead::quic::HeaderProtectionKey::new(self.header, key);
        Header(key.expect("a key of the suite's length"))
    }
}

impl quic::Algorithm for &'static Suite {
    fn packet_key(&self, key: AeadKey, iv: Iv) -> Box<dyn PacketKey> {
        let raw = Secret::of(key.as_ref());
        let raw_iv = Secret::of(iv.as_ref());
        let made = Box::new(self.packet(key.as_ref(), iv));
        leave(Made::Packet(address(&*made), raw, raw_iv));
        made
    }

    fn header_protection_key(&self, key: AeadKey) -> Box<dyn HeaderProtectionKey> {
        let made = Box::new(self.header(key.as_ref()));
        leave(Made::Header(address(&*made), Secret::of(key.as_ref())));
        made
    }

    fn aead_key_len(&self) -> usize {
        self.packet.key_len()
    }
}

impl Packet {
    fn seal(&self, nonce: Nonce, header: &[u8], payload: &mut [u8]) -> Result<quic::Tag, Error> {
        let nonce = aead::Nonce::assume_unique_for_key(nonce.0);
        self.key
            .seal_in_place_separate_tag(nonce, aead::Aad::from(header), payload)
            .map(|tag| quic::Tag::from(tag.as_ref()))
            .map_err(|_| Error::EncryptError)
    }

    fn open<'a>(
        &self,
        nonce: Nonce,
        header: &[u8],
        payload: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        let nonce = aead::Nonce::assume_unique_for_key(nonce.0);
        self.key
            .open_in_place(nonce, aead::Aad::from(header), payload)
            .map(|plain| &*plain)
            .map_err(|_| Error::DecryptError)
    }
}

impl PacketKey for Packet {
    fn encrypt_in_place(
        &self,
        pn: u64,
        header: &[u8],
        payload: &mut [u8],
    ) -> Result<quic::Tag, Error> {
        self.seal(Nonce::new(&self.iv, pn), header, payload)
    }

    fn encrypt_in_place_for_path(
        &self,
        path: u32,
        pn: u64,
        header: &[u8],
        payload: &mut [u8],
    ) -> Result<quic::Tag, Error> {
        self.seal(Nonce::for_path(path, &self.iv, pn), header, payload)
    }

    fn decrypt_in_place<'a>(
        &self,
        pn: u64,
        header: &[u8],
        payload: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        self.open(Nonce::new(&self.iv, pn), header, payload)
    }

    fn decrypt_in_place_for_path<'a>(
        &self,
        path: u32,
        pn: u64,
        header: &[u8],
        payload: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        self.open(Nonce::for_path(path, &self.iv, pn), header, payload)
    }

    fn tag_len(&self) -> usize {
        self.suite.packet.tag_len()
    }

    fn confidentiality_limit(&self) -> u64 {
        self.suite.confidentiality_limit
    }

    fn integrity_limit(&self) -> u64 {
        self.suite.integrity_limit
    }
}

struct Header(aead::quic::HeaderProtectionKey);

impl Header {
    /// Header protection (RFC 9001, section 5.4.1), put on or taken off.
    fn mask(
        &self,
        sample: &[u8],
        first: &mut u8,
        pn: &mut [u8],
        taking_off: bool,
    ) -> Result<(), Error> {
        let mask = self
            .0
            .new_mask(sample)
            .map_err(|_| Error::General("sample of invalid length".into()))?;
        let (first_mask, pn_mask) = mask.split_first().expect("five bytes");
        if pn.len() > pn_mask.len() {
            return Err(Error::General("packet number too long".into()));
        }
        // Four bits of a long header's first byte are masked, five of a
        // short one's; the packet number's length is among them.
        let bits = if *first & 0x80 != 0 { 0x0f } else { 0x1f };
        let masked = *first ^ (first_mask & bits);
        let plain = if taking_off { masked } else { *first };
        let pn_len = usize::from(plain & 0x03) + 1;
        *first = masked;
        for (b, m) in pn.iter_mut().zip(pn_mask).take(pn_len) {
            *b ^= m;
        }
        Ok(())
    }
}

impl HeaderProtectionKey for Header {
    fn encrypt_in_place(&self, sample: &[u8], first: &mut u8, pn: &mut [u8]) -> Result<(), Error> {
        self.mask(sample, first, pn, false)
    }

    fn decrypt_in_place(&self, sample: &[u8], first: &mut u8, pn: &mut [u8]) -> Result<(), Error> {
        self.mask(sample, first, pn, true)
    }

    fn sample_len(&self) -> usize {
        self.0.algorithm().sample_len()
    }
}

/// What a packet key was made of.
#[derive(Clone)]
struct RawPacket(Secret<MAX_KEY>, Secret<IV>);

/// What a connection's 1-RTT keys were made of, and those of the next key
/// phase, once there are any.
#[derive(Clone)]
pub struct Raw {
    suite: &'static Suite,
    local: RawPacket,
    remote: RawPacket,
    local_header: Secret<MAX_KEY>,
    remote_header: Secret<MAX_KEY>,
    next: Option<(RawPacket, RawPacket)>,
}

/// The secrets of `key`, if it was just made here.
fn raw_packet(key: &dyn PacketKey) -> Option<RawPacket> {
    let at = address(key);
    MADE.with_borrow(|made| {
        made.iter().rev().find_map(|m| match m {
            Made::Packet(a, k, iv) if *a == at => Some(RawPacket(k.clone(), iv.clone())),
            _ => None,
        })
    })
}

fn raw_header(key: &dyn HeaderProtectionKey) -> Option<Secret<MAX_KEY>> {
    let at = address(key);
    MADE.with_borrow(|made| {
        made.iter().rev().find_map(|m| match m {
            Made::Header(a, k) if *a == at => Some(k.clone()),
            _ => None,
        })
    })
}

impl Raw {
    /// What `keys`, just made by `suite`, were made of; `None` for keys of
    /// another maker.
    pub fn of(suite: Option<SupportedCipherSuite>, keys: &Keys) -> Option<Box<Raw>> {
        let raw = Raw {
            suite: SUITES[index(suite?.suite())?],
            local: raw_packet(&*keys.local.packet)?,
            remote: raw_packet(&*keys.remote.packet)?,
            local_header: raw_header(&*keys.local.header)?,
            remote_header: raw_header(&*keys.remote.header)?,
            next: None,
        };
        forget_made();
        Some(Box::new(raw))
    }

    /// The next key phase's keys were just made: `raw`, if they are to be
    /// made again, has what of.
    pub fn next_made(raw: Option<&mut Raw>, keys: &PacketKeySet) {
        if let Some(raw) = raw {
            raw.next = raw_packet(&*keys.local).zip(raw_packet(&*keys.remote));
        }
        forget_made();
    }

    /// The next key phase began.
    pub fn update(&mut self) {
        if let Some((local, remote)) = self.next.take() {
            self.local = local;
            self.remote = remote;
        }
    }

    /// Whether it says what the next key phase's keys were made of.
    pub fn has_next(&self) -> bool {
        self.next.is_some()
    }

    /// The keys, made again: those in use, and the next phase's if they were
    /// made.
    pub fn keys(self) -> Again {
        let len = self.suite.packet.key_len();
        let packet = |p: &RawPacket| self.suite.packet(&p.0 .0[..len], Iv::from(p.1 .0));
        let header = |h: &Secret<MAX_KEY>| self.suite.header(&h.0[..len]);
        let next = self.next.as_ref().map(|(l, r)| (packet(l), packet(r)));
        Again {
            local: (header(&self.local_header), packet(&self.local)),
            remote: (header(&self.remote_header), packet(&self.remote)),
            next,
            raw: self,
        }
    }

    /// The secrets, one after the other, for [`Raw::from_bytes`].
    pub fn to_bytes(&self, out: &mut Vec<u8>) {
        let len = self.suite.packet.key_len();
        let packets = |of: [&RawPacket; 2], out: &mut Vec<u8>| {
            for p in of {
                out.extend_from_slice(&p.0 .0[..len]);
                out.extend_from_slice(&p.1 .0);
            }
        };
        packets([&self.local, &self.remote], out);
        for h in [&self.local_header, &self.remote_header] {
            out.extend_from_slice(&h.0[..len]);
        }
        if let Some((local, remote)) = &self.next {
            packets([local, remote], out);
        }
    }

    /// The most bytes [`Raw::to_bytes`] writes.
    pub const MOST: usize = 6 * MAX_KEY + 4 * IV;

    pub fn suite(&self) -> &'static Suite {
        self.suite
    }

    /// The bytes [`Raw::to_bytes`] writes for a suite, with or without the
    /// next key phase.
    pub fn bytes_len(suite: &'static Suite, next: bool) -> usize {
        let packets = if next { 4 } else { 2 };
        (2 + packets) * suite.packet.key_len() + packets * IV
    }

    pub fn from_bytes(suite: &'static Suite, next: bool, bytes: &[u8]) -> Raw {
        let len = suite.packet.key_len();
        let mut rest = bytes;
        let mut take = |n: usize| {
            let (a, b) = rest.split_at(n);
            rest = b;
            a
        };
        fn packet<'a>(len: usize, take: &mut impl FnMut(usize) -> &'a [u8]) -> RawPacket {
            RawPacket(Secret::of(take(len)), Secret::of(take(IV)))
        }
        let (local, remote) = (packet(len, &mut take), packet(len, &mut take));
        let (local_header, remote_header) = (Secret::of(take(len)), Secret::of(take(len)));
        let next = next.then(|| (packet(len, &mut take), packet(len, &mut take)));
        Raw {
            suite,
            local,
            remote,
            next,
            local_header,
            remote_header,
        }
    }
}

/// A connection's 1-RTT keys made again after a rest ([`Raw::keys`]), and
/// those of the next key phase, with what they were made of: 3 KB in one
/// block, not in the seven that rustls has for them, so that it can go from
/// one connection to the next ([`giong::shelf::Spares`]).
pub struct Again {
    local: (Header, Packet),
    remote: (Header, Packet),
    next: Option<(Packet, Packet)>,
    raw: Raw,
}

impl Again {
    /// The keys apart, as they were before the first rest, for a key update.
    pub fn apart(self: Box<Self>) -> (Keys, Option<PacketKeySet>, Box<Raw>) {
        // A copy, so that what was here is wiped.
        let raw = Box::new(self.raw.clone());
        let direction = |(header, packet)| DirectionalKeys {
            header: Box::new(header),
            packet: Box::new(packet),
        };
        let keys = Keys {
            local: direction(self.local),
            remote: direction(self.remote),
        };
        let next = self.next.map(|(local, remote)| PacketKeySet {
            local: Box::new(local),
            remote: Box::new(remote),
        });
        (keys, next, raw)
    }

    pub fn raw(&self) -> &Raw {
        &self.raw
    }

    pub fn raw_mut(&mut self) -> &mut Raw {
        &mut self.raw
    }

    pub fn next_remote(&self) -> Option<&dyn PacketKey> {
        self.next.as_ref().map(|n| &n.1 as _)
    }
}

/// The keys of a packet number space.
pub enum SpaceKeys {
    /// As rustls handed them over.
    Made(Keys),
    /// 1-RTT keys, made again.
    Again(Box<Again>),
}

/// One direction's header protection and packet key.
pub type Pair<'a> = (&'a dyn HeaderProtectionKey, &'a dyn PacketKey);

/// The two of `keys`.
pub fn pair(keys: &DirectionalKeys) -> Pair<'_> {
    (&*keys.header, &*keys.packet)
}

impl SpaceKeys {
    pub fn local(&self) -> Pair<'_> {
        match self {
            SpaceKeys::Made(keys) => pair(&keys.local),
            SpaceKeys::Again(keys) => (&keys.local.0, &keys.local.1),
        }
    }

    pub fn remote(&self) -> Pair<'_> {
        match self {
            SpaceKeys::Made(keys) => pair(&keys.remote),
            SpaceKeys::Again(keys) => (&keys.remote.0, &keys.remote.1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::quic::Version;
    use rustls::Side;

    /// The keys of a client's Initial packets under `suite`, the only ones
    /// rustls makes outside a handshake; as good as any here.
    fn keys(suite: SupportedCipherSuite, side: Side) -> Keys {
        let t = suite.tls13().unwrap();
        Keys::initial(Version::V1, t, t.quic.unwrap(), b"01234567", side)
    }

    /// Packet 7 sealed with `keys`, its header protected.
    fn sealed(keys: &DirectionalKeys) -> Vec<u8> {
        let mut packet = vec![0x43, 1, 2, 3, 4, 0, 0, 0, 7];
        let mut payload = b"a payload of more than sixteen bytes".to_vec();
        let tag = keys.packet.encrypt_in_place(7, &packet, &mut payload);
        payload.extend_from_slice(tag.unwrap().as_ref());
        let (first, rest) = packet.split_first_mut().unwrap();
        let sample = &payload[..keys.header.sample_len()];
        let pn = &mut rest[4..];
        keys.header.encrypt_in_place(sample, first, pn).unwrap();
        packet.extend_from_slice(&payload);
        packet
    }

    fn opened(keys: &DirectionalKeys, mut packet: Vec<u8>) -> Option<Vec<u8>> {
        let (header, payload) = packet.split_at_mut(9);
        let (first, rest) = header.split_first_mut().unwrap();
        let sample = payload[..keys.header.sample_len()].to_vec();
        let pn = &mut rest[4..];
        keys.header.decrypt_in_place(&sample, first, pn).unwrap();
        let plain = keys.packet.decrypt_in_place(7, header, payload);
        plain.ok().map(<[u8]>::to_vec)
    }

    /// Keys made here protect packets as rustls' own do, bit for bit, in
    /// both directions, for every suite; and made again from their secrets,
    /// they still do.
    #[test]
    fn keys_are_those_of_rustls_before_and_after_a_rest() {
        let theirs = rustls::crypto::ring::default_provider().cipher_suites;
        let ours = suites(theirs.clone());
        let mut seen = 0;
        for (theirs, ours) in theirs.into_iter().zip(ours) {
            assert_eq!(theirs.suite(), ours.suite());
            if theirs.tls13().is_none() {
                continue;
            }
            seen += 1;
            let (a, b) = (keys(theirs, Side::Client), keys(theirs, Side::Server));
            assert!(Raw::of(Some(theirs), &a).is_none(), "made elsewhere");
            let made = keys(ours, Side::Client);
            let mut raw = Raw::of(Some(ours), &made).expect("made here");
            assert!(MADE.with_borrow(Vec::is_empty), "secrets left lying");
            assert!(Raw::of(Some(ours), &made).is_none(), "picked up once");
            assert!(!raw.has_next(), "not made yet");
            let mut bytes = Vec::new();
            raw.to_bytes(&mut bytes);
            assert_eq!(bytes.len(), Raw::bytes_len(raw.suite(), false));
            let block = Raw::from_bytes(raw.suite(), false, &bytes).keys();
            assert!(block.next_remote().is_none() && !block.raw().has_next());
            let (again, next_again, _) = Box::new(block).apart();
            assert!(next_again.is_none());
            assert_eq!(sealed(&again.local), sealed(&a.local));
            assert_eq!(sealed(&again.remote), sealed(&a.remote));
            // Any two packet keys do for the next phase's.
            let next = keys(ours, Side::Server);
            let next = PacketKeySet {
                local: next.local.packet,
                remote: next.remote.packet,
            };
            Raw::next_made(Some(&mut raw), &next);
            assert!(raw.has_next() && MADE.with_borrow(Vec::is_empty));

            bytes.clear();
            raw.to_bytes(&mut bytes);
            assert_eq!(bytes.len(), Raw::bytes_len(raw.suite(), true));
            let block = Raw::from_bytes(raw.suite(), true, &bytes).keys();
            let mut same = Vec::new();
            block.raw().to_bytes(&mut same);
            assert_eq!(same, bytes, "and what they were made of");
            let (again, next_again, raw_again) = Box::new(block).apart();
            let next_again = next_again.expect("made before");
            same.clear();
            raw_again.to_bytes(&mut same);
            assert_eq!(same, bytes);
            for k in [&made, &again] {
                assert_eq!(sealed(&k.local), sealed(&a.local));
                assert_eq!(sealed(&k.remote), sealed(&a.remote));
                assert!(opened(&b.remote, sealed(&k.local)).is_some());
                assert!(opened(&k.remote, sealed(&b.local)).is_some());
                assert_eq!(opened(&k.remote, sealed(&a.local)), None);
                let (ours, theirs) = (&k.local.packet, &a.local.packet);
                assert_eq!(ours.tag_len(), theirs.tag_len());
                assert_eq!(ours.confidentiality_limit(), theirs.confidentiality_limit());
                assert_eq!(ours.integrity_limit(), theirs.integrity_limit());
                let mut buf = [[0; 20]; 2];
                let tag = ours.encrypt_in_place_for_path(3, 7, b"h", &mut buf[0]);
                let same = theirs.encrypt_in_place_for_path(3, 7, b"h", &mut buf[1]);
                assert_eq!(tag.unwrap().as_ref(), same.unwrap().as_ref());
                assert_eq!(buf[0], buf[1]);
            }
            for (k, want) in [
                (&next_again.local, &b.local.packet),
                (&next_again.remote, &b.remote.packet),
            ] {
                let mut buf = [[0; 20]; 2];
                let tag = k.encrypt_in_place(1, b"h", &mut buf[0]).unwrap();
                let same = want.encrypt_in_place(1, b"h", &mut buf[1]).unwrap();
                assert_eq!((tag.as_ref(), buf[0]), (same.as_ref(), buf[1]));
            }
            // The update makes them the keys in use.
            raw.update();
            assert!(!raw.has_next());
            Raw::next_made(Some(&mut raw), &next);
            assert!(!raw.has_next(), "not just made");
        }
        assert_eq!(seen, 3);
    }

    /// Secrets nobody picks up are few and do not stay.
    #[test]
    fn secrets_left_behind_are_bounded() {
        let ours = suites(rustls::crypto::ring::default_provider().cipher_suites);
        let suite = ours.into_iter().find(|s| s.tls13().is_some()).unwrap();
        for _ in 0..3 {
            keys(suite, Side::Client);
        }
        assert_eq!(MADE.with_borrow(Vec::len), WAITING);
        forget_made();
        assert!(MADE.with_borrow(Vec::is_empty));
    }
}
