//! QUIC packets: headers (RFC 9000, section 17; RFC 9369 for version 2),
//! packet numbers, and protection applied in place in the buffer that goes
//! to or came from the socket (RFC 9001, section 5).
//!
//! Nothing here allocates or copies payload: a received packet is opened
//! inside the receive buffer, and a packet to send is written into the send
//! buffer (a GSO batch) and sealed there.

use rustls::quic::{DirectionalKeys, HeaderProtectionKey, PacketKey};

use super::varint;

/// QUIC version 1 (RFC 9000).
pub const V1: u32 = 1;
/// QUIC version 2 (RFC 9369).
pub const V2: u32 = 0x6b33_43cf;
/// The longest connection ID QUIC version 1 and 2 allow.
pub const MAX_CID: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Initial,
    ZeroRtt,
    Handshake,
    Retry,
    /// 1-RTT.
    Short,
    VersionNegotiation,
    /// A long header of a version this endpoint does not speak: answered
    /// with version negotiation.
    UnknownVersion,
}

/// A parsed header. Fields after the packet number offset are still
/// protected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header<'a> {
    pub kind: Kind,
    /// 0 for a short header.
    pub version: u32,
    pub dcid: &'a [u8],
    /// Empty for a short header.
    pub scid: &'a [u8],
    /// Initial: the address validation token. Retry: the retry token.
    pub token: &'a [u8],
    /// Where the packet number starts (for Retry, version negotiation and
    /// unknown versions: where the header ends).
    pub pn_offset: usize,
    /// Bytes of this packet in the datagram; coalesced packets follow.
    pub len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Ends before the header does.
    Truncated,
    /// A connection ID longer than 20 bytes in a version 1 or 2 packet.
    CidTooLong,
    /// The Length field runs past the datagram, or is too short for a
    /// packet number and sample.
    Length,
    /// The sample for header protection is not there.
    NoSample,
    /// Header protection or decryption failed: not for these keys, or
    /// tampered with.
    Crypto,
}

fn long_kind(version: u32, bits: u8) -> Kind {
    match (version, bits) {
        (V2, 1) | (V1, 0) => Kind::Initial,
        (V2, 2) | (V1, 1) => Kind::ZeroRtt,
        (V2, 3) | (V1, 2) => Kind::Handshake,
        _ => Kind::Retry,
    }
}

fn long_bits(version: u32, kind: Kind) -> u8 {
    let v1 = match kind {
        Kind::Initial => 0,
        Kind::ZeroRtt => 1,
        Kind::Handshake => 2,
        _ => 3,
    };
    if version == V2 {
        (v1 + 1) & 3
    } else {
        v1
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let s = self
            .buf
            .get(self.at..self.at.checked_add(n).ok_or(Error::Truncated)?)
            .ok_or(Error::Truncated)?;
        self.at += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }
    fn varint(&mut self) -> Result<u64, Error> {
        let (v, n) =
            varint::decode(&self.buf[self.at.min(self.buf.len())..]).ok_or(Error::Truncated)?;
        self.at += n;
        Ok(v)
    }
}

/// Parses the header of the first packet in `datagram`. `local_cid_len` is
/// the length of the connection IDs this endpoint issues (short headers do
/// not carry it). The fixed bit (0x40) may be clear: our transport
/// parameters say so (RFC 9287), and a client that remembers them clears it
/// from its first packet on.
pub fn parse(datagram: &[u8], local_cid_len: usize) -> Result<Header<'_>, Error> {
    let mut r = Reader {
        buf: datagram,
        at: 0,
    };
    let first = r.u8()?;
    if first & 0x80 == 0 {
        let dcid = r.take(local_cid_len)?;
        return Ok(Header {
            kind: Kind::Short,
            version: 0,
            dcid,
            scid: &[],
            token: &[],
            pn_offset: r.at,
            len: datagram.len(),
        });
    }
    let version = u32::from_be_bytes(r.take(4)?.try_into().expect("four bytes"));
    let dcid_len = usize::from(r.u8()?);
    let dcid = r.take(dcid_len)?;
    let scid_len = usize::from(r.u8()?);
    let scid = r.take(scid_len)?;
    let mut h = Header {
        kind: Kind::UnknownVersion,
        version,
        dcid,
        scid,
        token: &[],
        pn_offset: r.at,
        len: datagram.len(),
    };
    if version == 0 {
        h.kind = Kind::VersionNegotiation;
        return Ok(h);
    }
    if version != V1 && version != V2 {
        return Ok(h);
    }
    if dcid_len > MAX_CID || scid_len > MAX_CID {
        return Err(Error::CidTooLong);
    }
    h.kind = long_kind(version, (first >> 4) & 3);
    if h.kind == Kind::Retry {
        // Retry token, then a 16-byte integrity tag.
        let rest = datagram.len() - r.at;
        h.token = r.take(rest.checked_sub(16).ok_or(Error::Truncated)?)?;
        h.pn_offset = r.at;
        return Ok(h);
    }
    if h.kind == Kind::Initial {
        let n = usize::try_from(r.varint()?).map_err(|_| Error::Length)?;
        h.token = r.take(n)?;
    }
    let length = usize::try_from(r.varint()?).map_err(|_| Error::Length)?;
    h.pn_offset = r.at;
    // A packet number (1-4 bytes) and a 16-byte sample must fit.
    if length < 4 + 16 - 4 || length > datagram.len() - r.at {
        return Err(Error::Length);
    }
    h.len = r.at + length;
    Ok(h)
}

/// The full packet number from its truncated form (RFC 9000, appendix A.3).
pub fn decode_pn(largest: Option<u64>, truncated: u64, bits: u32) -> u64 {
    let expected = largest.map_or(0, |l| l + 1);
    let win = 1u64 << bits;
    let hwin = win / 2;
    let mask = win - 1;
    let candidate = (expected & !mask) | truncated;
    if candidate + hwin <= expected && candidate < (1 << 62) - win {
        candidate + win
    } else if candidate > expected + hwin && candidate >= win {
        candidate - win
    } else {
        candidate
    }
}

/// Bytes needed to send packet number `pn` when the peer has acknowledged
/// up to `largest_acked` (RFC 9000, appendix A.2).
pub fn pn_len(pn: u64, largest_acked: Option<u64>) -> usize {
    let unacked = match largest_acked {
        Some(l) => pn - l,
        None => pn + 1,
    };
    let bits = 64 - unacked.leading_zeros() + 1;
    (bits.div_ceil(8) as usize).clamp(1, 4)
}

/// Removes header protection and decrypts the packet `h` describes, in
/// place in `datagram`. Returns the packet number and the range of the
/// plaintext payload within `datagram`.
pub fn open(
    datagram: &mut [u8],
    h: &Header<'_>,
    hp: &dyn HeaderProtectionKey,
    key: &dyn PacketKey,
    largest: Option<u64>,
) -> Result<(u64, std::ops::Range<usize>), Error> {
    let u = unprotect(datagram, h, hp, largest)?;
    Ok((u.pn, decrypt(datagram, h, &u, key)?))
}

/// A packet whose header protection is removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unprotected {
    pub pn: u64,
    pub pn_len: usize,
    /// The first byte, unmasked: for a short header, bit 0x04 is the key
    /// phase (RFC 9001, 6).
    pub first: u8,
}

/// Removes header protection in place: the first step of [`open`], apart
/// so that the key phase can pick the packet key.
pub fn unprotect(
    datagram: &mut [u8],
    h: &Header<'_>,
    hp: &dyn HeaderProtectionKey,
    largest: Option<u64>,
) -> Result<Unprotected, Error> {
    let packet = datagram.get_mut(..h.len).ok_or(Error::Length)?;
    let pn_at = h.pn_offset;
    let sample_at = pn_at + 4;
    let sample_len = hp.sample_len();
    if packet.len() < sample_at + sample_len {
        return Err(Error::NoSample);
    }
    let (head, rest) = packet.split_at_mut(sample_at);
    let sample = &rest[..sample_len];
    let (first, after_first) = head.split_at_mut(1);
    hp.decrypt_in_place(sample, &mut first[0], &mut after_first[pn_at - 1..])
        .map_err(|_| Error::Crypto)?;
    let len = usize::from(packet[0] & 3) + 1;
    let truncated = packet[pn_at..pn_at + len]
        .iter()
        .fold(0u64, |a, &b| (a << 8) | u64::from(b));
    Ok(Unprotected {
        pn: decode_pn(largest, truncated, 8 * len as u32),
        pn_len: len,
        first: packet[0],
    })
}

/// Decrypts a packet [`unprotect`] prepared, in place: the range of the
/// plaintext payload within `datagram`.
pub fn decrypt(
    datagram: &mut [u8],
    h: &Header<'_>,
    u: &Unprotected,
    key: &dyn PacketKey,
) -> Result<std::ops::Range<usize>, Error> {
    let packet = datagram.get_mut(..h.len).ok_or(Error::Length)?;
    let start = h.pn_offset + u.pn_len;
    let (header, payload) = packet.split_at_mut(start);
    let plain = key
        .decrypt_in_place(u.pn, header, payload)
        .map_err(|_| Error::Crypto)?
        .len();
    Ok(start..start + plain)
}

/// Writes a long header for `kind` into `out` with room for a payload of
/// `payload_len` bytes (the frames, not counting the tag) and returns
/// `(header_len, pn_offset)`. The packet number is written in `pn_len`
/// bytes; the reserved bits are zero.
#[allow(clippy::too_many_arguments)]
pub fn write_long(
    out: &mut [u8],
    kind: Kind,
    version: u32,
    dcid: &[u8],
    scid: &[u8],
    token: &[u8],
    pn: u64,
    pn_len: usize,
    payload_len: usize,
    tag_len: usize,
) -> Option<(usize, usize)> {
    let mut at = 0;
    let mut put = |b: &[u8]| -> Option<()> {
        out.get_mut(at..at + b.len())?.copy_from_slice(b);
        at += b.len();
        Some(())
    };
    let first = 0xc0 | (long_bits(version, kind) << 4) | (pn_len as u8 - 1);
    put(&[first])?;
    put(&version.to_be_bytes())?;
    put(&[dcid.len() as u8])?;
    put(dcid)?;
    put(&[scid.len() as u8])?;
    put(scid)?;
    let mut tmp = [0u8; 8];
    if kind == Kind::Initial {
        let n = varint::encode(token.len() as u64, &mut tmp)?;
        put(&tmp[..n])?;
        put(token)?;
    }
    // Length covers the packet number, payload and tag. Always 2 bytes so
    // the header size does not depend on the payload (datagrams up to
    // 16383 bytes).
    let length = (pn_len + payload_len + tag_len) as u64;
    if length > 16_383 {
        return None;
    }
    put(&(0x4000 | length as u16).to_be_bytes())?;
    put(&pn.to_be_bytes()[8 - pn_len..])?;
    let end = at;
    Some((end, end - pn_len))
}

/// The key and nonce of the Retry integrity tag, QUIC v1 (RFC 9001, 5.8).
const RETRY_KEY_V1: [u8; 16] = [
    0xbe, 0x0c, 0x69, 0x0b, 0x9f, 0x66, 0x57, 0x5a, 0x1d, 0x76, 0x6b, 0x54, 0xe3, 0x68, 0xc8, 0x4e,
];
const RETRY_NONCE_V1: [u8; 12] = [
    0x46, 0x15, 0x99, 0xd3, 0x5d, 0x63, 0x2b, 0xf2, 0x23, 0x98, 0x25, 0xbb,
];

/// The integrity tag of a Retry packet (`packet`, without its tag) sent
/// to a client whose first Initial went to `odcid` (RFC 9001, 5.8).
pub fn retry_tag(odcid: &[u8], packet: &[u8]) -> [u8; 16] {
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_128_GCM};
    let mut pseudo = Vec::with_capacity(1 + odcid.len() + packet.len());
    pseudo.push(odcid.len() as u8);
    pseudo.extend_from_slice(odcid);
    pseudo.extend_from_slice(packet);
    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &RETRY_KEY_V1).expect("16 bytes"));
    let tag = key
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(RETRY_NONCE_V1),
            Aad::from(&pseudo[..]),
            &mut [],
        )
        .expect("an empty plaintext");
    let mut out = [0; 16];
    out.copy_from_slice(tag.as_ref());
    out
}

/// Whether `datagram`, a Retry packet, carries the right integrity tag for
/// a client whose first Initial went to `odcid`.
pub fn retry_is_valid(odcid: &[u8], datagram: &[u8]) -> bool {
    let Some(at) = datagram.len().checked_sub(16) else {
        return false;
    };
    retry_tag(odcid, &datagram[..at])[..] == datagram[at..]
}

/// Writes a Retry packet (RFC 9000, 17.2.5) into `out` and returns its
/// length: it sends the client to `scid` with `token`, for its first
/// Initial that went to `odcid`.
pub fn write_retry(
    out: &mut [u8],
    dcid: &[u8],
    scid: &[u8],
    odcid: &[u8],
    token: &[u8],
) -> Option<usize> {
    let len = 1 + 4 + 1 + dcid.len() + 1 + scid.len() + token.len() + 16;
    let out = out.get_mut(..len)?;
    // The four low bits are unused: zero.
    out[0] = 0xc0 | (long_bits(V1, Kind::Retry) << 4);
    out[1..5].copy_from_slice(&V1.to_be_bytes());
    let mut at = 5;
    for b in [dcid, scid] {
        out[at] = b.len() as u8;
        out[at + 1..at + 1 + b.len()].copy_from_slice(b);
        at += 1 + b.len();
    }
    out[at..at + token.len()].copy_from_slice(token);
    at += token.len();
    let tag = retry_tag(odcid, &out[..at]);
    out[at..].copy_from_slice(&tag);
    Some(len)
}

/// Writes a Version Negotiation packet (RFC 9000, 17.2.1) answering a
/// packet from `scid` to `dcid` (the IDs of the packet answered, swapped
/// here) and returns its length. `random` fills the unused bits but the one
/// that is the fixed bit elsewhere, which is set.
pub fn write_version_negotiation(
    out: &mut [u8],
    dcid: &[u8],
    scid: &[u8],
    versions: &[u32],
    random: u8,
) -> Option<usize> {
    let len = 1 + 4 + 1 + scid.len() + 1 + dcid.len() + 4 * versions.len();
    let out = out.get_mut(..len)?;
    out[0] = 0xc0 | (random & 0x3f);
    out[1..5].fill(0);
    let mut at = 5;
    // Its Destination is the answered packet's Source, and back.
    for b in [scid, dcid] {
        out[at] = b.len() as u8;
        out[at + 1..at + 1 + b.len()].copy_from_slice(b);
        at += 1 + b.len();
    }
    for v in versions {
        out[at..at + 4].copy_from_slice(&v.to_be_bytes());
        at += 4;
    }
    Some(len)
}

/// The versions a Version Negotiation packet lists; `None` if the list
/// is empty or not whole (RFC 9000, 17.2.1).
pub fn negotiated_versions(datagram: &[u8], h: &Header<'_>) -> Option<Vec<u32>> {
    let list = datagram.get(h.pn_offset..)?;
    if list.is_empty() || list.len() % 4 != 0 {
        return None;
    }
    Some(
        list.chunks_exact(4)
            .map(|c| u32::from_be_bytes(c.try_into().expect("four bytes")))
            .collect(),
    )
}

/// The smallest stateless reset (RFC 9000, 10.3): it must look like a
/// short-header packet with a 1-byte ID and a 4-byte packet number.
pub const MIN_STATELESS_RESET: usize = 21;

/// Writes a stateless reset (RFC 9000, 10.3) of `len` bytes (at least
/// [`MIN_STATELESS_RESET`]) with `token` at its end and `random` bytes
/// before it, and returns its length. Send it smaller than the packet
/// that prompted it, so two endpoints cannot keep resetting each other.
pub fn write_stateless_reset(
    out: &mut [u8],
    len: usize,
    token: &[u8; 16],
    random: &[u8],
) -> Option<usize> {
    if len < MIN_STATELESS_RESET || random.len() < len - 16 {
        return None;
    }
    let out = out.get_mut(..len)?;
    out[..len - 16].copy_from_slice(&random[..len - 16]);
    // A short header: form bit 0, fixed bit 1.
    out[0] = (out[0] & 0x3f) | 0x40;
    out[len - 16..].copy_from_slice(token);
    Some(len)
}

/// Writes a short (1-RTT) header into `out`: `(header_len, pn_offset)`.
/// The spin bit and the reserved bits are zero.
pub fn write_short(
    out: &mut [u8],
    dcid: &[u8],
    key_phase: bool,
    pn: u64,
    pn_len: usize,
) -> Option<(usize, usize)> {
    let len = 1 + dcid.len() + pn_len;
    let out = out.get_mut(..len)?;
    out[0] = 0x40 | (u8::from(key_phase) << 2) | (pn_len as u8 - 1);
    out[1..1 + dcid.len()].copy_from_slice(dcid);
    out[1 + dcid.len()..].copy_from_slice(&pn.to_be_bytes()[8 - pn_len..]);
    Some((len, 1 + dcid.len()))
}

/// Bytes of the long header [`write_long`] writes.
pub fn long_header_len(kind: Kind, dcid: usize, scid: usize, token: usize, pn_len: usize) -> usize {
    let token_field = if kind == Kind::Initial {
        varint::size(token as u64).unwrap_or(8) + token
    } else {
        0
    };
    1 + 4 + 1 + dcid + 1 + scid + token_field + 2 + pn_len
}

/// One direction's header protection and packet key.
pub type Pair<'a> = (&'a dyn HeaderProtectionKey, &'a dyn PacketKey);

/// The two of `keys`.
pub fn pair(keys: &DirectionalKeys) -> Pair<'_> {
    (&*keys.header, &*keys.packet)
}

/// Encrypts the payload and adds header protection, in place. `packet`
/// holds the header (ending with the packet number at `pn_offset`), the
/// plaintext payload, and room for the tag at its end.
pub fn seal(
    packet: &mut [u8],
    pn_offset: usize,
    pn: u64,
    (hp, key): Pair<'_>,
) -> Result<(), Error> {
    let tag_len = key.tag_len();
    let pn_len = usize::from(packet[0] & 3) + 1;
    let header_len = pn_offset + pn_len;
    let end = packet
        .len()
        .checked_sub(tag_len)
        .filter(|&e| e >= header_len)
        .ok_or(Error::Length)?;
    let (header, rest) = packet.split_at_mut(header_len);
    let tag = key
        .encrypt_in_place(pn, header, &mut rest[..end - header_len])
        .map_err(|_| Error::Crypto)?;
    packet[end..].copy_from_slice(tag.as_ref());
    let sample_at = pn_offset + 4;
    let sample_len = hp.sample_len();
    if packet.len() < sample_at + sample_len {
        return Err(Error::NoSample);
    }
    let (head, rest) = packet.split_at_mut(sample_at);
    let (first, after_first) = head.split_at_mut(1);
    hp.encrypt_in_place(
        &rest[..sample_len],
        &mut first[0],
        &mut after_first[pn_offset - 1..pn_offset - 1 + pn_len],
    )
    .map_err(|_| Error::Crypto)
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_negotiation_round_trips() {
        let mut out = [0; 64];
        let n = write_version_negotiation(&mut out, &[1; 8], &[2; 4], &[V1, 0x1a2a_3a4a], 0xff)
            .unwrap();
        let h = parse(&out[..n], 4).unwrap();
        assert_eq!(h.kind, Kind::VersionNegotiation);
        assert_eq!((h.dcid, h.scid), (&[2; 4][..], &[1; 8][..]));
        assert_eq!(
            negotiated_versions(&out[..n], &h),
            Some(vec![V1, 0x1a2a_3a4a])
        );
        assert_eq!(
            negotiated_versions(&out[..n - 1], &parse(&out[..n - 1], 4).unwrap()),
            None
        );
        assert_eq!(
            negotiated_versions(&out[..n - 8], &parse(&out[..n - 8], 4).unwrap()),
            None
        );
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn retry_matches_rfc_9001_a4() {
        let odcid = [0x83, 0x94, 0xc8, 0xf0, 0x3e, 0x51, 0x57, 0x08];
        let want = hex("ff000000010008f067a5502a4262b5746f6b656e04a265ba2eff4d829058fb3f0f2496ba");
        assert!(retry_is_valid(&odcid, &want));
        let h = parse(&want, 0).unwrap();
        assert_eq!(h.kind, Kind::Retry);
        assert_eq!(h.token, b"token");
        let mut out = [0; 64];
        let n = write_retry(&mut out, h.dcid, h.scid, &odcid, h.token).unwrap();
        // The unused bits differ (the RFC's are 0xf); the tag covers them.
        assert_eq!(out[1..n - 16], want[1..want.len() - 16]);
        assert!(retry_is_valid(&odcid, &out[..n]));
        assert!(!retry_is_valid(&[1; 8], &out[..n]));
        out[7] ^= 1;
        assert!(!retry_is_valid(&odcid, &out[..n]));
    }

    use rustls::quic::{Keys, Version};
    use rustls::Side;

    use super::*;

    fn initial_keys(version: Version, side: Side) -> Keys {
        let suite = rustls::crypto::ring::default_provider()
            .cipher_suites
            .iter()
            .find_map(|s| match s {
                rustls::SupportedCipherSuite::Tls13(t)
                    if t.common.suite == rustls::CipherSuite::TLS13_AES_128_GCM_SHA256 =>
                {
                    Some(*t)
                }
                _ => None,
            })
            .unwrap();
        Keys::initial(
            version,
            suite,
            suite.quic.unwrap(),
            &[0x83, 0x94, 0xc8, 0xf0, 0x3e, 0x51, 0x57, 0x08],
            side,
        )
    }

    /// The server's Initial packet of RFC 9369, appendix A.3 (QUIC
    /// version 2), as rustls tests it: the header written by `write_long`
    /// and sealed in place by `seal` comes out byte for byte, and `parse`
    /// and `open` give the ServerHello back.
    #[test]
    fn rfc_9369_server_initial() {
        let payload: [u8; 99] = [
            0x02, 0x00, 0x00, 0x00, 0x00, 0x06, 0x00, 0x40, 0x5a, 0x02, 0x00, 0x00, 0x56, 0x03,
            0x03, 0xee, 0xfc, 0xe7, 0xf7, 0xb3, 0x7b, 0xa1, 0xd1, 0x63, 0x2e, 0x96, 0x67, 0x78,
            0x25, 0xdd, 0xf7, 0x39, 0x88, 0xcf, 0xc7, 0x98, 0x25, 0xdf, 0x56, 0x6d, 0xc5, 0x43,
            0x0b, 0x9a, 0x04, 0x5a, 0x12, 0x00, 0x13, 0x01, 0x00, 0x00, 0x2e, 0x00, 0x33, 0x00,
            0x24, 0x00, 0x1d, 0x00, 0x20, 0x9d, 0x3c, 0x94, 0x0d, 0x89, 0x69, 0x0b, 0x84, 0xd0,
            0x8a, 0x60, 0x99, 0x3c, 0x14, 0x4e, 0xca, 0x68, 0x4d, 0x10, 0x81, 0x28, 0x7c, 0x83,
            0x4d, 0x53, 0x11, 0xbc, 0xf3, 0x2b, 0xb9, 0xda, 0x1a, 0x00, 0x2b, 0x00, 0x02, 0x03,
            0x04,
        ];
        let expected: [u8; 135] = [
            0xdc, 0x6b, 0x33, 0x43, 0xcf, 0x00, 0x08, 0xf0, 0x67, 0xa5, 0x50, 0x2a, 0x42, 0x62,
            0xb5, 0x00, 0x40, 0x75, 0xd9, 0x2f, 0xaa, 0xf1, 0x6f, 0x05, 0xd8, 0xa4, 0x39, 0x8c,
            0x47, 0x08, 0x96, 0x98, 0xba, 0xee, 0xa2, 0x6b, 0x91, 0xeb, 0x76, 0x1d, 0x9b, 0x89,
            0x23, 0x7b, 0xbf, 0x87, 0x26, 0x30, 0x17, 0x91, 0x53, 0x58, 0x23, 0x00, 0x35, 0xf7,
            0xfd, 0x39, 0x45, 0xd8, 0x89, 0x65, 0xcf, 0x17, 0xf9, 0xaf, 0x6e, 0x16, 0x88, 0x6c,
            0x61, 0xbf, 0xc7, 0x03, 0x10, 0x6f, 0xba, 0xf3, 0xcb, 0x4c, 0xfa, 0x52, 0x38, 0x2d,
            0xd1, 0x6a, 0x39, 0x3e, 0x42, 0x75, 0x75, 0x07, 0x69, 0x80, 0x75, 0xb2, 0xc9, 0x84,
            0xc7, 0x07, 0xf0, 0xa0, 0x81, 0x2d, 0x8c, 0xd5, 0xa6, 0x88, 0x1e, 0xaf, 0x21, 0xce,
            0xda, 0x98, 0xf4, 0xbd, 0x23, 0xf6, 0xfe, 0x1a, 0x3e, 0x2c, 0x43, 0xed, 0xd9, 0xce,
            0x7c, 0xa8, 0x4b, 0xed, 0x85, 0x21, 0xe2, 0xe1, 0x40,
        ];
        let scid = [0xf0, 0x67, 0xa5, 0x50, 0x2a, 0x42, 0x62, 0xb5];
        let server = initial_keys(Version::V2, Side::Server);
        let mut buf = [0u8; 135];
        let (hlen, pn_offset) = write_long(
            &mut buf,
            Kind::Initial,
            V2,
            &[],
            &scid,
            &[],
            1,
            2,
            payload.len(),
            16,
        )
        .unwrap();
        assert_eq!(hlen, 20);
        buf[hlen..hlen + payload.len()].copy_from_slice(&payload);
        seal(&mut buf, pn_offset, 1, pair(&server.local)).unwrap();
        assert_eq!(buf, expected);

        let client = initial_keys(Version::V2, Side::Client);
        let mut rx = expected;
        let h = parse(&rx, 8).unwrap();
        assert_eq!(
            (h.kind, h.version, h.dcid, h.scid, h.len),
            (Kind::Initial, V2, &[][..], &scid[..], 135)
        );
        let h = Header {
            dcid: &[],
            scid: &[],
            token: &[],
            ..h
        };
        let (pn, range) = open(
            &mut rx,
            &h,
            &*client.remote.header,
            &*client.remote.packet,
            None,
        )
        .unwrap();
        assert_eq!(pn, 1);
        assert_eq!(&rx[range], &payload[..]);

        // One flipped bit anywhere fails authentication.
        let mut bad = expected;
        bad[60] ^= 1;
        let h2 = parse(&bad, 8).unwrap();
        let h2 = Header {
            dcid: &[],
            scid: &[],
            token: &[],
            ..h2
        };
        assert_eq!(
            open(
                &mut bad,
                &h2,
                &*client.remote.header,
                &*client.remote.packet,
                None
            ),
            Err(Error::Crypto)
        );
    }

    /// RFC 9000, appendix A.3.
    #[test]
    fn packet_number_decoding() {
        assert_eq!(decode_pn(Some(0xa82f30ea), 0x9b32, 16), 0xa82f9b32);
        assert_eq!(decode_pn(None, 0, 8), 0);
        assert_eq!(decode_pn(Some(255), 0, 8), 256);
        assert_eq!(decode_pn(Some(0xabe8b3), 0xac5c02 & 0xffff, 16), 0xac5c02);
    }

    /// RFC 9000, appendix A.2.
    #[test]
    fn packet_number_length() {
        assert_eq!(pn_len(0xac5c02, Some(0xabe8b3)), 2);
        assert_eq!(pn_len(0xace8fe, Some(0xabe8b3)), 3);
        assert_eq!(pn_len(0, None), 1);
    }

    #[test]
    fn malformed_headers_are_refused() {
        assert_eq!(parse(&[], 8), Err(Error::Truncated));
        assert_eq!(parse(&[0x40, 1, 2], 8), Err(Error::Truncated));
        // Initial with a 21-byte destination ID.
        let mut p = vec![0xc0, 0, 0, 0, 1, 21];
        p.extend([0; 21]);
        p.extend([0, 0, 0x40, 0x20]);
        p.resize(100, 0);
        assert_eq!(parse(&p, 8), Err(Error::CidTooLong));
        // Length past the end.
        let p = [0xc0, 0, 0, 0, 1, 0, 0, 0, 0x44, 0x00, 0, 0, 0, 0];
        assert_eq!(parse(&p, 8), Err(Error::Length));
        // Version negotiation and an unknown version parse without a length.
        let vn = [0x80, 0, 0, 0, 0, 1, 7, 1, 9, 0, 0, 0, 1];
        assert_eq!(parse(&vn, 8).unwrap().kind, Kind::VersionNegotiation);
        let unk = [0xc0, 0x0a, 0x0a, 0x0a, 0x0a, 0, 0];
        assert_eq!(parse(&unk, 8).unwrap().kind, Kind::UnknownVersion);
    }
}
