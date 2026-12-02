//! The native engine's frame parsing, which every decrypted packet reaches:
//! never panic, every frame taken re-encodes to bytes that parse back to
//! the same frame, an ACK's ranges come out disjoint and descending, and an
//! ACK written from them reads back the same.
#![no_main]

use giong_quic::native::frame::{self, Frame};
use giong_quic::native::packet::Kind;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut rest = data;
    let mut out = vec![0; data.len() + 16];
    while !rest.is_empty() {
        let (f, n) = match frame::parse(rest) {
            Ok(x) => x,
            Err(e) => {
                assert_eq!(e.code(), frame::code::FRAME_ENCODING_ERROR);
                let _ = e.reason.as_str();
                break;
            }
        };
        assert!(n > 0 && n <= rest.len());
        let len = f.len();
        assert_eq!(f.encode(&mut out), Some(len));
        let (back, m) = frame::parse(&out[..len]).expect("our own encoding");
        assert_eq!((back, m), (f, len));
        assert_eq!(f.encode(&mut out[..len - 1]), None);
        for k in [
            Kind::Initial,
            Kind::ZeroRtt,
            Kind::Handshake,
            Kind::Short,
            Kind::Retry,
        ] {
            let _ = f.allowed_in(k);
        }
        let _ = (f.ack_eliciting(), f.probing());
        match f {
            Frame::Ack(a) => {
                let ranges: Vec<_> = a.ranges().collect();
                assert_eq!(*ranges[0].end(), a.largest);
                for w in ranges.windows(2) {
                    assert!(w[0].start() <= w[0].end());
                    assert!(*w[1].end() + 2 <= *w[0].start());
                }
                assert_eq!(a.smallest(), *ranges.last().unwrap().start());
                let mut buf = vec![0; 16 + ranges.len() * 16 + 48];
                let (w, covered) =
                    frame::write_ack(&mut buf, &ranges, a.delay, a.ecn).expect("room for all");
                assert_eq!(covered, ranges.len());
                let Ok((Frame::Ack(b), _)) = frame::parse(&buf[..w]) else {
                    panic!("our own ACK")
                };
                assert!(b.ranges().eq(ranges.iter().cloned()));
                // Less room keeps the largest ranges.
                let cut = w / 2;
                if let Some((w, covered)) = frame::write_ack(&mut buf[..cut], &ranges, 0, None) {
                    let Ok((Frame::Ack(b), _)) = frame::parse(&buf[..w]) else {
                        panic!("our own cut ACK")
                    };
                    assert!(b.ranges().eq(ranges[..covered].iter().cloned()));
                }
            }
            Frame::Stream(s) => {
                let with_len = s.data.len() % 2 == 0;
                let h = frame::write_stream_header(
                    &mut out,
                    s.id,
                    s.offset,
                    s.data.len(),
                    with_len,
                    s.fin,
                )
                .unwrap();
                assert_eq!(
                    h,
                    frame::stream_header_len(s.id, s.offset, s.data.len(), with_len)
                );
                out[h..h + s.data.len()].copy_from_slice(s.data);
                let (back, m) = frame::parse(&out[..h + s.data.len()]).unwrap();
                assert_eq!((back, m), (f, h + s.data.len()));
            }
            _ => {}
        }
        rest = &rest[n..];
    }
});
