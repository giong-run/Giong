//! The frame format of RFC 6455 (section 5.2): parsing a frame's head,
//! writing one, masking.

/// Opcodes (RFC 6455, section 5.2).
pub(crate) const CONTINUATION: u8 = 0x0;
pub(crate) const TEXT: u8 = 0x1;
pub(crate) const BINARY: u8 = 0x2;
pub(crate) const CLOSE: u8 = 0x8;
pub(crate) const PING: u8 = 0x9;
pub(crate) const PONG: u8 = 0xa;

/// The longest head: 2 bytes, an 8-byte length and a 4-byte mask.
pub(crate) const MAX_HEAD: usize = 14;

/// The longest payload of a control frame.
pub(crate) const MAX_CONTROL: usize = 125;

/// A frame's head, parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Head {
    pub(crate) fin: bool,
    /// RSV1: the message is compressed (permessage-deflate).
    pub(crate) rsv1: bool,
    pub(crate) opcode: u8,
    pub(crate) mask: Option<[u8; 4]>,
    pub(crate) len: u64,
    /// Bytes the head took.
    pub(crate) size: usize,
}

/// Why a head is refused. Each is a protocol error (close code 1002).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bad {
    /// RSV2 or RSV3 set, or RSV1 without an extension that uses it.
    Reserved,
    /// An opcode RFC 6455 does not define.
    Opcode,
    /// A control frame with FIN clear or a payload over 125 bytes.
    Control,
    /// A frame from a client without a mask, or from a server with one.
    Mask,
    /// A 64-bit length with its top bit set.
    Length,
}

impl Bad {
    pub(crate) fn detail(self) -> &'static str {
        match self {
            Bad::Reserved => "a frame has a reserved bit set that no extension uses",
            Bad::Opcode => "a frame has an opcode RFC 6455 does not define",
            Bad::Control => "a control frame is fragmented or its payload is longer than 125 bytes",
            Bad::Mask => {
                "a frame's mask bit is wrong for its direction (clients mask, servers do not)"
            }
            Bad::Length => "a frame's 64-bit length has its top bit set",
        }
    }
}

/// Parses the head at the start of `buf`: `Ok(None)` while more bytes are
/// needed. `masked` is whether frames from the peer must be masked (the
/// peer is a client), `rsv1` whether RSV1 may be set (permessage-deflate
/// was agreed).
pub(crate) fn parse_head(buf: &[u8], masked: bool, rsv1: bool) -> Result<Option<Head>, Bad> {
    let (Some(&b0), Some(&b1)) = (buf.first(), buf.get(1)) else {
        return Ok(None);
    };
    let fin = b0 & 0x80 != 0;
    let r1 = b0 & 0x40 != 0;
    let opcode = b0 & 0x0f;
    if b0 & 0x30 != 0 || (r1 && !rsv1) {
        return Err(Bad::Reserved);
    }
    match opcode {
        CONTINUATION | TEXT | BINARY => {}
        CLOSE | PING | PONG => {
            if !fin || b1 & 0x7f > MAX_CONTROL as u8 {
                return Err(Bad::Control);
            }
            if r1 {
                // permessage-deflate compresses data messages only.
                return Err(Bad::Reserved);
            }
        }
        _ => return Err(Bad::Opcode),
    }
    if r1 && opcode == CONTINUATION {
        // RSV1 marks a message's first frame only (RFC 7692, section 6).
        return Err(Bad::Reserved);
    }
    let has_mask = b1 & 0x80 != 0;
    if has_mask != masked {
        return Err(Bad::Mask);
    }
    let (len, mut at) = match b1 & 0x7f {
        126 => {
            let Some(b) = buf.get(2..4) else {
                return Ok(None);
            };
            (u64::from(u16::from_be_bytes([b[0], b[1]])), 4)
        }
        127 => {
            let Some(b) = buf.get(2..10) else {
                return Ok(None);
            };
            let len = u64::from_be_bytes(b.try_into().expect("8 bytes"));
            if len >> 63 != 0 {
                return Err(Bad::Length);
            }
            (len, 10)
        }
        n => (u64::from(n), 2),
    };
    let mask = if has_mask {
        let Some(m) = buf.get(at..at + 4) else {
            return Ok(None);
        };
        at += 4;
        Some([m[0], m[1], m[2], m[3]])
    } else {
        None
    };
    Ok(Some(Head {
        fin,
        rsv1: r1,
        opcode,
        mask,
        len,
        size: at,
    }))
}

/// Writes a frame's head to `out`; `mask` for frames a client sends.
pub(crate) fn write_head(
    out: &mut Vec<u8>,
    fin: bool,
    rsv1: bool,
    opcode: u8,
    len: usize,
    mask: Option<[u8; 4]>,
) {
    let b0 = u8::from(fin) << 7 | u8::from(rsv1) << 6 | opcode;
    let m = if mask.is_some() { 0x80 } else { 0 };
    if len < 126 {
        out.extend_from_slice(&[b0, m | len as u8]);
    } else if len <= usize::from(u16::MAX) {
        out.extend_from_slice(&[b0, m | 126]);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.extend_from_slice(&[b0, m | 127]);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    if let Some(mask) = mask {
        out.extend_from_slice(&mask);
    }
}

/// The size of a head for a payload of `len` bytes.
pub(crate) fn head_size(len: usize, masked: bool) -> usize {
    let base = if len < 126 {
        2
    } else if len <= usize::from(u16::MAX) {
        4
    } else {
        10
    };
    base + if masked { 4 } else { 0 }
}

/// XORs `data` with `mask`, starting at byte `offset` of the mask (the
/// payload's bytes before `data`, modulo 4). Eight bytes at a time.
pub(crate) fn apply_mask(data: &mut [u8], mask: [u8; 4], offset: usize) {
    let mut m = mask;
    m.rotate_left(offset % 4);
    let mut w = [0u8; 8];
    w[..4].copy_from_slice(&m);
    w[4..].copy_from_slice(&m);
    let wide = u64::from_ne_bytes(w);
    let mut chunks = data.chunks_exact_mut(8);
    for c in &mut chunks {
        let v = u64::from_ne_bytes(c.try_into().expect("8 bytes")) ^ wide;
        c.copy_from_slice(&v.to_ne_bytes());
    }
    for (i, b) in chunks.into_remainder().iter_mut().enumerate() {
        *b ^= m[i % 4];
    }
}

/// Appends `src` to `dst` XORed with `mask` from `offset`: the copy and the
/// unmasking in one pass.
pub(crate) fn extend_masked(dst: &mut Vec<u8>, src: &[u8], mask: Option<[u8; 4]>, offset: usize) {
    let start = dst.len();
    dst.extend_from_slice(src);
    if let Some(mask) = mask {
        apply_mask(&mut dst[start..], mask, offset);
    }
}

/// Whether `code` may be sent in a close frame (RFC 6455, section 7.4, and
/// the IANA registry): 1000-1003, 1007-1014 and 3000-4999.
pub(crate) fn valid_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive(data: &mut [u8], mask: [u8; 4], offset: usize) {
        for (i, b) in data.iter_mut().enumerate() {
            *b ^= mask[(offset + i) % 4];
        }
    }

    #[test]
    fn masking_matches_the_byte_by_byte_definition() {
        let mask = [0x12, 0x34, 0x56, 0x78];
        for len in 0..70 {
            for offset in 0..8 {
                let data: Vec<u8> = (0..len as u8).map(|i| i.wrapping_mul(37)).collect();
                let mut fast = data.clone();
                let mut slow = data.clone();
                apply_mask(&mut fast, mask, offset);
                naive(&mut slow, mask, offset);
                assert_eq!(fast, slow, "len {len} offset {offset}");
            }
        }
    }

    #[test]
    fn heads_round_trip() {
        for len in [0usize, 1, 125, 126, 127, 65_535, 65_536, 1 << 20] {
            for mask in [None, Some([1, 2, 3, 4])] {
                for (fin, rsv1, op) in [
                    (true, false, TEXT),
                    (false, true, BINARY),
                    (true, false, CONTINUATION),
                ] {
                    let mut out = Vec::new();
                    write_head(&mut out, fin, rsv1, op, len, mask);
                    assert_eq!(out.len(), head_size(len, mask.is_some()));
                    let head = parse_head(&out, mask.is_some(), true).unwrap().unwrap();
                    assert_eq!(
                        head,
                        Head {
                            fin,
                            rsv1,
                            opcode: op,
                            mask,
                            len: len as u64,
                            size: out.len()
                        }
                    );
                    for cut in 0..out.len() {
                        assert_eq!(parse_head(&out[..cut], mask.is_some(), true), Ok(None));
                    }
                }
            }
        }
    }

    #[test]
    fn bad_heads_are_refused() {
        // Server side: frames must be masked.
        assert_eq!(parse_head(&[0x81, 0x00], true, false), Err(Bad::Mask));
        assert_eq!(parse_head(&[0x81, 0x80], false, false), Err(Bad::Mask));
        assert_eq!(parse_head(&[0xc1, 0x80], true, false), Err(Bad::Reserved));
        assert_eq!(parse_head(&[0xa1, 0x80], true, true), Err(Bad::Reserved));
        assert_eq!(parse_head(&[0x83, 0x80], true, false), Err(Bad::Opcode));
        assert_eq!(parse_head(&[0x8b, 0x80], true, false), Err(Bad::Opcode));
        assert_eq!(parse_head(&[0x09, 0x80], true, false), Err(Bad::Control));
        assert_eq!(parse_head(&[0x89, 0xfe], true, false), Err(Bad::Control));
        assert_eq!(parse_head(&[0xc9, 0x80], true, true), Err(Bad::Reserved));
        assert_eq!(parse_head(&[0x40, 0x80], true, true), Err(Bad::Reserved));
        let mut long = vec![0x82, 0xff];
        long.extend_from_slice(&(1u64 << 63).to_be_bytes());
        assert_eq!(parse_head(&long, true, false), Err(Bad::Length));
    }

    #[test]
    fn close_codes() {
        for ok in [1000, 1001, 1002, 1003, 1007, 1011, 1014, 3000, 4999] {
            assert!(valid_close_code(ok), "{ok}");
        }
        for bad in [0, 999, 1004, 1005, 1006, 1015, 1016, 2999, 5000, 65535] {
            assert!(!valid_close_code(bad), "{bad}");
        }
    }
}
