//! Transport parameters, which arrive inside the peer's first TLS message:
//! never panic, what is taken re-encodes to what decodes the same, and the
//! decisions agree with quinn-proto's (the engine today, the referee once
//! the native engine replaces it). The differences allowed are the ones
//! `native::params`' unit test `decisions_match_quinn_proto` lists.
#![no_main]

use giong_quic::native::params::{id, Malformed, Side, TransportParams};
use giong_quic::native::varint;
use libfuzzer_sys::fuzz_target;
use quinn_proto::transport_parameters::TransportParameters as Q;

fuzz_target!(|data: &[u8]| {
    for (ours_side, theirs_side) in [
        (Side::Client, quinn_proto::Side::Server),
        (Side::Server, quinn_proto::Side::Client),
    ] {
        let ours = TransportParams::decode(data, ours_side);
        if let Ok(p) = &ours {
            let mut out = Vec::new();
            p.encode(
                Some(u32::from(data.first().copied().unwrap_or(0))),
                &mut out,
            );
            assert_eq!(&TransportParams::decode(&out, ours_side).unwrap(), p);
        }
        let theirs = Q::read(theirs_side, &mut &data[..]);
        match (ours, theirs) {
            (Ok(mut p), Ok(q)) => {
                let mut b = Vec::new();
                q.write(&mut b);
                let back = TransportParams::decode(&b, ours_side).expect("quinn's own encoding");
                p.version_information = None;
                assert_eq!(back, p);
            }
            (Ok(_), Err(_)) => assert!(scan(data).0),
            (Err(e), Ok(_)) => assert!(
                e.reason == Malformed::Missing || e.id == id::VERSION_INFORMATION || scan(data).1,
                "{e:?}"
            ),
            (Err(_), Err(_)) => {}
        }
    }
});

/// Whether an integer parameter quinn-proto checks for its shortest form
/// is written longer (RFC 9000 allows it; quinn-proto refuses it), and
/// whether grease_quic_bit or min_ack_delay comes twice (quinn-proto keeps
/// the last).
fn scan(mut data: &[u8]) -> (bool, bool) {
    let var = |d: &mut &[u8]| {
        let (v, n) = varint::decode(d)?;
        *d = &d[n..];
        Some(v)
    };
    let (mut longer, mut grease, mut min_ack) = (false, 0, 0);
    while let (Some(id), Some(len)) = (var(&mut data), var(&mut data)) {
        let Some(value) = data.get(..len as usize) else {
            break;
        };
        data = &data[value.len()..];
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
