//! Verus proof that the HTTP/2 frame code in giong-http/src/h2/frame.rs reads
//! and writes exactly the formats of verify/h2_frame.vest, for every input.
//!
//! verify/h2_frame_vest.rs is what Vest 0.2.4 generates from that spec: its
//! formats come with Vest's proofs that serializing then parsing gives the
//! value back, that parsing then serializing gives the bytes back, and that
//! two different byte strings never parse to the same value (no malleability).
//! This file proves that Gióng's own hand-written code, which is what ships,
//! computes the same thing as those proven formats:
//!
//! - `Head::parse` returns the frame header Vest parses from the same bytes,
//!   less the reserved bit, which RFC 9113 says to ignore;
//! - `read_u32` and `dependency` read the 32-bit fields of the SETTINGS,
//!   PRIORITY, RST_STREAM, GOAWAY and WINDOW_UPDATE payloads as Vest does;
//! - every writer appends exactly the bytes Vest serializes for its frame;
//! - so a header Gióng writes reads back as the same header, and nothing in
//!   this code panics or reads past a slice (given the stated preconditions,
//!   which are the callers' length checks).
//!
//! The code between each pair of `verus-mirror` markers is the code between
//! the same markers in giong-http/src/h2/frame.rs: `scripts/verus.py drift`
//! strips the proof annotations and fails unless what remains is token for
//! token the same. What is outside the markers is the specification. Three
//! facts about the standard library are trusted (vstd does not specify them):
//! `u32::from_be_bytes`, `u32::to_be_bytes` and `u16::to_be_bytes` are
//! big-endian. See docs/verus.md.

#![allow(unused_imports, dead_code)]

mod h2_frame_vest;

use h2_frame_vest::*;
use vest_lib::combinators::bytes::spec::*;
use vest_lib::combinators::uints::spec::*;
use vest_lib::prelude::*;
use vstd::prelude::*;

verus! {

global size_of usize == 8;

// ---------------------------------------------------------------------------
// Trusted: the standard library's byte-order conversions.
// ---------------------------------------------------------------------------

pub assume_specification[ u32::from_be_bytes ](bytes: [u8; 4]) -> (r: u32)
    ensures
        r == u32_be_from_bytes(bytes),
;

pub assume_specification[ u32::to_be_bytes ](x: u32) -> (r: [u8; 4])
    ensures
        r == u32_be_to_bytes(x),
;

pub assume_specification[ u16::to_be_bytes ](x: u16) -> (r: [u8; 2])
    ensures
        r == u16_be_to_bytes(x),
;

// ---------------------------------------------------------------------------
// What the formats mean, byte by byte.
// ---------------------------------------------------------------------------

pub open spec fn u24_at(s: Seq<u8>, i: int) -> u32 {
    (s[i] as u32) << 16 | (s[i + 1] as u32) << 8 | (s[i + 2] as u32)
}

pub open spec fn u32_at(s: Seq<u8>, i: int) -> u32 {
    (s[i] as u32) << 24 | (s[i + 1] as u32) << 16 | (s[i + 2] as u32) << 8 | (s[i + 3] as u32)
}

pub open spec fn u16_at(s: Seq<u8>, i: int) -> u16 {
    (s[i] as u16) << 8 | (s[i + 1] as u16)
}

/// The value of the stream identifier (or window increment) in a field whose
/// first bit is reserved.
pub open spec fn low31(x: u32) -> u32 {
    x & 0x7fff_ffff
}

proof fn lemma_header(s: Seq<u8>)
    requires
        s.len() >= 9,
    ensures
        FrameHeaderFmt.spec_parse(s) == Some(
            (
                9int,
                FrameHeaderSpec {
                    length: u24_at(s, 0),
                    kind: s[3],
                    flags: s[4],
                    stream: u32_at(s, 5),
                },
            ),
        ),
{
    reveal(<FrameHeaderFmt as SpecParser>::spec_parse);
    reveal(FrameHeaderSpec::from_structural);
    broadcast use axiom_array_from_seq;

}

/// The header Gióng reads from `s`: Vest's, without the reserved bit.
pub open spec fn reads_header(s: Seq<u8>, h: Head) -> bool {
    match FrameHeaderFmt.spec_parse(s) {
        Some((n, v)) => n == 9 && h.len == v.length as usize && h.kind == v.kind && h.flags
            == v.flags && h.stream == low31(v.stream),
        None => false,
    }
}

/// The bytes of a frame header as Vest serializes it.
pub open spec fn header_bytes(len: usize, kind: u8, flags: u8, stream: u32) -> Seq<u8> {
    FrameHeaderFmt.spec_serialize(
        FrameHeaderSpec { length: len as u32, kind, flags, stream: low31(stream) },
    )
}


/// The padding of a payload fits in it (what `unpad` checks).
pub open spec fn padding_fits(head: &Head, payload: Seq<u8>) -> bool {
    head.flags & PADDED != 0 ==> payload.len() >= 1 && (payload[0] as int) < payload.len()
}

/// A payload without its pad length and padding.
pub open spec fn without_padding(head: &Head, payload: Seq<u8>) -> Seq<u8> {
    if head.flags & PADDED != 0 {
        payload.subrange(1, payload.len() - payload[0] as int)
    } else {
        payload
    }
}

proof fn lemma_setting_bytes(id: u16, value: u32)
    ensures
        SettingFmt.spec_serialize(SettingSpec { identifier: id, value }) == u16_be_to_bytes(id)@
            + u32_be_to_bytes(value)@,
{
    reveal(<SettingFmt as SpecSerializer>::spec_serialize);
    reveal(SettingSpec::into_structural);
}

proof fn lemma_payload_bytes(a: u32, b: u32, d: Seq<u8>)
    ensures
        d.len() == 8 ==> PingFmt.spec_serialize(PingSpec { opaque: d }) == d,
        GoawayFmt.spec_serialize(GoawaySpec { last_stream: a, code: b, debug: d })
            == u32_be_to_bytes(a)@ + u32_be_to_bytes(b)@ + d,
        RstStreamFmt.spec_serialize(RstStreamSpec { code: a }) == u32_be_to_bytes(a)@,
        WindowUpdateFmt.spec_serialize(WindowUpdateSpec { increment: a }) == u32_be_to_bytes(a)@,
{
    reveal(<PingFmt as SpecSerializer>::spec_serialize);
    reveal(PingSpec::into_structural);
    reveal(<GoawayFmt as SpecSerializer>::spec_serialize);
    reveal(GoawaySpec::into_structural);
    reveal(<RstStreamFmt as SpecSerializer>::spec_serialize);
    reveal(RstStreamSpec::into_structural);
    reveal(<WindowUpdateFmt as SpecSerializer>::spec_serialize);
    reveal(WindowUpdateSpec::into_structural);
    assert(u32_be_to_bytes(a)@ + (u32_be_to_bytes(b)@ + d) =~= u32_be_to_bytes(a)@
        + u32_be_to_bytes(b)@ + d);
}

/// The entries of a SETTINGS payload as Vest serializes them.
pub open spec fn settings_bytes(settings: Seq<(u16, u32)>) -> Seq<u8>
    decreases settings.len(),
{
    if settings.len() == 0 {
        Seq::empty()
    } else {
        settings_bytes(settings.drop_last()) + SettingFmt.spec_serialize(
            SettingSpec { identifier: settings.last().0, value: settings.last().1 },
        )
    }
}

/// The first five bytes `write_head` writes.
pub open spec fn head_start(len: usize, kind: u8, flags: u8) -> Seq<u8> {
    seq![(len >> 16) as u8, (len >> 8) as u8, len as u8, kind, flags]
}

proof fn lemma_header_bytes(len: usize, kind: u8, flags: u8, stream: u32)
    requires
        len < 0x100_0000,
    ensures
        header_bytes(len, kind, flags, stream) == head_start(len, kind, flags) + u32_be_to_bytes(
            low31(stream),
        )@,
{
    reveal(<FrameHeaderFmt as SpecSerializer>::spec_serialize);
    reveal(FrameHeaderSpec::into_structural);
    let l = len as u32;
    assert(((l >> 16) & 0xff) as u8 == (len >> 16) as u8 && ((l >> 8) & 0xff) as u8 == (len
        >> 8) as u8 && (l & 0xff) as u8 == len as u8) by (bit_vector)
        requires
            len < 0x100_0000usize,
            l == len as u32,
    ;
    assert(header_bytes(len, kind, flags, stream) =~= head_start(len, kind, flags)
        + u32_be_to_bytes(low31(stream))@);
}

// ---------------------------------------------------------------------------
// The payload fields the frame handlers read (giong-http/src/h2/server.rs and
// client/h2.rs) with `read_u32`, `dependency` and slices, after checking the
// payload's length: at each offset they read, Vest's format has the field.
// ---------------------------------------------------------------------------

proof fn lemma_payload_fields(s: Seq<u8>)
    ensures
        s.len() >= 6 ==> SettingFmt.spec_parse(s) == Some(
            (6int, SettingSpec { identifier: u16_at(s, 0), value: u32_at(s, 2) }),
        ),
        s.len() >= 5 ==> PriorityFmt.spec_parse(s) == Some(
            (5int, PrioritySpec { dependency: u32_at(s, 0), weight: s[4] }),
        ),
        s.len() >= 4 ==> RstStreamFmt.spec_parse(s) == Some(
            (4int, RstStreamSpec { code: u32_at(s, 0) }),
        ),
        s.len() >= 8 ==> PingFmt.spec_parse(s) == Some(
            (8int, PingSpec { opaque: s.subrange(0, 8) }),
        ),
        s.len() >= 8 ==> GoawayFmt.spec_parse(s) == Some(
            (
                s.len() as int,
                GoawaySpec {
                    last_stream: u32_at(s, 0),
                    code: u32_at(s, 4),
                    debug: s.subrange(8, s.len() as int),
                },
            ),
        ),
        s.len() >= 4 ==> WindowUpdateFmt.spec_parse(s) == Some(
            (4int, WindowUpdateSpec { increment: u32_at(s, 0) }),
        ),
{
    reveal(<SettingFmt as SpecParser>::spec_parse);
    reveal(SettingSpec::from_structural);
    reveal(<PriorityFmt as SpecParser>::spec_parse);
    reveal(PrioritySpec::from_structural);
    reveal(<RstStreamFmt as SpecParser>::spec_parse);
    reveal(RstStreamSpec::from_structural);
    reveal(<PingFmt as SpecParser>::spec_parse);
    reveal(PingSpec::from_structural);
    reveal(<GoawayFmt as SpecParser>::spec_parse);
    reveal(GoawaySpec::from_structural);
    reveal(<WindowUpdateFmt as SpecParser>::spec_parse);
    reveal(WindowUpdateSpec::from_structural);
    broadcast use axiom_array_from_seq;

    if s.len() >= 8 {
        assert(s.subrange(4, s.len() as int).subrange(4, s.len() - 4) =~= s.subrange(
            8,
            s.len() as int,
        ));
    }
}

// ---------------------------------------------------------------------------
// Theorems about the code as it ships.
// ---------------------------------------------------------------------------

/// A frame header Gióng writes reads back as the same header: Vest's
/// serialize-then-parse theorem, carried over to `write_head` and
/// `Head::parse`.
proof fn theorem_written_headers_read_back(len: usize, kind: u8, flags: u8, stream: u32, h: Head)
    requires
        len < 0x100_0000,
    ensures
        reads_header(header_bytes(len, kind, flags, stream), h) <==> h == (Head {
            len,
            kind,
            flags,
            stream: low31(stream),
        }),
{
    let v = FrameHeaderSpec { length: len as u32, kind, flags, stream: low31(stream) };
    reveal(<FrameHeaderFmt as Consistency>::consistent);
    assert(len as u32 as usize == len) by (bit_vector)
        requires
            len < 0x100_0000usize,
    ;
    assert(low31(low31(stream)) == low31(stream)) by (bit_vector);
    FrameHeaderFmt.theorem_serialize_parse_roundtrip(v);
    lemma_header_bytes(len, kind, flags, stream);
}

/// Two headers Gióng reads as the same differ at most in the reserved bit:
/// no other byte of a frame header can be changed without the reader seeing
/// it (Vest's non-malleability, less the bit RFC 9113 says to ignore).
proof fn theorem_header_bytes_are_unique(b1: Seq<u8>, b2: Seq<u8>, h: Head)
    requires
        b1.len() >= 9,
        b2.len() >= 9,
        reads_header(b1, h),
        reads_header(b2, h),
    ensures
        forall|i: int| 0 <= i < 9 && i != 5 ==> b1[i] == b2[i],
        b1[5] & 0x7f == b2[5] & 0x7f,
{
    lemma_header(b1);
    lemma_header(b2);
    let (x0, x1, x2, x5, x6, x7, x8) = (b1[0], b1[1], b1[2], b1[5], b1[6], b1[7], b1[8]);
    let (y0, y1, y2, y5, y6, y7, y8) = (b2[0], b2[1], b2[2], b2[5], b2[6], b2[7], b2[8]);
    assert(x0 == y0 && x1 == y1 && x2 == y2) by (bit_vector)
        requires
            ((x0 as u32) << 16 | (x1 as u32) << 8 | (x2 as u32)) as usize == ((y0 as u32) << 16
                | (y1 as u32) << 8 | (y2 as u32)) as usize,
    ;
    assert(x6 == y6 && x7 == y7 && x8 == y8 && x5 & 0x7f == y5 & 0x7f) by (bit_vector)
        requires
            ((x5 as u32) << 24 | (x6 as u32) << 16 | (x7 as u32) << 8 | (x8 as u32)) & 0x7fff_ffff
                == ((y5 as u32) << 24 | (y6 as u32) << 16 | (y7 as u32) << 8 | (y8 as u32))
                & 0x7fff_ffff,
    ;
}

} // verus!

verus! {

// verus-mirror: begin
/// What every client sends first on an HTTP/2 connection.
pub const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Bytes in a frame header.
pub const HEAD_LEN: usize = 9;

/// The smallest `SETTINGS_MAX_FRAME_SIZE`, and the default.
pub const DEFAULT_FRAME_SIZE: usize = 16_384;
/// The largest `SETTINGS_MAX_FRAME_SIZE` allowed.
#[verifier::external_body]
pub const MAX_FRAME_SIZE_LIMIT: u32 = (1 << 24) - 1;
/// The largest flow-control window.
#[verifier::external_body]
pub const MAX_WINDOW: i64 = (1 << 31) - 1;
/// The initial window of a connection and, by default, of every stream.
pub const DEFAULT_WINDOW: u32 = 65_535;

// Frame types.
pub const DATA: u8 = 0x0;
pub const HEADERS: u8 = 0x1;
pub const PRIORITY: u8 = 0x2;
pub const RST_STREAM: u8 = 0x3;
pub const SETTINGS: u8 = 0x4;
pub const PUSH_PROMISE: u8 = 0x5;
pub const PING: u8 = 0x6;
pub const GOAWAY: u8 = 0x7;
pub const WINDOW_UPDATE: u8 = 0x8;
pub const CONTINUATION: u8 = 0x9;

// Flags.
pub const END_STREAM: u8 = 0x1;
pub const ACK: u8 = 0x1;
pub const END_HEADERS: u8 = 0x4;
pub const PADDED: u8 = 0x8;
pub const PRIORITY_FLAG: u8 = 0x20;

// Settings.
pub const HEADER_TABLE_SIZE: u16 = 0x1;
pub const ENABLE_PUSH: u16 = 0x2;
pub const MAX_CONCURRENT_STREAMS: u16 = 0x3;
pub const INITIAL_WINDOW_SIZE: u16 = 0x4;
pub const MAX_FRAME_SIZE: u16 = 0x5;
pub const MAX_HEADER_LIST_SIZE: u16 = 0x6;
/// RFC 9218: the peer will not use RFC 7540's priority signals.
pub const NO_RFC7540_PRIORITIES: u16 = 0x9;

/// HTTP/2 error codes (RFC 9113, section 7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Reason {
    NoError = 0x0,
    Protocol = 0x1,
    Internal = 0x2,
    FlowControl = 0x3,
    SettingsTimeout = 0x4,
    StreamClosed = 0x5,
    FrameSize = 0x6,
    RefusedStream = 0x7,
    Cancel = 0x8,
    Compression = 0x9,
    Connect = 0xa,
    EnhanceYourCalm = 0xb,
    InadequateSecurity = 0xc,
    Http11Required = 0xd,
}

impl Reason {
    #[cfg(any(test, feature = "client"))]
    pub fn from_u32(code: u32) -> Option<Reason> {
        Some(match code {
            0x0 => Reason::NoError,
            0x1 => Reason::Protocol,
            0x2 => Reason::Internal,
            0x3 => Reason::FlowControl,
            0x4 => Reason::SettingsTimeout,
            0x5 => Reason::StreamClosed,
            0x6 => Reason::FrameSize,
            0x7 => Reason::RefusedStream,
            0x8 => Reason::Cancel,
            0x9 => Reason::Compression,
            0xa => Reason::Connect,
            0xb => Reason::EnhanceYourCalm,
            0xc => Reason::InadequateSecurity,
            0xd => Reason::Http11Required,
            _ => return None,
        })
    }

    /// The name RFC 9113 gives the code.
    #[cfg(any(test, feature = "client"))]
    pub fn name(self) -> &'static str {
        match self {
            Reason::NoError => "NO_ERROR",
            Reason::Protocol => "PROTOCOL_ERROR",
            Reason::Internal => "INTERNAL_ERROR",
            Reason::FlowControl => "FLOW_CONTROL_ERROR",
            Reason::SettingsTimeout => "SETTINGS_TIMEOUT",
            Reason::StreamClosed => "STREAM_CLOSED",
            Reason::FrameSize => "FRAME_SIZE_ERROR",
            Reason::RefusedStream => "REFUSED_STREAM",
            Reason::Cancel => "CANCEL",
            Reason::Compression => "COMPRESSION_ERROR",
            Reason::Connect => "CONNECT_ERROR",
            Reason::EnhanceYourCalm => "ENHANCE_YOUR_CALM",
            Reason::InadequateSecurity => "INADEQUATE_SECURITY",
            Reason::Http11Required => "HTTP_1_1_REQUIRED",
        }
    }
}
// verus-mirror: end

// verus-mirror: begin
/// A frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    pub len: usize,
    pub kind: u8,
    pub flags: u8,
    pub stream: u32,
}

impl Head {
    /// Reads the 9 bytes of a frame header. The reserved bit of the stream
    /// identifier is ignored, as RFC 9113 requires.
    pub fn parse(b: &[u8]) -> (h: Head)
        requires
            b.len() >= HEAD_LEN,
        ensures
            reads_header(b@, h),
    {
        proof {
            lemma_header(b@);
            let (b0, b1, b2) = (b[0], b[1], b[2]);
            assert(((b0 as usize) << 16 | (b1 as usize) << 8 | b2 as usize) == ((b0 as u32) << 16
                | (b1 as u32) << 8 | (b2 as u32)) as usize) by (bit_vector);
        }
        Head {
            len: (b[0] as usize) << 16 | (b[1] as usize) << 8 | b[2] as usize,
            kind: b[3],
            flags: b[4],
            stream: u32::from_be_bytes([b[5], b[6], b[7], b[8]]) & 0x7fff_ffff,
        }
    }

    pub fn has(&self, flag: u8) -> (r: bool)
        ensures
            r == (self.flags & flag != 0),
    {
        self.flags & flag != 0
    }
}

pub fn read_u32(b: &[u8]) -> (r: u32)
    requires
        b.len() >= 4,
    ensures
        r == u32_at(b@, 0),
{
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// Strips the padding of a DATA, HEADERS or PUSH_PROMISE payload. `Err` if
/// the padding is as long as the payload or longer (a `PROTOCOL_ERROR`).
pub fn unpad(head: &Head, payload: &[u8]) -> (r: Result<(), ()>)
    ensures
        r is Ok <==> padding_fits(head, payload@),
{
    if !head.has(PADDED) {
        return Ok(());
    }
    match payload.first() {
        Some(&pad) if (pad as usize) < payload.len() => Ok(()),
        _ => Err(()),
    }
}

/// The part of a padded payload that is not padding. Call [`unpad`] first.
pub fn unpadded<'a>(head: &Head, payload: &'a [u8]) -> (r: &'a [u8])
    requires
        padding_fits(head, payload@),
    ensures
        r@ == without_padding(head, payload@),
{
    if head.has(PADDED) {
        let pad = payload[0] as usize;
        &payload[1..payload.len() - pad]
    } else {
        payload
    }
}

/// A priority signal from HEADERS or PRIORITY: the stream depended on.
pub fn dependency(b: &[u8]) -> (r: u32)
    requires
        b.len() >= 4,
    ensures
        r == low31(u32_at(b@, 0)),
{
    read_u32(b) & 0x7fff_ffff
}

// ------------------------------------------------------------------ writing

pub fn write_head(out: &mut Vec<u8>, len: usize, kind: u8, flags: u8, stream: u32)
    requires
        len < 0x100_0000,
    ensures
        final(out)@ == old(out)@ + header_bytes(len, kind, flags, stream),
{
    proof {
        lemma_header_bytes(len, kind, flags, stream);
        assert(1usize << 24 == 0x100_0000) by (bit_vector);
        assert(head_start(len, kind, flags) + u32_be_to_bytes(low31(stream))@ =~= head_start(
            len,
            kind,
            flags,
        ) + u32_be_to_bytes(stream & 0x7fff_ffff)@);
    }
    debug_assert!(len < 1 << 24);
    out.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8, kind, flags]);
    out.extend_from_slice(&(stream & 0x7fff_ffff).to_be_bytes());
}

pub fn write_settings(out: &mut Vec<u8>, settings: &[(u16, u32)])
    requires
        settings.len() * 6 < 0x100_0000,
    ensures
        final(out)@ == old(out)@ + header_bytes((settings.len() * 6) as usize, SETTINGS, 0, 0)
            + settings_bytes(settings@),
{
    write_head(out, settings.len() * 6, SETTINGS, 0, 0);
    for &(id, value) in it: settings
        invariant
            out@ == old(out)@ + header_bytes((settings.len() * 6) as usize, SETTINGS, 0, 0)
                + settings_bytes(settings@.take(it.index@ as int)),
    {
        proof {
            lemma_setting_bytes(id, value);
            assert(settings@.take(it.index@ as int + 1).drop_last() =~= settings@.take(
                it.index@ as int,
            ));
        }
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&value.to_be_bytes());
        proof {
            assert(out@ =~= old(out)@ + header_bytes((settings.len() * 6) as usize, SETTINGS, 0, 0)
                + settings_bytes(settings@.take(it.index@ as int + 1)));
        }
    }
    proof {
        assert(settings@.take(settings@.len() as int) =~= settings@);
    }
}

pub fn write_settings_ack(out: &mut Vec<u8>)
    ensures
        final(out)@ == old(out)@ + header_bytes(0, SETTINGS, ACK, 0),
{
    write_head(out, 0, SETTINGS, ACK, 0);
}

pub fn write_ping(out: &mut Vec<u8>, ack: bool, data: &[u8])
    requires
        data.len() >= 8,
    ensures
        final(out)@ == old(out)@ + header_bytes(8, PING, if ack { ACK } else { 0 }, 0)
            + PingFmt.spec_serialize(PingSpec { opaque: data@.subrange(0, 8) }),
{
    write_head(out, 8, PING, if ack { ACK } else { 0 }, 0);
    out.extend_from_slice(&data[..8]);
    proof {
        lemma_payload_bytes(0, 0, data@.subrange(0, 8));
        assert(out@ =~= old(out)@ + header_bytes(8, PING, if ack { ACK } else { 0 }, 0)
            + data@.subrange(0, 8));
    }
}

pub fn write_goaway(out: &mut Vec<u8>, last: u32, reason: Reason, debug: &[u8])
    requires
        8 + debug.len() < 0x100_0000,
    ensures
        final(out)@ == old(out)@ + header_bytes((8 + debug.len()) as usize, GOAWAY, 0, 0)
            + GoawayFmt.spec_serialize(
            GoawaySpec { last_stream: low31(last), code: reason as u32, debug: debug@ },
        ),
{
    write_head(out, 8 + debug.len(), GOAWAY, 0, 0);
    out.extend_from_slice(&(last & 0x7fff_ffff).to_be_bytes());
    out.extend_from_slice(&(reason as u32).to_be_bytes());
    out.extend_from_slice(debug);
    proof {
        lemma_payload_bytes(low31(last), reason as u32, debug@);
        assert(out@ =~= old(out)@ + header_bytes((8 + debug.len()) as usize, GOAWAY, 0, 0) + (
        u32_be_to_bytes(low31(last))@ + u32_be_to_bytes(reason as u32)@ + debug@));
    }
}

pub fn write_rst(out: &mut Vec<u8>, stream: u32, reason: Reason)
    ensures
        final(out)@ == old(out)@ + header_bytes(4, RST_STREAM, 0, stream)
            + RstStreamFmt.spec_serialize(RstStreamSpec { code: reason as u32 }),
{
    write_head(out, 4, RST_STREAM, 0, stream);
    out.extend_from_slice(&(reason as u32).to_be_bytes());
    proof {
        lemma_payload_bytes(reason as u32, 0, Seq::empty());
    }
}

pub fn write_window_update(out: &mut Vec<u8>, stream: u32, increment: u32)
    requires
        increment > 0 && increment <= MAX_WINDOW as u32,
    ensures
        final(out)@ == old(out)@ + header_bytes(4, WINDOW_UPDATE, 0, stream)
            + WindowUpdateFmt.spec_serialize(WindowUpdateSpec { increment }),
{
    debug_assert!(increment > 0 && increment <= MAX_WINDOW as u32);
    write_head(out, 4, WINDOW_UPDATE, 0, stream);
    out.extend_from_slice(&increment.to_be_bytes());
    proof {
        lemma_payload_bytes(increment, 0, Seq::empty());
    }
}
// verus-mirror: end

} // verus!
