//! Transport parameters (RFC 9000, section 18), with the extensions giong
//! speaks: version information (RFC 9368), datagrams (RFC 9221), greasing
//! the QUIC bit (RFC 9287) and the ACK frequency extension's min_ack_delay
//! (draft-ietf-quic-ack-frequency).
//!
//! They travel inside the TLS handshake: rustls hands the peer's bytes over
//! (`rustls::quic::Connection::quic_transport_parameters`) and takes ours
//! as a `Vec<u8>` when the connection is made, so [`TransportParams::encode`]
//! writes into one. Decoding checks everything RFC 9000 asks of the
//! parameters on their own; what needs the connection (that
//! initial_source_connection_id matches the packets' Source Connection ID,
//! that original_destination_connection_id and retry_source_connection_id
//! match what the client sent and the Retry it got) is the connection's.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

use super::cid::ConnectionId;
use super::frame::{code, MAX_STREAMS, RESET_TOKEN_LEN};
use super::varint;

/// Parameter IDs.
pub mod id {
    pub const ORIGINAL_DESTINATION_CONNECTION_ID: u64 = 0x00;
    pub const MAX_IDLE_TIMEOUT: u64 = 0x01;
    pub const STATELESS_RESET_TOKEN: u64 = 0x02;
    pub const MAX_UDP_PAYLOAD_SIZE: u64 = 0x03;
    pub const INITIAL_MAX_DATA: u64 = 0x04;
    pub const INITIAL_MAX_STREAM_DATA_BIDI_LOCAL: u64 = 0x05;
    pub const INITIAL_MAX_STREAM_DATA_BIDI_REMOTE: u64 = 0x06;
    pub const INITIAL_MAX_STREAM_DATA_UNI: u64 = 0x07;
    pub const INITIAL_MAX_STREAMS_BIDI: u64 = 0x08;
    pub const INITIAL_MAX_STREAMS_UNI: u64 = 0x09;
    pub const ACK_DELAY_EXPONENT: u64 = 0x0a;
    pub const MAX_ACK_DELAY: u64 = 0x0b;
    pub const DISABLE_ACTIVE_MIGRATION: u64 = 0x0c;
    pub const PREFERRED_ADDRESS: u64 = 0x0d;
    pub const ACTIVE_CONNECTION_ID_LIMIT: u64 = 0x0e;
    pub const INITIAL_SOURCE_CONNECTION_ID: u64 = 0x0f;
    pub const RETRY_SOURCE_CONNECTION_ID: u64 = 0x10;
    /// RFC 9368.
    pub const VERSION_INFORMATION: u64 = 0x11;
    /// RFC 9221.
    pub const MAX_DATAGRAM_FRAME_SIZE: u64 = 0x20;
    /// RFC 9287.
    pub const GREASE_QUIC_BIT: u64 = 0x2ab2;
    /// draft-ietf-quic-ack-frequency.
    pub const MIN_ACK_DELAY: u64 = 0xff04_de1b;
}

/// Which side sent the parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Client,
    Server,
}

/// The server's preferred address (RFC 9000, section 18.2). An address
/// family the server has no address for is `None` (all zero on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreferredAddress {
    pub v4: Option<SocketAddrV4>,
    pub v6: Option<SocketAddrV6>,
    /// Never empty.
    pub cid: ConnectionId,
    pub reset_token: [u8; RESET_TOKEN_LEN],
}

/// Version information (RFC 9368, section 3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionInfo {
    pub chosen: u32,
    /// In the sender's order of preference. Never holds 0.
    pub available: Vec<u32>,
}

/// One endpoint's transport parameters. [`Default`] holds the values RFC
/// 9000 gives an absent parameter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportParams {
    /// Server only.
    pub original_dcid: Option<ConnectionId>,
    /// Milliseconds; 0 for none.
    pub max_idle_timeout: u64,
    /// Server only.
    pub stateless_reset_token: Option<[u8; RESET_TOKEN_LEN]>,
    /// 1200 or more.
    pub max_udp_payload_size: u64,
    pub initial_max_data: u64,
    pub initial_max_stream_data_bidi_local: u64,
    pub initial_max_stream_data_bidi_remote: u64,
    pub initial_max_stream_data_uni: u64,
    /// At most 2^60.
    pub initial_max_streams_bidi: u64,
    /// At most 2^60.
    pub initial_max_streams_uni: u64,
    /// At most 20.
    pub ack_delay_exponent: u64,
    /// Milliseconds, below 2^14.
    pub max_ack_delay: u64,
    pub disable_active_migration: bool,
    /// Server only.
    pub preferred_address: Option<PreferredAddress>,
    /// 2 or more.
    pub active_connection_id_limit: u64,
    /// Required from both sides.
    pub initial_scid: Option<ConnectionId>,
    /// Server only, after a Retry.
    pub retry_scid: Option<ConnectionId>,
    pub version_information: Option<VersionInfo>,
    /// `None`: the sender takes no datagrams.
    pub max_datagram_frame_size: Option<u64>,
    pub grease_quic_bit: bool,
    /// Microseconds, at most `max_ack_delay`. `None`: the sender does not
    /// take ACK_FREQUENCY frames.
    pub min_ack_delay: Option<u64>,
}

impl Default for TransportParams {
    fn default() -> TransportParams {
        TransportParams {
            original_dcid: None,
            max_idle_timeout: 0,
            stateless_reset_token: None,
            max_udp_payload_size: 65_527,
            initial_max_data: 0,
            initial_max_stream_data_bidi_local: 0,
            initial_max_stream_data_bidi_remote: 0,
            initial_max_stream_data_uni: 0,
            initial_max_streams_bidi: 0,
            initial_max_streams_uni: 0,
            ack_delay_exponent: 3,
            max_ack_delay: 25,
            disable_active_migration: false,
            preferred_address: None,
            active_connection_id_limit: 2,
            initial_scid: None,
            retry_scid: None,
            version_information: None,
            max_datagram_frame_size: None,
            grease_quic_bit: false,
            min_ack_delay: None,
        }
    }
}

/// Why the peer's parameters were refused: a connection error of type
/// TRANSPORT_PARAMETER_ERROR ([`Error::code`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Malformed {
    /// The bytes end inside a parameter.
    Truncated,
    /// A parameter sent twice.
    Duplicate,
    /// A server-only parameter from a client.
    ServerOnly,
    /// A value of the wrong length for its parameter (an integer whose
    /// varint does not fill it, a flag with content, a reset token not 16
    /// bytes, a connection ID over 20 bytes).
    Length,
    /// A value out of the range RFC 9000 (or the extension) allows.
    Value,
    /// initial_source_connection_id, or a server's
    /// original_destination_connection_id, is missing.
    Missing,
}

impl Malformed {
    /// A reason phrase for CONNECTION_CLOSE.
    pub fn as_str(self) -> &'static str {
        match self {
            Malformed::Truncated => "transport parameters truncated",
            Malformed::Duplicate => "duplicate transport parameter",
            Malformed::ServerOnly => "server-only transport parameter from a client",
            Malformed::Length => "transport parameter of the wrong length",
            Malformed::Value => "transport parameter value out of range",
            Malformed::Missing => "required transport parameter missing",
        }
    }
}

/// Parameters that could not be taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error {
    /// The parameter at fault (for [`Malformed::Missing`], the one missing).
    pub id: u64,
    pub reason: Malformed,
}

impl Error {
    /// The transport error code to close the connection with.
    pub fn code(&self) -> u64 {
        code::TRANSPORT_PARAMETER_ERROR
    }
}

/// Bit of a known parameter in the set of those seen, to refuse duplicates.
fn bit(id: u64) -> Option<u32> {
    Some(match id {
        0x00..=0x11 => id as u32,
        id::MAX_DATAGRAM_FRAME_SIZE => 18,
        id::GREASE_QUIC_BIT => 19,
        id::MIN_ACK_DELAY => 20,
        _ => return None,
    })
}

fn server_only(id: u64) -> bool {
    matches!(
        id,
        id::ORIGINAL_DESTINATION_CONNECTION_ID
            | id::STATELESS_RESET_TOKEN
            | id::PREFERRED_ADDRESS
            | id::RETRY_SOURCE_CONNECTION_ID
    )
}

fn take<'a>(buf: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if n > buf.len() {
        return None;
    }
    let (head, tail) = buf.split_at(n);
    *buf = tail;
    Some(head)
}

fn var(buf: &mut &[u8]) -> Option<u64> {
    let (v, n) = varint::decode(buf)?;
    *buf = &buf[n..];
    Some(v)
}

/// An integer parameter: one varint filling the value exactly.
fn int(value: &[u8]) -> Result<u64, Malformed> {
    match varint::decode(value) {
        Some((v, n)) if n == value.len() => Ok(v),
        _ => Err(Malformed::Length),
    }
}

fn cid(value: &[u8]) -> Result<ConnectionId, Malformed> {
    ConnectionId::new(value).ok_or(Malformed::Length)
}

fn token(value: &[u8]) -> Result<[u8; RESET_TOKEN_LEN], Malformed> {
    value.try_into().map_err(|_| Malformed::Length)
}

fn range(v: u64, ok: bool) -> Result<u64, Malformed> {
    if ok {
        Ok(v)
    } else {
        Err(Malformed::Value)
    }
}

fn preferred(mut v: &[u8]) -> Result<PreferredAddress, Malformed> {
    let b = &mut v;
    let ip4: [u8; 4] = take(b, 4).ok_or(Malformed::Length)?.try_into().unwrap();
    let port4 = u16::from_be_bytes(take(b, 2).ok_or(Malformed::Length)?.try_into().unwrap());
    let ip6: [u8; 16] = take(b, 16).ok_or(Malformed::Length)?.try_into().unwrap();
    let port6 = u16::from_be_bytes(take(b, 2).ok_or(Malformed::Length)?.try_into().unwrap());
    let len = usize::from(take(b, 1).ok_or(Malformed::Length)?[0]);
    let id = cid(take(b, len).ok_or(Malformed::Length)?)?;
    // A server using zero-length connection IDs sends no preferred
    // address (RFC 9000, section 18.2).
    if id.is_empty() {
        return Err(Malformed::Value);
    }
    let reset_token = token(take(b, RESET_TOKEN_LEN).ok_or(Malformed::Length)?)?;
    if !b.is_empty() {
        return Err(Malformed::Length);
    }
    let v4 = (ip4 != [0; 4] || port4 != 0).then(|| SocketAddrV4::new(Ipv4Addr::from(ip4), port4));
    let v6 =
        (ip6 != [0; 16] || port6 != 0).then(|| SocketAddrV6::new(Ipv6Addr::from(ip6), port6, 0, 0));
    // One family at least, or the parameter says nothing (quinn-proto
    // refuses it too).
    if v4.is_none() && v6.is_none() {
        return Err(Malformed::Value);
    }
    Ok(PreferredAddress {
        v4,
        v6,
        cid: id,
        reset_token,
    })
}

fn versions(v: &[u8]) -> Result<VersionInfo, Malformed> {
    if v.is_empty() || v.len() % 4 != 0 {
        return Err(Malformed::Length);
    }
    let mut words = v
        .chunks_exact(4)
        .map(|c| u32::from_be_bytes(c.try_into().unwrap()));
    let chosen = words.next().unwrap_or(0);
    let available: Vec<u32> = words.collect();
    // RFC 9368, section 3: a zero version is a parsing failure.
    if chosen == 0 || available.contains(&0) {
        return Err(Malformed::Value);
    }
    Ok(VersionInfo { chosen, available })
}

impl TransportParams {
    /// Decodes the parameters `from` sent. Unknown parameters (and the
    /// reserved ones, 31 * N + 27) are skipped.
    pub fn decode(mut buf: &[u8], from: Side) -> Result<TransportParams, Error> {
        let mut p = TransportParams::default();
        let mut seen = 0u32;
        while !buf.is_empty() {
            let truncated = |id| Error {
                id,
                reason: Malformed::Truncated,
            };
            let id = var(&mut buf).ok_or(truncated(0))?;
            let len = var(&mut buf).ok_or(truncated(id))?;
            let value = usize::try_from(len)
                .ok()
                .and_then(|len| take(&mut buf, len))
                .ok_or(truncated(id))?;
            p.set(id, value, from, &mut seen)
                .map_err(|reason| Error { id, reason })?;
        }
        let missing = |id| Error {
            id,
            reason: Malformed::Missing,
        };
        if p.initial_scid.is_none() {
            return Err(missing(id::INITIAL_SOURCE_CONNECTION_ID));
        }
        if from == Side::Server && p.original_dcid.is_none() {
            return Err(missing(id::ORIGINAL_DESTINATION_CONNECTION_ID));
        }
        if let Some(min) = p.min_ack_delay {
            if min > p.max_ack_delay * 1000 {
                return Err(Error {
                    id: id::MIN_ACK_DELAY,
                    reason: Malformed::Value,
                });
            }
        }
        Ok(p)
    }

    fn set(&mut self, id: u64, v: &[u8], from: Side, seen: &mut u32) -> Result<(), Malformed> {
        let Some(b) = bit(id) else {
            return Ok(());
        };
        if *seen & (1 << b) != 0 {
            return Err(Malformed::Duplicate);
        }
        *seen |= 1 << b;
        if from == Side::Client && server_only(id) {
            return Err(Malformed::ServerOnly);
        }
        let flag = |v: &[u8]| {
            if v.is_empty() {
                Ok(true)
            } else {
                Err(Malformed::Length)
            }
        };
        match id {
            id::ORIGINAL_DESTINATION_CONNECTION_ID => self.original_dcid = Some(cid(v)?),
            id::MAX_IDLE_TIMEOUT => self.max_idle_timeout = int(v)?,
            id::STATELESS_RESET_TOKEN => self.stateless_reset_token = Some(token(v)?),
            id::MAX_UDP_PAYLOAD_SIZE => {
                let n = int(v)?;
                self.max_udp_payload_size = range(n, n >= 1200)?;
            }
            id::INITIAL_MAX_DATA => self.initial_max_data = int(v)?,
            id::INITIAL_MAX_STREAM_DATA_BIDI_LOCAL => {
                self.initial_max_stream_data_bidi_local = int(v)?
            }
            id::INITIAL_MAX_STREAM_DATA_BIDI_REMOTE => {
                self.initial_max_stream_data_bidi_remote = int(v)?
            }
            id::INITIAL_MAX_STREAM_DATA_UNI => self.initial_max_stream_data_uni = int(v)?,
            id::INITIAL_MAX_STREAMS_BIDI => {
                let n = int(v)?;
                self.initial_max_streams_bidi = range(n, n <= MAX_STREAMS)?;
            }
            id::INITIAL_MAX_STREAMS_UNI => {
                let n = int(v)?;
                self.initial_max_streams_uni = range(n, n <= MAX_STREAMS)?;
            }
            id::ACK_DELAY_EXPONENT => {
                let n = int(v)?;
                self.ack_delay_exponent = range(n, n <= 20)?;
            }
            id::MAX_ACK_DELAY => {
                let n = int(v)?;
                self.max_ack_delay = range(n, n < 1 << 14)?;
            }
            id::DISABLE_ACTIVE_MIGRATION => self.disable_active_migration = flag(v)?,
            id::PREFERRED_ADDRESS => self.preferred_address = Some(preferred(v)?),
            id::ACTIVE_CONNECTION_ID_LIMIT => {
                let n = int(v)?;
                self.active_connection_id_limit = range(n, n >= 2)?;
            }
            id::INITIAL_SOURCE_CONNECTION_ID => self.initial_scid = Some(cid(v)?),
            id::RETRY_SOURCE_CONNECTION_ID => self.retry_scid = Some(cid(v)?),
            id::VERSION_INFORMATION => {
                let info = versions(v)?;
                // A client's own choice is one it offers (RFC 9368, 4).
                if from == Side::Client && !info.available.contains(&info.chosen) {
                    return Err(Malformed::Value);
                }
                self.version_information = Some(info);
            }
            id::MAX_DATAGRAM_FRAME_SIZE => self.max_datagram_frame_size = Some(int(v)?),
            id::GREASE_QUIC_BIT => self.grease_quic_bit = flag(v)?,
            id::MIN_ACK_DELAY => {
                let n = int(v)?;
                // Below 2^24 microseconds (draft-ietf-quic-ack-frequency,
                // section 3); the bound against max_ack_delay is checked
                // once every parameter is in.
                self.min_ack_delay = Some(range(n, n < 1 << 24)?);
            }
            _ => unreachable!("bit() knows only these"),
        }
        Ok(())
    }

    /// Appends the parameters to `out`, leaving out those at their default
    /// value. `grease`, when given, adds one reserved parameter (ID
    /// 31 * N + 27, RFC 9000 section 18.1) with N as its 4-byte value, so
    /// peers keep skipping unknown parameters; pass a random N.
    pub fn encode(&self, grease: Option<u32>, out: &mut Vec<u8>) {
        let d = TransportParams::default();
        let int = |out: &mut Vec<u8>, id: u64, v: u64, default: u64| {
            if v != default {
                put(out, id, varint::size(v).unwrap_or(8), |o| put_var(o, v));
            }
        };
        let bytes = |out: &mut Vec<u8>, id: u64, v: &[u8]| {
            put(out, id, v.len(), |o| o.extend_from_slice(v));
        };
        if let Some(c) = &self.original_dcid {
            bytes(out, id::ORIGINAL_DESTINATION_CONNECTION_ID, c);
        }
        int(out, id::MAX_IDLE_TIMEOUT, self.max_idle_timeout, 0);
        if let Some(t) = &self.stateless_reset_token {
            bytes(out, id::STATELESS_RESET_TOKEN, t);
        }
        int(
            out,
            id::MAX_UDP_PAYLOAD_SIZE,
            self.max_udp_payload_size,
            d.max_udp_payload_size,
        );
        int(out, id::INITIAL_MAX_DATA, self.initial_max_data, 0);
        int(
            out,
            id::INITIAL_MAX_STREAM_DATA_BIDI_LOCAL,
            self.initial_max_stream_data_bidi_local,
            0,
        );
        int(
            out,
            id::INITIAL_MAX_STREAM_DATA_BIDI_REMOTE,
            self.initial_max_stream_data_bidi_remote,
            0,
        );
        int(
            out,
            id::INITIAL_MAX_STREAM_DATA_UNI,
            self.initial_max_stream_data_uni,
            0,
        );
        int(
            out,
            id::INITIAL_MAX_STREAMS_BIDI,
            self.initial_max_streams_bidi,
            0,
        );
        int(
            out,
            id::INITIAL_MAX_STREAMS_UNI,
            self.initial_max_streams_uni,
            0,
        );
        int(
            out,
            id::ACK_DELAY_EXPONENT,
            self.ack_delay_exponent,
            d.ack_delay_exponent,
        );
        int(out, id::MAX_ACK_DELAY, self.max_ack_delay, d.max_ack_delay);
        if self.disable_active_migration {
            bytes(out, id::DISABLE_ACTIVE_MIGRATION, &[]);
        }
        if let Some(a) = &self.preferred_address {
            let mut v = Vec::with_capacity(41 + a.cid.len());
            let v4 = a.v4.unwrap_or(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
            let v6 =
                a.v6.unwrap_or(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0));
            v.extend_from_slice(&v4.ip().octets());
            v.extend_from_slice(&v4.port().to_be_bytes());
            v.extend_from_slice(&v6.ip().octets());
            v.extend_from_slice(&v6.port().to_be_bytes());
            v.push(a.cid.len() as u8);
            v.extend_from_slice(&a.cid);
            v.extend_from_slice(&a.reset_token);
            bytes(out, id::PREFERRED_ADDRESS, &v);
        }
        int(
            out,
            id::ACTIVE_CONNECTION_ID_LIMIT,
            self.active_connection_id_limit,
            d.active_connection_id_limit,
        );
        if let Some(c) = &self.initial_scid {
            bytes(out, id::INITIAL_SOURCE_CONNECTION_ID, c);
        }
        if let Some(c) = &self.retry_scid {
            bytes(out, id::RETRY_SOURCE_CONNECTION_ID, c);
        }
        if let Some(vi) = &self.version_information {
            put(
                out,
                id::VERSION_INFORMATION,
                4 + 4 * vi.available.len(),
                |o| {
                    o.extend_from_slice(&vi.chosen.to_be_bytes());
                    for v in &vi.available {
                        o.extend_from_slice(&v.to_be_bytes());
                    }
                },
            );
        }
        if let Some(n) = self.max_datagram_frame_size {
            put(
                out,
                id::MAX_DATAGRAM_FRAME_SIZE,
                varint::size(n).unwrap_or(8),
                |o| put_var(o, n),
            );
        }
        if self.grease_quic_bit {
            bytes(out, id::GREASE_QUIC_BIT, &[]);
        }
        if let Some(n) = self.min_ack_delay {
            put(out, id::MIN_ACK_DELAY, varint::size(n).unwrap_or(8), |o| {
                put_var(o, n)
            });
        }
        if let Some(n) = grease {
            bytes(out, 31 * u64::from(n) + 27, &n.to_be_bytes());
        }
    }
}

fn put_var(out: &mut Vec<u8>, v: u64) {
    let mut b = [0; 8];
    let n = varint::encode(v.min(varint::MAX), &mut b).expect("eight bytes");
    out.extend_from_slice(&b[..n]);
}

fn put(out: &mut Vec<u8>, id: u64, len: usize, value: impl FnOnce(&mut Vec<u8>)) {
    put_var(out, id);
    put_var(out, len as u64);
    let at = out.len();
    value(out);
    debug_assert_eq!(out.len() - at, len);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// The client's parameters in the ClientHello of RFC 9001, appendix
    /// A.2.
    #[test]
    fn rfc_9001_client_hello_parameters() {
        let bytes = hex(
            "0408ffffffffffffffff 05048000ffff 07048000ffff 080110 0104800075 30 \
             090110 0f088394c8f03e515708 06048000ffff",
        );
        assert_eq!(bytes.len(), 0x32);
        let p = TransportParams::decode(&bytes, Side::Client).unwrap();
        assert_eq!(p.initial_max_data, varint::MAX);
        assert_eq!(p.initial_max_stream_data_bidi_local, 0xffff);
        assert_eq!(p.initial_max_stream_data_bidi_remote, 0xffff);
        assert_eq!(p.initial_max_stream_data_uni, 0xffff);
        assert_eq!(p.initial_max_streams_bidi, 16);
        assert_eq!(p.initial_max_streams_uni, 16);
        assert_eq!(p.max_idle_timeout, 30_000);
        assert_eq!(
            p.initial_scid.unwrap().as_slice(),
            hex("8394c8f03e515708").as_slice()
        );
        // Re-encoded (in ID order, shortest varints) it decodes the same.
        let mut out = Vec::new();
        p.encode(None, &mut out);
        assert_eq!(TransportParams::decode(&out, Side::Client).unwrap(), p);
    }

    pub(crate) fn full_server() -> TransportParams {
        TransportParams {
            original_dcid: ConnectionId::new(&[1; 8]),
            max_idle_timeout: 30_000,
            stateless_reset_token: Some([9; 16]),
            max_udp_payload_size: 1472,
            initial_max_data: 1 << 24,
            initial_max_stream_data_bidi_local: 1 << 20,
            initial_max_stream_data_bidi_remote: 1 << 20,
            initial_max_stream_data_uni: 1 << 20,
            initial_max_streams_bidi: 100,
            initial_max_streams_uni: MAX_STREAMS,
            ack_delay_exponent: 20,
            max_ack_delay: (1 << 14) - 1,
            disable_active_migration: true,
            preferred_address: Some(PreferredAddress {
                v4: Some("192.0.2.1:443".parse().unwrap()),
                v6: None,
                cid: ConnectionId::new(&[3; 20]).unwrap(),
                reset_token: [4; 16],
            }),
            active_connection_id_limit: 8,
            initial_scid: ConnectionId::new(&[]),
            retry_scid: ConnectionId::new(&[5; 4]),
            version_information: Some(VersionInfo {
                chosen: 1,
                available: vec![0x6b33_43cf, 1],
            }),
            max_datagram_frame_size: Some(0),
            grease_quic_bit: true,
            min_ack_delay: Some(1000),
        }
    }

    #[test]
    fn every_parameter_round_trips() {
        let p = full_server();
        let mut out = Vec::new();
        p.encode(Some(7), &mut out);
        assert_eq!(TransportParams::decode(&out, Side::Server).unwrap(), p);
        // Defaults are left out: a client's minimum is its source ID alone.
        let c = TransportParams {
            initial_scid: ConnectionId::new(&[2; 8]),
            ..TransportParams::default()
        };
        let mut out = Vec::new();
        c.encode(None, &mut out);
        assert_eq!(out, [0x0f, 8, 2, 2, 2, 2, 2, 2, 2, 2]);
        assert_eq!(TransportParams::decode(&out, Side::Client).unwrap(), c);
    }

    fn refused(bytes: &[u8], from: Side) -> (u64, Malformed) {
        let e = TransportParams::decode(bytes, from).unwrap_err();
        assert_eq!(e.code(), code::TRANSPORT_PARAMETER_ERROR);
        (e.id, e.reason)
    }

    /// `extra` after a client's required initial_source_connection_id.
    fn client(extra: &[u8]) -> Vec<u8> {
        let mut b = vec![0x0f, 0];
        b.extend_from_slice(extra);
        b
    }

    #[test]
    fn what_rfc_9000_forbids_is_refused() {
        use Malformed::*;
        let c = Side::Client;
        assert_eq!(refused(&client(&[0x03, 2, 0x44, 0xaf]), c), (3, Value));
        TransportParams::decode(&client(&[0x03, 2, 0x44, 0xb0]), c).unwrap();
        assert_eq!(refused(&client(&[0x0a, 1, 21]), c), (0x0a, Value));
        assert_eq!(refused(&client(&[0x0b, 2, 0x80 | 0x40, 0]), c).1, Length);
        assert_eq!(
            refused(&client(&[0x0b, 4, 0x80, 0, 0x40, 0]), c),
            (0x0b, Value)
        );
        assert_eq!(refused(&client(&[0x0e, 1, 1]), c), (0x0e, Value));
        let over = ((MAX_STREAMS + 1) | 0xc000_0000_0000_0000).to_be_bytes();
        let mut b = client(&[0x08, 8]);
        b.extend_from_slice(&over);
        assert_eq!(refused(&b, c), (8, Value));
        // A varint shorter than the value, a flag with content.
        assert_eq!(refused(&client(&[0x04, 2, 5, 0]), c), (4, Length));
        assert_eq!(refused(&client(&[0x0c, 1, 0]), c), (0x0c, Length));
        // An ID over 20 bytes, a reset token not 16.
        let mut b = vec![0x0f, 21];
        b.extend_from_slice(&[0; 21]);
        assert_eq!(refused(&b, c), (0x0f, Length));
        // Server-only parameters from a client.
        for id in [0x00, 0x02, 0x0d, 0x10] {
            assert_eq!(refused(&client(&[id, 0]), c), (u64::from(id), ServerOnly));
        }
        let mut s = vec![0x0f, 0, 0x00, 0, 0x02, 15];
        s.extend_from_slice(&[0; 15]);
        assert_eq!(refused(&s, Side::Server), (2, Length));
        // Duplicates, also of an extension's parameter.
        assert_eq!(
            refused(&client(&[0x04, 1, 1, 0x04, 1, 1]), c),
            (4, Duplicate)
        );
        assert_eq!(refused(&[0x0f, 0, 0x0f, 0], c), (0x0f, Duplicate));
        assert_eq!(
            refused(&client(&[0x20, 1, 0, 0x20, 1, 0]), c),
            (0x20, Duplicate)
        );
        // Truncated.
        assert_eq!(refused(&client(&[0x04, 4, 1]), c), (4, Truncated));
        assert_eq!(refused(&client(&[0x40]), c), (0, Truncated));
        // Required parameters missing.
        assert_eq!(refused(&[], c), (0x0f, Missing));
        assert_eq!(refused(&[0x0f, 0], Side::Server), (0x00, Missing));
        // Unknown and reserved parameters are skipped, duplicates included.
        let p = TransportParams::decode(&client(&[0x1b, 1, 9, 0x1b, 0, 0x40, 0x99, 0]), c);
        assert_eq!(
            p.unwrap(),
            TransportParams::decode(&client(&[]), c).unwrap()
        );
    }

    #[test]
    fn extension_parameters_are_checked() {
        use Malformed::*;
        let c = Side::Client;
        // Version information: chosen 0, an available 0, a ragged length.
        assert_eq!(refused(&client(&[0x11, 4, 0, 0, 0, 0]), c), (0x11, Value));
        assert_eq!(
            refused(&client(&[0x11, 8, 0, 0, 0, 1, 0, 0, 0, 0]), c),
            (0x11, Value)
        );
        // And a client that chose what it does not offer; a server may.
        let unoffered = client(&[0x11, 8, 0, 0, 0, 1, 0, 0, 0, 2]);
        assert_eq!(refused(&unoffered, c), (0x11, Value));
        let offered = client(&[0x11, 8, 0, 0, 0, 1, 0, 0, 0, 1]);
        assert!(TransportParams::decode(&offered, c).is_ok());
        assert_eq!(refused(&client(&[0x11, 3, 0, 0, 1]), c), (0x11, Length));
        assert_eq!(refused(&client(&[0x11, 0]), c), (0x11, Length));
        // grease_quic_bit is a flag.
        assert_eq!(refused(&client(&[0x6a, 0xb2, 1, 0]), c), (0x2ab2, Length));
        // min_ack_delay above max_ack_delay (25 ms by default).
        let mad = |us: u32| {
            let mut b = client(&[0xc0, 0, 0, 0, 0xff, 0x04, 0xde, 0x1b, 4]);
            b.extend_from_slice(&(us | 0x8000_0000).to_be_bytes());
            b
        };
        assert_eq!(
            TransportParams::decode(&mad(25_000), c)
                .unwrap()
                .min_ack_delay,
            Some(25_000)
        );
        assert_eq!(refused(&mad(25_001), c), (id::MIN_ACK_DELAY, Value));
        // A preferred address with an empty connection ID, or bytes after.
        let mut pa = vec![0x0f, 0, 0x00, 0, 0x0d, 41];
        pa.extend_from_slice(&[0; 24]);
        pa.push(0);
        pa.extend_from_slice(&[0; 16]);
        assert_eq!(refused(&pa, Side::Server), (0x0d, Value));
        let mut out = Vec::new();
        full_server().encode(None, &mut out);
        let mut p = TransportParams::decode(&out, Side::Server).unwrap();
        let a = p.preferred_address.take().unwrap();
        assert_eq!(a.v6, None);
        assert_eq!(a.v4.unwrap().port(), 443);
    }

    /// Decides as `ours` does on bytes `quinn-proto` (the engine today, and
    /// the referee once the native engine replaces it) decides on: what we
    /// take, quinn takes, with the same values; what we refuse and quinn
    /// takes is one of the checks quinn leaves to its connection or does
    /// not make (a missing initial_source_connection_id, version
    /// information, which quinn does not parse, duplicates of extension
    /// parameters).
    pub(crate) fn against_quinn(data: &[u8]) {
        use quinn_proto::transport_parameters::TransportParameters as Q;
        for (ours_side, theirs_side) in [
            (Side::Client, quinn_proto::Side::Server),
            (Side::Server, quinn_proto::Side::Client),
        ] {
            let ours = TransportParams::decode(data, ours_side);
            let theirs = Q::read(theirs_side, &mut &data[..]);
            match (ours, theirs) {
                (Ok(p), Ok(q)) => {
                    let mut b = Vec::new();
                    q.write(&mut b);
                    let back =
                        TransportParams::decode(&b, ours_side).expect("quinn's own encoding");
                    let mut p = p;
                    p.version_information = None;
                    assert_eq!(back, p, "{data:02x?}");
                }
                // quinn-proto refuses an integer parameter that is not in
                // its shortest form; RFC 9000 (section 16) allows any form,
                // and we take it.
                (Ok(p), Err(e)) => assert!(
                    scan(data).0,
                    "we took {p:?}, quinn refused ({e:?}): {data:02x?}"
                ),
                (Err(e), Ok(_)) => assert!(
                    e.reason == Malformed::Missing
                        || e.id == id::VERSION_INFORMATION
                        || scan(data).1,
                    "we refused ({e:?}), quinn took: {data:02x?}"
                ),
                (Err(_), Err(_)) => {}
            }
        }
    }

    /// Whether an integer parameter quinn-proto checks for its shortest
    /// form is written longer, and whether grease_quic_bit or
    /// min_ack_delay comes twice (quinn-proto keeps the last; RFC 9000,
    /// section 7.4 says an endpoint SHOULD refuse duplicates, and we do).
    fn scan(mut data: &[u8]) -> (bool, bool) {
        let (mut longer, mut grease, mut min_ack) = (false, 0, 0);
        while let (Some(id), Some(len)) = (var(&mut data), var(&mut data)) {
            let Some(value) = take(&mut data, len as usize) else {
                break;
            };
            grease += usize::from(id == id::GREASE_QUIC_BIT);
            min_ack += usize::from(id == id::MIN_ACK_DELAY);
            if matches!(id, 0x01 | 0x03..=0x0b | 0x0e) {
                if let Some((v, n)) = varint::decode(value) {
                    longer |= n == value.len() && varint::size(v) != Some(n);
                }
            }
        }
        (longer, grease > 1 || min_ack > 1)
    }

    #[test]
    fn decisions_match_quinn_proto() {
        let mut seeds = Vec::new();
        let mut b = Vec::new();
        full_server().encode(Some(3), &mut b);
        seeds.push(b);
        seeds.push(hex(
            "0408ffffffffffffffff 05048000ffff 07048000ffff 080110 0104800075 30 \
             090110 0f088394c8f03e515708 06048000ffff",
        ));
        // Fixed seed xorshift: the same mutations every run.
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        // Found by fuzz/params: min_ack_delay twice, the first out of
        // range; quinn-proto keeps the second.
        against_quinn(&hex(
            "320010090909ff7904043343cfc0000000ff04de1b04bde80408ffff07048000ff10010b \
             000480003acf2001006ab200c0000000ff04de1b0243e80f08570806048000ffff",
        ));
        for seed in &seeds {
            against_quinn(seed);
            for _ in 0..20_000 {
                let mut m = seed.clone();
                for _ in 0..1 + rnd() % 4 {
                    let at = (rnd() as usize) % (m.len() + 1);
                    match rnd() % 4 {
                        0 if at < m.len() => m[at] = rnd() as u8,
                        1 if at < m.len() => m[at] ^= 1 << (rnd() % 8),
                        2 => m.truncate(at),
                        _ => {
                            let small = [0u8, 1, 2, 3, 0x0b, 0x0d, 0x0f, 0x11, 0x14, 0x20, 0x40];
                            m.insert(at.min(m.len()), small[(rnd() as usize) % small.len()]);
                        }
                    }
                }
                against_quinn(&m);
            }
        }
    }
}
