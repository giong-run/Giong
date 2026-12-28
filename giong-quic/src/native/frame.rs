//! QUIC frames (RFC 9000, section 19; RFC 9221 datagrams; the ACK_FREQUENCY
//! and IMMEDIATE_ACK frames of draft-ietf-quic-ack-frequency).
//!
//! Parsing borrows: the data of a STREAM, CRYPTO or DATAGRAM frame is a
//! slice of the decrypted packet, still inside the receive buffer, and the
//! ranges of an ACK frame are read lazily from the packet (validated once,
//! when the frame is parsed, so iterating them cannot fail). Nothing here
//! allocates.
//!
//! Encoding writes into a caller's buffer (a packet being built inside a GSO
//! batch) and never writes part of a frame: [`Frame::encode`] checks the room
//! first, against [`Frame::len`].

use std::ops::RangeInclusive;

use super::packet::Kind;
use super::varint;

/// Frame types (RFC 9000, section 19; RFC 9221, section 4;
/// draft-ietf-quic-ack-frequency).
pub mod ty {
    pub const PADDING: u64 = 0x00;
    pub const PING: u64 = 0x01;
    pub const ACK: u64 = 0x02;
    pub const ACK_ECN: u64 = 0x03;
    pub const RESET_STREAM: u64 = 0x04;
    pub const STOP_SENDING: u64 = 0x05;
    pub const CRYPTO: u64 = 0x06;
    pub const NEW_TOKEN: u64 = 0x07;
    /// 0x08-0x0f: the low three bits are OFF, LEN and FIN.
    pub const STREAM: u64 = 0x08;
    pub const MAX_DATA: u64 = 0x10;
    pub const MAX_STREAM_DATA: u64 = 0x11;
    pub const MAX_STREAMS_BIDI: u64 = 0x12;
    pub const MAX_STREAMS_UNI: u64 = 0x13;
    pub const DATA_BLOCKED: u64 = 0x14;
    pub const STREAM_DATA_BLOCKED: u64 = 0x15;
    pub const STREAMS_BLOCKED_BIDI: u64 = 0x16;
    pub const STREAMS_BLOCKED_UNI: u64 = 0x17;
    pub const NEW_CONNECTION_ID: u64 = 0x18;
    pub const RETIRE_CONNECTION_ID: u64 = 0x19;
    pub const PATH_CHALLENGE: u64 = 0x1a;
    pub const PATH_RESPONSE: u64 = 0x1b;
    /// A transport error: carries the type of the frame that caused it.
    pub const CONNECTION_CLOSE: u64 = 0x1c;
    /// An application error.
    pub const CONNECTION_CLOSE_APP: u64 = 0x1d;
    pub const HANDSHAKE_DONE: u64 = 0x1e;
    pub const IMMEDIATE_ACK: u64 = 0x1f;
    /// 0x30 without a length (runs to the end of the packet), 0x31 with.
    pub const DATAGRAM: u64 = 0x30;
    pub const ACK_FREQUENCY: u64 = 0xaf;
}

/// Transport error codes (RFC 9000, section 20.1).
pub mod code {
    pub const NO_ERROR: u64 = 0x00;
    pub const INTERNAL_ERROR: u64 = 0x01;
    pub const CONNECTION_REFUSED: u64 = 0x02;
    pub const FLOW_CONTROL_ERROR: u64 = 0x03;
    pub const STREAM_LIMIT_ERROR: u64 = 0x04;
    pub const STREAM_STATE_ERROR: u64 = 0x05;
    pub const FINAL_SIZE_ERROR: u64 = 0x06;
    pub const FRAME_ENCODING_ERROR: u64 = 0x07;
    pub const TRANSPORT_PARAMETER_ERROR: u64 = 0x08;
    pub const CONNECTION_ID_LIMIT_ERROR: u64 = 0x09;
    pub const PROTOCOL_VIOLATION: u64 = 0x0a;
    pub const INVALID_TOKEN: u64 = 0x0b;
    pub const APPLICATION_ERROR: u64 = 0x0c;
    pub const CRYPTO_BUFFER_EXCEEDED: u64 = 0x0d;
    pub const KEY_UPDATE_ERROR: u64 = 0x0e;
    pub const AEAD_LIMIT_REACHED: u64 = 0x0f;
    pub const NO_VIABLE_PATH: u64 = 0x10;
    /// RFC 9368, section 4.
    pub const VERSION_NEGOTIATION_ERROR: u64 = 0x11;
    /// 0x0100-0x01ff: a TLS alert, in the low byte.
    pub const CRYPTO_ERROR: u64 = 0x0100;
}

/// The most streams of one direction a peer may open: 2^60 (RFC 9000,
/// section 4.6).
pub const MAX_STREAMS: u64 = 1 << 60;

/// Length of a stateless reset token.
pub const RESET_TOKEN_LEN: usize = 16;

/// A stream's direction, from the MAX_STREAMS and STREAMS_BLOCKED types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Bi,
    Uni,
}

/// Why a frame was refused. Every one is a connection error of type
/// FRAME_ENCODING_ERROR ([`Error::code`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Malformed {
    /// The packet ends inside the frame.
    Truncated,
    /// A frame type this endpoint does not know (RFC 9000, section 12.4).
    UnknownType,
    /// A STREAM or CRYPTO frame reaching past offset 2^62 - 1.
    OffsetTooLarge,
    /// An ACK range below packet number 0.
    AckRange,
    /// A MAX_STREAMS or STREAMS_BLOCKED count above 2^60.
    StreamLimit,
    /// A NEW_CONNECTION_ID with an ID of 0 or more than 20 bytes.
    CidLength,
    /// A NEW_CONNECTION_ID whose Retire Prior To is above its sequence
    /// number.
    RetirePriorTo,
    /// A NEW_TOKEN with an empty token.
    EmptyToken,
}

impl Malformed {
    /// A reason phrase for CONNECTION_CLOSE.
    pub fn as_str(self) -> &'static str {
        match self {
            Malformed::Truncated => "frame truncated",
            Malformed::UnknownType => "unknown frame type",
            Malformed::OffsetTooLarge => "stream offset above 2^62-1",
            Malformed::AckRange => "ACK range below packet number 0",
            Malformed::StreamLimit => "stream count above 2^60",
            Malformed::CidLength => "connection ID length not in 1..=20",
            Malformed::RetirePriorTo => "Retire Prior To above Sequence Number",
            Malformed::EmptyToken => "empty NEW_TOKEN",
        }
    }
}

/// A frame that could not be parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error {
    /// The type of the frame, for CONNECTION_CLOSE's Frame Type field (0
    /// when even the type is cut short).
    pub frame_type: u64,
    pub reason: Malformed,
}

impl Error {
    /// The transport error code to close the connection with.
    pub fn code(&self) -> u64 {
        code::FRAME_ENCODING_ERROR
    }
}

/// An ACK frame. The ranges after the first stay in the packet and are read
/// by [`Ack::ranges`]; they were checked when the frame was parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ack<'a> {
    pub largest: u64,
    /// As sent: scaled by the peer's ack_delay_exponent.
    pub delay: u64,
    /// Packets acknowledged below `largest` in the first range.
    pub first_range: u64,
    /// The ranges after the first: (Gap, ACK Range Length) pairs.
    count: u64,
    rest: &'a [u8],
    /// ECT(0), ECT(1) and ECN-CE counts (type 0x03 only).
    pub ecn: Option<Ecn>,
}

/// ECN counts (RFC 9000, section 19.3.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ecn {
    pub ect0: u64,
    pub ect1: u64,
    pub ce: u64,
}

impl<'a> Ack<'a> {
    /// The acknowledged packet numbers, largest range first.
    pub fn ranges(&self) -> AckRanges<'a> {
        AckRanges {
            next: (self.largest.checked_sub(self.first_range)).map(|s| s..=self.largest),
            count: self.count,
            rest: self.rest,
        }
    }

    /// The smallest packet number the frame acknowledges.
    pub fn smallest(&self) -> u64 {
        self.ranges().last().map_or(0, |r| *r.start())
    }

    fn body_len(&self) -> usize {
        vlen(self.largest)
            + vlen(self.delay)
            + vlen(self.count)
            + vlen(self.first_range)
            + self.rest.len()
            + self
                .ecn
                .map_or(0, |e| vlen(e.ect0) + vlen(e.ect1) + vlen(e.ce))
    }
}

/// The ranges of an [`Ack`], largest first.
#[derive(Clone, Debug)]
pub struct AckRanges<'a> {
    next: Option<RangeInclusive<u64>>,
    count: u64,
    rest: &'a [u8],
}

impl Iterator for AckRanges<'_> {
    type Item = RangeInclusive<u64>;

    fn next(&mut self) -> Option<RangeInclusive<u64>> {
        let cur = self.next.take()?;
        if self.count > 0 {
            self.count -= 1;
            // Checked when the frame was parsed; a failure here ends the
            // iteration rather than panicking.
            let mut r = Reader { buf: self.rest };
            if let (Ok(gap), Ok(len)) = (r.var(), r.var()) {
                self.rest = r.buf;
                let largest = cur.start().checked_sub(gap.saturating_add(2));
                self.next = largest.and_then(|l| Some(l.checked_sub(len)?..=l));
            }
        }
        Some(cur)
    }
}

/// A STREAM frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stream<'a> {
    pub id: u64,
    pub offset: u64,
    pub data: &'a [u8],
    pub fin: bool,
}

/// A CONNECTION_CLOSE frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Close<'a> {
    pub error: u64,
    /// `Some` (type 0x1c): a transport error, with the type of the frame
    /// that caused it (0 if none). `None` (0x1d): an application error.
    pub frame_type: Option<u64>,
    pub reason: &'a [u8],
}

/// One frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame<'a> {
    /// A run of PADDING bytes, as long as it is.
    Padding(usize),
    Ping,
    Ack(Ack<'a>),
    ResetStream {
        id: u64,
        error: u64,
        final_size: u64,
    },
    StopSending {
        id: u64,
        error: u64,
    },
    Crypto {
        offset: u64,
        data: &'a [u8],
    },
    NewToken(&'a [u8]),
    Stream(Stream<'a>),
    MaxData(u64),
    MaxStreamData {
        id: u64,
        max: u64,
    },
    MaxStreams {
        dir: Dir,
        max: u64,
    },
    DataBlocked(u64),
    StreamDataBlocked {
        id: u64,
        limit: u64,
    },
    StreamsBlocked {
        dir: Dir,
        limit: u64,
    },
    NewConnectionId {
        seq: u64,
        retire_prior_to: u64,
        cid: &'a [u8],
        reset_token: &'a [u8; RESET_TOKEN_LEN],
    },
    RetireConnectionId(u64),
    PathChallenge([u8; 8]),
    PathResponse([u8; 8]),
    ConnectionClose(Close<'a>),
    HandshakeDone,
    /// An unreliable datagram (RFC 9221).
    Datagram(&'a [u8]),
    /// One without a length, which only the end of the packet ends.
    LastDatagram(&'a [u8]),
    /// draft-ietf-quic-ack-frequency, section 4.
    AckFrequency {
        seq: u64,
        ack_eliciting_threshold: u64,
        /// Microseconds.
        request_max_ack_delay: u64,
        reordering_threshold: u64,
    },
    ImmediateAck,
}

fn vlen(v: u64) -> usize {
    varint::size(v).unwrap_or(8)
}

struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    fn var(&mut self) -> Result<u64, Malformed> {
        let (v, n) = varint::decode(self.buf).ok_or(Malformed::Truncated)?;
        self.buf = &self.buf[n..];
        Ok(v)
    }
    fn take(&mut self, n: u64) -> Result<&'a [u8], Malformed> {
        let n = usize::try_from(n).map_err(|_| Malformed::Truncated)?;
        if n > self.buf.len() {
            return Err(Malformed::Truncated);
        }
        let (head, tail) = self.buf.split_at(n);
        self.buf = tail;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Result<&'a [u8; N], Malformed> {
        Ok(self.take(N as u64)?.try_into().expect("N bytes"))
    }
}

/// Writes into a buffer the caller sized with [`Frame::len`]: never out of
/// room, so it does not check.
struct Writer<'a> {
    buf: &'a mut [u8],
    at: usize,
}

impl Writer<'_> {
    fn var(&mut self, v: u64) {
        // Values come from frames that were parsed or built from u62s; a
        // larger one is clamped to the largest a varint holds.
        self.at += varint::encode(v.min(varint::MAX), &mut self.buf[self.at..]).expect("room");
    }
    fn bytes(&mut self, b: &[u8]) {
        self.buf[self.at..self.at + b.len()].copy_from_slice(b);
        self.at += b.len();
    }
}

/// Parses the frame at the front of `payload` (a decrypted packet's
/// payload): the frame and the bytes it took.
pub fn parse(payload: &[u8]) -> Result<(Frame<'_>, usize), Error> {
    let Some((t, _)) = varint::decode(payload) else {
        return Err(Error {
            frame_type: 0,
            reason: Malformed::Truncated,
        });
    };
    let mut r = Reader { buf: payload };
    let frame = parse_body(t, &mut r).map_err(|reason| Error {
        frame_type: t,
        reason,
    })?;
    Ok((frame, payload.len() - r.buf.len()))
}

/// How many zeros `b` starts with, sixteen at a time: each datagram of a
/// handshake and each path MTU probe is padded with up to a thousand.
fn zeros(b: &[u8]) -> usize {
    let wide = |c: &&[u8]| u128::from_ne_bytes((*c).try_into().expect("sixteen bytes")) == 0;
    let whole = 16 * b.chunks_exact(16).take_while(wide).count();
    whole + b[whole..].iter().take_while(|&&b| b == 0).count()
}

fn parse_body<'a>(t: u64, r: &mut Reader<'a>) -> Result<Frame<'a>, Malformed> {
    r.var()?;
    Ok(match t {
        ty::PADDING => {
            let more = zeros(r.buf);
            r.buf = &r.buf[more..];
            Frame::Padding(1 + more)
        }
        ty::PING => Frame::Ping,
        ty::ACK | ty::ACK_ECN => {
            let largest = r.var()?;
            let delay = r.var()?;
            let count = r.var()?;
            let first_range = r.var()?;
            let mut smallest = largest
                .checked_sub(first_range)
                .ok_or(Malformed::AckRange)?;
            let start = r.buf;
            // Each range takes at least two bytes, so the loop is bounded
            // by the packet, whatever the count claims.
            for _ in 0..count {
                let gap = r.var()?;
                let len = r.var()?;
                let l = smallest
                    .checked_sub(gap.saturating_add(2))
                    .ok_or(Malformed::AckRange)?;
                smallest = l.checked_sub(len).ok_or(Malformed::AckRange)?;
            }
            let rest = &start[..start.len() - r.buf.len()];
            let ecn = if t == ty::ACK_ECN {
                Some(Ecn {
                    ect0: r.var()?,
                    ect1: r.var()?,
                    ce: r.var()?,
                })
            } else {
                None
            };
            Frame::Ack(Ack {
                largest,
                delay,
                first_range,
                count,
                rest,
                ecn,
            })
        }
        ty::RESET_STREAM => Frame::ResetStream {
            id: r.var()?,
            error: r.var()?,
            final_size: r.var()?,
        },
        ty::STOP_SENDING => Frame::StopSending {
            id: r.var()?,
            error: r.var()?,
        },
        ty::CRYPTO => {
            let offset = r.var()?;
            let len = r.var()?;
            let data = r.take(len)?;
            check_end(offset, data)?;
            Frame::Crypto { offset, data }
        }
        ty::NEW_TOKEN => {
            let len = r.var()?;
            if len == 0 {
                return Err(Malformed::EmptyToken);
            }
            Frame::NewToken(r.take(len)?)
        }
        0x08..=0x0f => {
            let id = r.var()?;
            let offset = if t & 0x04 != 0 { r.var()? } else { 0 };
            let data = if t & 0x02 != 0 {
                let len = r.var()?;
                r.take(len)?
            } else {
                std::mem::take(&mut r.buf)
            };
            check_end(offset, data)?;
            Frame::Stream(Stream {
                id,
                offset,
                data,
                fin: t & 0x01 != 0,
            })
        }
        ty::MAX_DATA => Frame::MaxData(r.var()?),
        ty::MAX_STREAM_DATA => Frame::MaxStreamData {
            id: r.var()?,
            max: r.var()?,
        },
        ty::MAX_STREAMS_BIDI | ty::MAX_STREAMS_UNI => Frame::MaxStreams {
            dir: dir(t, ty::MAX_STREAMS_BIDI),
            max: streams(r.var()?)?,
        },
        ty::DATA_BLOCKED => Frame::DataBlocked(r.var()?),
        ty::STREAM_DATA_BLOCKED => Frame::StreamDataBlocked {
            id: r.var()?,
            limit: r.var()?,
        },
        ty::STREAMS_BLOCKED_BIDI | ty::STREAMS_BLOCKED_UNI => Frame::StreamsBlocked {
            dir: dir(t, ty::STREAMS_BLOCKED_BIDI),
            limit: streams(r.var()?)?,
        },
        ty::NEW_CONNECTION_ID => {
            let seq = r.var()?;
            let retire_prior_to = r.var()?;
            let len = r.take(1)?[0];
            if len == 0 || usize::from(len) > super::packet::MAX_CID {
                return Err(Malformed::CidLength);
            }
            let cid = r.take(u64::from(len))?;
            let reset_token = r.array()?;
            if retire_prior_to > seq {
                return Err(Malformed::RetirePriorTo);
            }
            Frame::NewConnectionId {
                seq,
                retire_prior_to,
                cid,
                reset_token,
            }
        }
        ty::RETIRE_CONNECTION_ID => Frame::RetireConnectionId(r.var()?),
        ty::PATH_CHALLENGE => Frame::PathChallenge(*r.array()?),
        ty::PATH_RESPONSE => Frame::PathResponse(*r.array()?),
        ty::CONNECTION_CLOSE | ty::CONNECTION_CLOSE_APP => {
            let error = r.var()?;
            let frame_type = if t == ty::CONNECTION_CLOSE {
                Some(r.var()?)
            } else {
                None
            };
            let len = r.var()?;
            Frame::ConnectionClose(Close {
                error,
                frame_type,
                reason: r.take(len)?,
            })
        }
        ty::HANDSHAKE_DONE => Frame::HandshakeDone,
        ty::IMMEDIATE_ACK => Frame::ImmediateAck,
        0x30 => Frame::LastDatagram(std::mem::take(&mut r.buf)),
        0x31 => {
            let len = r.var()?;
            Frame::Datagram(r.take(len)?)
        }
        ty::ACK_FREQUENCY => Frame::AckFrequency {
            seq: r.var()?,
            ack_eliciting_threshold: r.var()?,
            request_max_ack_delay: r.var()?,
            reordering_threshold: r.var()?,
        },
        _ => return Err(Malformed::UnknownType),
    })
}

fn check_end(offset: u64, data: &[u8]) -> Result<(), Malformed> {
    match offset.checked_add(data.len() as u64) {
        Some(end) if end <= varint::MAX => Ok(()),
        _ => Err(Malformed::OffsetTooLarge),
    }
}

fn dir(t: u64, bidi: u64) -> Dir {
    if t == bidi {
        Dir::Bi
    } else {
        Dir::Uni
    }
}

fn streams(n: u64) -> Result<u64, Malformed> {
    if n > MAX_STREAMS {
        return Err(Malformed::StreamLimit);
    }
    Ok(n)
}

/// The frames of a decrypted packet payload, in order. After an error it
/// yields nothing more: the connection closes.
pub struct Frames<'a> {
    rest: &'a [u8],
}

/// Iterates over the frames of `payload`.
pub fn frames(payload: &[u8]) -> Frames<'_> {
    Frames { rest: payload }
}

impl<'a> Iterator for Frames<'a> {
    type Item = Result<Frame<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        match parse(self.rest) {
            Ok((f, n)) => {
                self.rest = &self.rest[n..];
                Some(Ok(f))
            }
            Err(e) => {
                self.rest = &[];
                Some(Err(e))
            }
        }
    }
}

impl Frame<'_> {
    /// The frame's type as it is encoded by [`Frame::encode`].
    pub fn ty(&self) -> u64 {
        match self {
            Frame::Padding(_) => ty::PADDING,
            Frame::Ping => ty::PING,
            Frame::Ack(a) => {
                if a.ecn.is_some() {
                    ty::ACK_ECN
                } else {
                    ty::ACK
                }
            }
            Frame::ResetStream { .. } => ty::RESET_STREAM,
            Frame::StopSending { .. } => ty::STOP_SENDING,
            Frame::Crypto { .. } => ty::CRYPTO,
            Frame::NewToken(_) => ty::NEW_TOKEN,
            Frame::Stream(s) => stream_type(s.offset, true, s.fin),
            Frame::MaxData(_) => ty::MAX_DATA,
            Frame::MaxStreamData { .. } => ty::MAX_STREAM_DATA,
            Frame::MaxStreams { dir: Dir::Bi, .. } => ty::MAX_STREAMS_BIDI,
            Frame::MaxStreams { dir: Dir::Uni, .. } => ty::MAX_STREAMS_UNI,
            Frame::DataBlocked(_) => ty::DATA_BLOCKED,
            Frame::StreamDataBlocked { .. } => ty::STREAM_DATA_BLOCKED,
            Frame::StreamsBlocked { dir: Dir::Bi, .. } => ty::STREAMS_BLOCKED_BIDI,
            Frame::StreamsBlocked { dir: Dir::Uni, .. } => ty::STREAMS_BLOCKED_UNI,
            Frame::NewConnectionId { .. } => ty::NEW_CONNECTION_ID,
            Frame::RetireConnectionId(_) => ty::RETIRE_CONNECTION_ID,
            Frame::PathChallenge(_) => ty::PATH_CHALLENGE,
            Frame::PathResponse(_) => ty::PATH_RESPONSE,
            Frame::ConnectionClose(c) => {
                if c.frame_type.is_some() {
                    ty::CONNECTION_CLOSE
                } else {
                    ty::CONNECTION_CLOSE_APP
                }
            }
            Frame::HandshakeDone => ty::HANDSHAKE_DONE,
            Frame::Datagram(_) => ty::DATAGRAM | 1,
            Frame::LastDatagram(_) => ty::DATAGRAM,
            Frame::AckFrequency { .. } => ty::ACK_FREQUENCY,
            Frame::ImmediateAck => ty::IMMEDIATE_ACK,
        }
    }

    /// Whether the frame makes the receiver acknowledge the packet (RFC
    /// 9002, section 2): every frame but ACK, PADDING and CONNECTION_CLOSE.
    pub fn ack_eliciting(&self) -> bool {
        !matches!(
            self,
            Frame::Padding(_) | Frame::Ack(_) | Frame::ConnectionClose(_)
        )
    }

    /// Whether the frame may be sent on a path being probed (RFC 9000,
    /// section 9.1).
    pub fn probing(&self) -> bool {
        matches!(
            self,
            Frame::Padding(_)
                | Frame::PathChallenge(_)
                | Frame::PathResponse(_)
                | Frame::NewConnectionId { .. }
        )
    }

    /// Whether a packet of `kind` may carry the frame (RFC 9000, table 3;
    /// RFC 9221, section 4). Receiving one where it may not be is a
    /// connection error of type PROTOCOL_VIOLATION.
    pub fn allowed_in(&self, kind: Kind) -> bool {
        match kind {
            Kind::Initial | Kind::Handshake => matches!(
                self,
                Frame::Padding(_)
                    | Frame::Ping
                    | Frame::Ack(_)
                    | Frame::Crypto { .. }
                    | Frame::ConnectionClose(Close {
                        frame_type: Some(_),
                        ..
                    })
            ),
            Kind::ZeroRtt => !matches!(
                self,
                Frame::Ack(_)
                    | Frame::Crypto { .. }
                    | Frame::HandshakeDone
                    | Frame::NewToken(_)
                    | Frame::PathResponse(_)
                    | Frame::RetireConnectionId(_)
            ),
            Kind::Short => true,
            Kind::Retry | Kind::VersionNegotiation | Kind::UnknownVersion => false,
        }
    }

    /// Bytes [`Frame::encode`] writes.
    pub fn len(&self) -> usize {
        let t = vlen(self.ty());
        t + match *self {
            Frame::Padding(n) => n.max(1) - 1,
            Frame::Ping | Frame::HandshakeDone | Frame::ImmediateAck => 0,
            Frame::Ack(ref a) => a.body_len(),
            Frame::ResetStream {
                id,
                error,
                final_size,
            } => vlen(id) + vlen(error) + vlen(final_size),
            Frame::StopSending { id, error } => vlen(id) + vlen(error),
            Frame::Crypto { offset, data } => vlen(offset) + prefixed(data),
            Frame::NewToken(data) | Frame::Datagram(data) => prefixed(data),
            Frame::LastDatagram(data) => data.len(),
            Frame::Stream(s) => {
                vlen(s.id) + if s.offset > 0 { vlen(s.offset) } else { 0 } + prefixed(s.data)
            }
            Frame::MaxData(v)
            | Frame::DataBlocked(v)
            | Frame::RetireConnectionId(v)
            | Frame::MaxStreams { max: v, .. }
            | Frame::StreamsBlocked { limit: v, .. } => vlen(v),
            Frame::MaxStreamData { id, max: v } | Frame::StreamDataBlocked { id, limit: v } => {
                vlen(id) + vlen(v)
            }
            Frame::NewConnectionId {
                seq,
                retire_prior_to,
                cid,
                ..
            } => vlen(seq) + vlen(retire_prior_to) + 1 + cid.len() + RESET_TOKEN_LEN,
            Frame::PathChallenge(_) | Frame::PathResponse(_) => 8,
            Frame::ConnectionClose(c) => {
                vlen(c.error) + c.frame_type.map_or(0, vlen) + prefixed(c.reason)
            }
            Frame::AckFrequency {
                seq,
                ack_eliciting_threshold,
                request_max_ack_delay,
                reordering_threshold,
            } => {
                vlen(seq)
                    + vlen(ack_eliciting_threshold)
                    + vlen(request_max_ack_delay)
                    + vlen(reordering_threshold)
            }
        }
    }

    /// Always false: a frame takes at least its type byte. (For clippy's
    /// `len_without_is_empty`.)
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Writes the frame at the front of `out`: the bytes written, or `None`
    /// (and nothing written) if it does not fit. STREAM and DATAGRAM frames
    /// carry their length; [`write_stream_header`] writes a last STREAM
    /// frame without one.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let len = self.len();
        let buf = out.get_mut(..len)?;
        let mut w = Writer { buf, at: 0 };
        w.var(self.ty());
        match *self {
            Frame::Padding(n) => {
                let pad = n.max(1) - 1;
                w.buf[w.at..w.at + pad].fill(0);
                w.at += pad;
            }
            Frame::Ping | Frame::HandshakeDone | Frame::ImmediateAck => {}
            Frame::Ack(ref a) => {
                w.var(a.largest);
                w.var(a.delay);
                w.var(a.count);
                w.var(a.first_range);
                w.bytes(a.rest);
                if let Some(e) = a.ecn {
                    w.var(e.ect0);
                    w.var(e.ect1);
                    w.var(e.ce);
                }
            }
            Frame::ResetStream {
                id,
                error,
                final_size,
            } => {
                w.var(id);
                w.var(error);
                w.var(final_size);
            }
            Frame::StopSending { id, error } => {
                w.var(id);
                w.var(error);
            }
            Frame::Crypto { offset, data } => {
                w.var(offset);
                w.var(data.len() as u64);
                w.bytes(data);
            }
            Frame::NewToken(data) | Frame::Datagram(data) => {
                w.var(data.len() as u64);
                w.bytes(data);
            }
            Frame::LastDatagram(data) => w.bytes(data),
            Frame::Stream(s) => {
                w.var(s.id);
                if s.offset > 0 {
                    w.var(s.offset);
                }
                w.var(s.data.len() as u64);
                w.bytes(s.data);
            }
            Frame::MaxData(v)
            | Frame::DataBlocked(v)
            | Frame::RetireConnectionId(v)
            | Frame::MaxStreams { max: v, .. }
            | Frame::StreamsBlocked { limit: v, .. } => w.var(v),
            Frame::MaxStreamData { id, max: v } | Frame::StreamDataBlocked { id, limit: v } => {
                w.var(id);
                w.var(v);
            }
            Frame::NewConnectionId {
                seq,
                retire_prior_to,
                cid,
                reset_token,
            } => {
                w.var(seq);
                w.var(retire_prior_to);
                w.bytes(&[cid.len() as u8]);
                w.bytes(cid);
                w.bytes(reset_token);
            }
            Frame::PathChallenge(d) | Frame::PathResponse(d) => w.bytes(&d),
            Frame::ConnectionClose(c) => {
                w.var(c.error);
                if let Some(t) = c.frame_type {
                    w.var(t);
                }
                w.var(c.reason.len() as u64);
                w.bytes(c.reason);
            }
            Frame::AckFrequency {
                seq,
                ack_eliciting_threshold,
                request_max_ack_delay,
                reordering_threshold,
            } => {
                w.var(seq);
                w.var(ack_eliciting_threshold);
                w.var(request_max_ack_delay);
                w.var(reordering_threshold);
            }
        }
        debug_assert_eq!(w.at, len);
        Some(len)
    }
}

fn prefixed(data: &[u8]) -> usize {
    vlen(data.len() as u64) + data.len()
}

fn stream_type(offset: u64, with_len: bool, fin: bool) -> u64 {
    ty::STREAM | u64::from(offset > 0) << 2 | u64::from(with_len) << 1 | u64::from(fin)
}

/// Bytes of a STREAM frame's header (type, ID, offset and, `with_len`, the
/// length of `data_len` bytes): what a packet builder subtracts from the
/// room left before choosing how much stream data fits.
pub fn stream_header_len(id: u64, offset: u64, data_len: usize, with_len: bool) -> usize {
    1 + vlen(id)
        + if offset > 0 { vlen(offset) } else { 0 }
        + if with_len { vlen(data_len as u64) } else { 0 }
}

/// Writes a STREAM frame's header for `data_len` bytes of data at `offset`,
/// which the caller copies (or reads from the socket's buffer) right after
/// it. Without `with_len` the frame runs to the end of the packet, so it
/// must be the packet's last. `None` (nothing written) if the header does
/// not fit.
pub fn write_stream_header(
    out: &mut [u8],
    id: u64,
    offset: u64,
    data_len: usize,
    with_len: bool,
    fin: bool,
) -> Option<usize> {
    let len = stream_header_len(id, offset, data_len, with_len);
    let mut w = Writer {
        buf: out.get_mut(..len)?,
        at: 0,
    };
    w.var(stream_type(offset, with_len, fin));
    w.var(id);
    if offset > 0 {
        w.var(offset);
    }
    if with_len {
        w.var(data_len as u64);
    }
    Some(len)
}

/// Writes an ACK frame for `ranges` (disjoint, largest first, each
/// `smallest..=largest`), as many of them as fit in `out` (the first one
/// always, or nothing): the bytes written and the ranges they cover. ACK
/// ranges beyond the room are left for the next packet, as RFC 9000,
/// section 13.2.4 allows. `None` if `ranges` is empty or out of order, or
/// not even the first range fits.
pub fn write_ack(
    out: &mut [u8],
    ranges: &[RangeInclusive<u64>],
    delay: u64,
    ecn: Option<Ecn>,
) -> Option<(usize, usize)> {
    let first = ranges.first()?;
    if first.start() > first.end() || *first.end() > varint::MAX {
        return None;
    }
    let ecn_len = ecn.map_or(0, |e| vlen(e.ect0) + vlen(e.ect1) + vlen(e.ce));
    let fixed = 1 + vlen(*first.end()) + vlen(delay) + vlen(first.end() - first.start()) + ecn_len;
    // Fit the ranges first, then size the count field for how many fit.
    let mut body = 0;
    let mut n = 0;
    let mut prev = *first.start();
    for r in &ranges[1..] {
        if r.start() > r.end() || prev < 2 || *r.end() > prev - 2 {
            return None;
        }
        let gap = prev - r.end() - 2;
        let add = vlen(gap) + vlen(r.end() - r.start());
        if fixed + vlen(n as u64 + 1) + body + add > out.len() {
            break;
        }
        body += add;
        n += 1;
        prev = *r.start();
    }
    let total = fixed + vlen(n as u64) + body;
    let mut w = Writer {
        buf: out.get_mut(..total)?,
        at: 0,
    };
    w.var(if ecn.is_some() { ty::ACK_ECN } else { ty::ACK });
    w.var(*first.end());
    w.var(delay);
    w.var(n as u64);
    w.var(first.end() - first.start());
    let mut prev = *first.start();
    for r in &ranges[1..=n] {
        w.var(prev - r.end() - 2);
        w.var(r.end() - r.start());
        prev = *r.start();
    }
    if let Some(e) = ecn {
        w.var(e.ect0);
        w.var(e.ect1);
        w.var(e.ce);
    }
    debug_assert_eq!(w.at, total);
    Some((total, n + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(bytes: &[u8]) -> Frame<'_> {
        let (f, n) = parse(bytes).unwrap();
        assert_eq!(n, bytes.len(), "{f:?}");
        f
    }

    #[test]
    fn padding_ends_at_the_first_other_byte() {
        for n in 1..100 {
            for end in [1, 0x80] {
                let mut b = vec![0; n];
                assert_eq!(parse(&b).unwrap(), (Frame::Padding(n), n));
                b.extend([end, 0, 0, 1]);
                assert_eq!(parse(&b).unwrap(), (Frame::Padding(n), n));
            }
        }
    }

    fn roundtrip(f: Frame<'_>) {
        let mut out = vec![0; f.len()];
        assert_eq!(f.encode(&mut out), Some(f.len()));
        assert_eq!(one(&out), f);
        assert_eq!(f.encode(&mut out[..f.len() - 1]), None);
    }

    #[test]
    fn every_frame_round_trips() {
        let token = [7; 16];
        let ack_rest = [0x01, 0x02];
        let frames = [
            Frame::Padding(1),
            Frame::Padding(40),
            Frame::Ping,
            Frame::Ack(Ack {
                largest: 100,
                delay: 3,
                first_range: 4,
                count: 1,
                rest: &ack_rest,
                ecn: None,
            }),
            Frame::Ack(Ack {
                largest: 9,
                delay: 0,
                first_range: 9,
                count: 0,
                rest: &[],
                ecn: Some(Ecn {
                    ect0: 1,
                    ect1: 2,
                    ce: 3,
                }),
            }),
            Frame::ResetStream {
                id: 4,
                error: 77,
                final_size: 1 << 40,
            },
            Frame::StopSending { id: 8, error: 1 },
            Frame::Crypto {
                offset: 0,
                data: b"hello",
            },
            Frame::NewToken(b"tok"),
            Frame::Stream(Stream {
                id: 0,
                offset: 0,
                data: b"",
                fin: true,
            }),
            Frame::Stream(Stream {
                id: 1 << 30,
                offset: 1 << 50,
                data: b"abc",
                fin: false,
            }),
            Frame::MaxData(1 << 61),
            Frame::MaxStreamData { id: 3, max: 64 },
            Frame::MaxStreams {
                dir: Dir::Bi,
                max: MAX_STREAMS,
            },
            Frame::MaxStreams {
                dir: Dir::Uni,
                max: 3,
            },
            Frame::DataBlocked(5),
            Frame::StreamDataBlocked { id: 2, limit: 9 },
            Frame::StreamsBlocked {
                dir: Dir::Bi,
                limit: 0,
            },
            Frame::StreamsBlocked {
                dir: Dir::Uni,
                limit: 100,
            },
            Frame::NewConnectionId {
                seq: 2,
                retire_prior_to: 1,
                cid: &[1, 2, 3, 4, 5, 6, 7, 8],
                reset_token: &token,
            },
            Frame::RetireConnectionId(1),
            Frame::PathChallenge(*b"12345678"),
            Frame::PathResponse(*b"87654321"),
            Frame::ConnectionClose(Close {
                error: code::PROTOCOL_VIOLATION,
                frame_type: Some(ty::STREAM),
                reason: b"bad",
            }),
            Frame::ConnectionClose(Close {
                error: 0x0101,
                frame_type: None,
                reason: b"",
            }),
            Frame::HandshakeDone,
            Frame::Datagram(b"dgram"),
            Frame::LastDatagram(b"dgram"),
            Frame::AckFrequency {
                seq: 1,
                ack_eliciting_threshold: 10,
                request_max_ack_delay: 25_000,
                reordering_threshold: 1,
            },
            Frame::ImmediateAck,
        ];
        for f in frames {
            roundtrip(f);
        }
    }

    #[test]
    fn a_packet_of_frames_is_walked_in_order() {
        // PING, a PADDING run, an ACK, then a STREAM frame without length
        // that takes the rest.
        let payload = [
            0x01, 0x00, 0x00, 0x00, 0x02, 0x05, 0x00, 0x00, 0x01, 0x08, 0x04, b'h', b'i',
        ];
        let got: Vec<_> = frames(&payload).map(Result::unwrap).collect();
        assert_eq!(got.len(), 4);
        assert_eq!(got[0], Frame::Ping);
        assert_eq!(got[1], Frame::Padding(3));
        let Frame::Ack(a) = got[2] else {
            panic!("{:?}", got[2])
        };
        assert!(a.ranges().eq(std::iter::once(4..=5)));
        assert_eq!(
            got[3],
            Frame::Stream(Stream {
                id: 4,
                offset: 0,
                data: b"hi",
                fin: false,
            })
        );
    }

    #[test]
    fn ack_ranges_are_checked_when_parsed() {
        // largest 10, first range 2 (8..=10), gap 1 (skips 6..=7), length 3
        // (2..=5).
        let a = [0x02, 10, 0, 1, 2, 1, 3];
        let Frame::Ack(ack) = one(&a) else { panic!() };
        assert_eq!(ack.ranges().collect::<Vec<_>>(), [8..=10, 2..=5]);
        assert_eq!(ack.smallest(), 2);
        // A first range below 0.
        let e = parse(&[0x02, 3, 0, 0, 4]).unwrap_err();
        assert_eq!(e.reason, Malformed::AckRange);
        assert_eq!(e.code(), code::FRAME_ENCODING_ERROR);
        // A gap below 0, and a length below 0.
        assert_eq!(
            parse(&[0x02, 10, 0, 1, 8, 1, 0]).unwrap_err().reason,
            Malformed::AckRange
        );
        assert_eq!(
            parse(&[0x02, 10, 0, 1, 2, 1, 6]).unwrap_err().reason,
            Malformed::AckRange
        );
        // 2..=5 is fine, exactly down to packet 0 too.
        one(&[0x02, 10, 0, 1, 2, 1, 5]);
        // A count far above what the packet holds is cut short, cheaply.
        let mut huge = vec![0x02, 0x40 | 0x3f, 0xff, 0, 0xbf, 0xff, 0xff, 0xff, 0];
        huge.extend_from_slice(&[0; 64]);
        assert_eq!(parse(&huge).unwrap_err().reason, Malformed::Truncated);
    }

    #[test]
    fn acks_are_written_to_the_room_there_is() {
        let ranges: Vec<_> = (0..100u64).rev().map(|i| i * 10 + 2..=i * 10 + 5).collect();
        let mut out = [0; 1200];
        let (n, covered) = write_ack(&mut out, &ranges, 7, None).unwrap();
        assert_eq!(covered, 100);
        let Frame::Ack(a) = one(&out[..n]) else {
            panic!()
        };
        assert_eq!(a.ranges().collect::<Vec<_>>(), ranges);
        assert_eq!(a.delay, 7);
        // Room for a few only: the largest are kept.
        let (n, covered) = write_ack(&mut out[..20], &ranges, 7, None).unwrap();
        assert!(covered > 1 && covered < 100);
        let Frame::Ack(a) = one(&out[..n]) else {
            panic!()
        };
        assert_eq!(a.ranges().collect::<Vec<_>>(), &ranges[..covered]);
        // Overlapping or out of order ranges are refused.
        assert_eq!(write_ack(&mut out, &[5..=9, 4..=4], 0, None), None);
        assert_eq!(write_ack(&mut out, &[5..=9, 10..=12], 0, None), None);
        assert_eq!(write_ack(&mut out, &[], 0, None), None);
        assert_eq!(
            write_ack(&mut out[..3], std::slice::from_ref(&(5..=9)), 0, None),
            None
        );
        // Adjacent ranges need a gap of at least one packet: 5..=9 then
        // 0..=3 (gap 0 means one missing packet, 4).
        let (n, _) = write_ack(&mut out, &[5..=9, 0..=3], 0, None).unwrap();
        let Frame::Ack(a) = one(&out[..n]) else {
            panic!()
        };
        assert_eq!(a.ranges().collect::<Vec<_>>(), [5..=9, 0..=3]);
    }

    #[test]
    fn stream_headers_are_written_for_data_copied_after() {
        let mut out = [0; 64];
        let h = write_stream_header(&mut out, 4, 1000, 3, false, true).unwrap();
        assert_eq!(h, stream_header_len(4, 1000, 3, false));
        out[h..h + 3].copy_from_slice(b"end");
        let f = one(&out[..h + 3]);
        assert_eq!(
            f,
            Frame::Stream(Stream {
                id: 4,
                offset: 1000,
                data: b"end",
                fin: true,
            })
        );
        let h = write_stream_header(&mut out, 4, 0, 3, true, false).unwrap();
        assert_eq!(out[0], 0x0a);
        out[h..h + 3].copy_from_slice(b"abc");
        assert_eq!(parse(&out[..h + 3 + 5]).unwrap().1, h + 3);
        assert_eq!(
            write_stream_header(&mut out[..2], 4, 1000, 3, true, false),
            None
        );
    }

    #[test]
    fn limits_of_rfc_9000_are_enforced() {
        let reason = |b: &[u8]| parse(b).unwrap_err().reason;
        // Stream data past 2^62 - 1.
        assert_eq!(
            reason(&[0x0e, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1, b'x']),
            Malformed::OffsetTooLarge
        );
        one(&[
            0x0e, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 1, b'x',
        ]);
        assert_eq!(
            reason(&[0x06, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1, b'x']),
            Malformed::OffsetTooLarge
        );
        // MAX_STREAMS above 2^60.
        let over = (MAX_STREAMS + 1) | 0xc000_0000_0000_0000;
        let mut b = vec![0x12];
        b.extend_from_slice(&over.to_be_bytes());
        assert_eq!(reason(&b), Malformed::StreamLimit);
        b[0] = 0x17;
        assert_eq!(reason(&b), Malformed::StreamLimit);
        // NEW_CONNECTION_ID: ID length 0 or 21, Retire Prior To above seq.
        let mut ncid = vec![0x18, 1, 0, 0];
        ncid.extend_from_slice(&[0; 16]);
        assert_eq!(reason(&ncid), Malformed::CidLength);
        ncid[3] = 21;
        assert_eq!(reason(&ncid), Malformed::CidLength);
        let mut ncid = vec![0x18, 1, 2, 1, 9];
        ncid.extend_from_slice(&[0; 16]);
        assert_eq!(reason(&ncid), Malformed::RetirePriorTo);
        ncid[2] = 1;
        one(&ncid);
        // An empty token, an unknown type, a cut frame.
        assert_eq!(reason(&[0x07, 0]), Malformed::EmptyToken);
        let e = parse(&[0x40, 0x21]).unwrap_err();
        assert_eq!((e.frame_type, e.reason), (0x21, Malformed::UnknownType));
        assert_eq!(reason(&[0x1a, 1, 2, 3]), Malformed::Truncated);
        assert_eq!(parse(&[0x40]).unwrap_err().frame_type, 0);
        // A non-shortest frame type is accepted (RFC 9000, section 12.4
        // allows refusing it; every implementation we interoperate with
        // writes the shortest form, and quinn-proto accepts it too).
        assert_eq!(one(&[0x40, 0x01]), Frame::Ping);
    }

    #[test]
    fn frames_are_allowed_where_rfc_9000_table_3_says() {
        let close_app = Frame::ConnectionClose(Close {
            error: 0,
            frame_type: None,
            reason: b"",
        });
        let crypto = Frame::Crypto {
            offset: 0,
            data: b"",
        };
        for k in [Kind::Initial, Kind::Handshake] {
            assert!(crypto.allowed_in(k) && Frame::Ping.allowed_in(k));
            assert!(!close_app.allowed_in(k));
            assert!(!Frame::HandshakeDone.allowed_in(k));
            assert!(!Frame::Datagram(b"").allowed_in(k));
        }
        assert!(!crypto.allowed_in(Kind::ZeroRtt));
        assert!(!Frame::HandshakeDone.allowed_in(Kind::ZeroRtt));
        assert!(Frame::Datagram(b"").allowed_in(Kind::ZeroRtt));
        assert!(close_app.allowed_in(Kind::ZeroRtt));
        assert!(Frame::HandshakeDone.allowed_in(Kind::Short));
        assert!(!Frame::Ack(Ack {
            largest: 0,
            delay: 0,
            first_range: 0,
            count: 0,
            rest: &[],
            ecn: None
        })
        .ack_eliciting());
        assert!(Frame::Ping.ack_eliciting() && !Frame::Padding(3).ack_eliciting());
        assert!(Frame::PathChallenge([0; 8]).probing() && !Frame::Ping.probing());
    }
}
