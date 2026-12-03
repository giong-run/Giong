//! The invariants the `websocket` fuzz target checks, also run on random
//! input by this crate's tests.

use super::deflate::Codec;
use super::frame;
use super::socket::{parse_close, Event, Parser};

/// What the parser made of some input, comparable across ways of feeding
/// it.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Message(u8, Vec<u8>, bool),
    Control(u8, Vec<u8>),
    Fail,
}

fn run(
    input: &[u8],
    masked: bool,
    deflate: bool,
    max: usize,
    mut piece: impl FnMut() -> usize,
) -> Vec<Seen> {
    let mut p = Parser::new(masked, deflate, max);
    let mut seen = Vec::new();
    let mut rest: Vec<u8> = Vec::new();
    let mut at = 0;
    while at < input.len() {
        let n = (piece() % 300 + 1).min(input.len() - at);
        rest.extend_from_slice(&input[at..at + n]);
        at += n;
        loop {
            let (used, event) = p.feed(&rest);
            assert!(used <= rest.len());
            rest.drain(..used);
            match event {
                Ok(Event::More) => {
                    // Everything was used but a head cut short.
                    assert!(
                        rest.len() < frame::MAX_HEAD,
                        "{} bytes left unused",
                        rest.len()
                    );
                    break;
                }
                Ok(Event::Message(raw)) => {
                    assert!(raw.payload.len() <= max, "a message over the limit");
                    assert!(matches!(raw.opcode, frame::TEXT | frame::BINARY));
                    assert!(!raw.compressed || deflate);
                    if raw.opcode == frame::TEXT && !raw.compressed {
                        assert!(
                            std::str::from_utf8(&raw.payload).is_ok(),
                            "text that is not UTF-8"
                        );
                    }
                    seen.push(Seen::Message(raw.opcode, raw.payload, raw.compressed));
                }
                Ok(Event::Control(op, payload)) => {
                    assert!(payload.len() <= frame::MAX_CONTROL);
                    assert!(matches!(op, frame::CLOSE | frame::PING | frame::PONG));
                    seen.push(Seen::Control(op, payload));
                }
                Err(_) => {
                    seen.push(Seen::Fail);
                    return seen;
                }
            }
        }
    }
    seen
}

/// Feeds `input` to the frame parser whole and in pieces sized by `piece`:
/// never a panic, the same messages either way, every message within
/// `max`, text always UTF-8; compressed payloads decode within `max` or
/// fail; close payloads parse or fail; and every message, encoded again,
/// parses back to itself.
pub fn check_frames(
    input: &[u8],
    masked: bool,
    deflate: bool,
    max: usize,
    piece: impl FnMut() -> usize,
) {
    let whole = run(input, masked, deflate, max, || usize::MAX - 1);
    let split = run(input, masked, deflate, max, piece);
    assert_eq!(whole, split, "the pieces changed what was parsed");
    for s in &whole {
        match s {
            Seen::Message(op, payload, compressed) => {
                if *compressed {
                    let mut c = Codec::new(false, 15, false);
                    if let Ok(text) = c.decompress(payload, max) {
                        assert!(text.len() <= max);
                    }
                }
                let mut wire = Vec::new();
                let mask = masked.then_some([0xa5, 0x5a, 0x0f, 0xf0]);
                frame::write_head(&mut wire, true, *compressed, *op, payload.len(), mask);
                let start = wire.len();
                wire.extend_from_slice(payload);
                if let Some(m) = mask {
                    frame::apply_mask(&mut wire[start..], m, 0);
                }
                let again = run(&wire, masked, deflate, max, || 7);
                assert_eq!(again, [Seen::Message(*op, payload.clone(), *compressed)]);
            }
            Seen::Control(frame::CLOSE, payload) => {
                let _ = parse_close(payload);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn random_input_and_random_frames_hold_the_invariants() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for i in 0..3000 {
            let masked = i % 2 == 0;
            // Half noise, half plausible frames.
            let mut input = Vec::new();
            if i % 4 < 2 {
                let n = (next() % 400) as usize;
                input.extend((0..n).map(|_| next() as u8));
            } else {
                for _ in 0..(next() % 6) {
                    let op = [0u8, 1, 2, 8, 9, 10][(next() % 6) as usize];
                    let fin = next() % 3 != 0;
                    let len = (next() % 140) as usize;
                    let payload: Vec<u8> = (0..len).map(|_| b'a' + (next() % 26) as u8).collect();
                    let mask = masked.then(|| (next() as u32).to_ne_bytes());
                    super::frame::write_head(&mut input, fin, false, op, len, mask);
                    let start = input.len();
                    input.extend_from_slice(&payload);
                    if let Some(m) = mask {
                        super::frame::apply_mask(&mut input[start..], m, 0);
                    }
                }
            }
            let max = [0usize, 10, 100, 1 << 20][(next() % 4) as usize];
            let mut s = next();
            super::check_frames(&input, masked, i % 3 == 0, max, || {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                s as usize
            });
        }
    }
}
