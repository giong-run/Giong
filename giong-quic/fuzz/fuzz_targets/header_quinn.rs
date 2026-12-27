//! Differential: the native engine's packet header parser against
//! quinn-proto's, over coalesced packets as a receiver walks a datagram.
//! Two parsers that split a datagram at different bytes, or read a
//! different destination connection ID, route and decrypt different
//! packets.
//!
//! Compared on QUIC version 1 and short headers, the ones both speak. The
//! native parser may refuse what quinn-proto takes (it wants room for a
//! packet number and a header protection sample, and a Retry's integrity
//! tag, before anything is decrypted). What it takes, quinn-proto must take
//! too, with the same destination connection ID and the same packet length.
//! Version negotiation is left out: RFC 8999 lets its connection IDs run
//! to 255 bytes, which the native parser takes and quinn-proto does not.
//! Both take a clear fixed bit, as both engines tell their peers (RFC
//! 9287).
#![no_main]

use giong_quic::native::packet::{self, Kind};
use libfuzzer_sys::fuzz_target;
use quinn_proto::fuzzing::BytesMut;
use quinn_proto::{FixedLengthConnectionIdParser, PartialDecode};

fuzz_target!(|data: &[u8]| {
    let cid_len = data.first().map_or(8, |b| usize::from(b % 21));
    let mut rest = data.get(1..).unwrap_or(&[]);
    let cids = FixedLengthConnectionIdParser::new(cid_len);
    while !rest.is_empty() {
        let Ok(ours) = packet::parse(rest, cid_len) else {
            return;
        };
        if matches!(ours.kind, Kind::VersionNegotiation | Kind::UnknownVersion)
            || (ours.kind != Kind::Short && ours.version != packet::V1)
        {
            return;
        }
        let theirs = PartialDecode::new(BytesMut::from(rest), &cids, &[packet::V1], true);
        let (theirs, _) = match theirs {
            Ok(t) => t,
            Err(e) => panic!(
                "native took a {:?} packet, quinn-proto refused: {e:?}",
                ours.kind
            ),
        };
        assert_eq!(
            &theirs.dst_cid()[..],
            ours.dcid,
            "{:?}: destination connection IDs differ",
            ours.kind
        );
        assert_eq!(
            theirs.len(),
            ours.len,
            "{:?}: packet lengths differ",
            ours.kind
        );
        if ours.len == 0 {
            return;
        }
        rest = &rest[ours.len..];
    }
});
