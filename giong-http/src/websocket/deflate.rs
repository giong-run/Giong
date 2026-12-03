//! permessage-deflate (RFC 7692) on giong-flate.
//!
//! A message is compressed as raw deflate ending with a sync flush, whose
//! last four bytes (`00 00 FF FF`) are left off on the wire and put back
//! before decoding. A side that keeps its window ("context takeover")
//! needs a compressor or decoder of its own per connection (about 300 KiB
//! and 32 KiB); a side that does not starts each message afresh, so one
//! compressor and one decoder per worker serve every such connection.

use std::cell::RefCell;

use giong_flate::{Deflate, Inflate};

/// The compression level: giong-flate's fastest, for messages sent as they
/// are produced.
const LEVEL: u8 = 1;

/// Messages shorter than this are sent as they are: deflate's block header
/// and the flush cost more than they save.
pub(crate) const MIN_SIZE: usize = 64;

thread_local! {
    /// The worker's compressor and decoder for connections that keep no
    /// window.
    /// Compressors by window size, `1 << (8 + i)` bytes: almost every
    /// peer takes the full window, the last.
    static SHARED_DEFLATE: RefCell<[Option<Box<Deflate>>; 8]> =
        const { RefCell::new([None, None, None, None, None, None, None, None]) };
    static SHARED_INFLATE: RefCell<Option<Box<Inflate>>> = const { RefCell::new(None) };
}

/// One connection's compression state.
pub(crate) struct Codec {
    /// Ours, when we keep our window.
    deflate: Option<Box<Deflate>>,
    /// How far back our matches may reach, as `log2` (8..=15): the
    /// peer's decoder window.
    window_bits: u8,
    /// The peer's, when it keeps its window.
    inflate: Option<Box<Inflate>>,
}

/// Why a message could not be decoded.
pub(crate) enum InflateError {
    /// Not valid deflate data.
    Invalid,
    /// Larger than the limit once decoded.
    TooLarge,
}

impl Codec {
    /// `ours_keeps`: we keep our window, whose size is `1 << window_bits`
    /// (8..=15); `theirs_keeps`: the peer keeps its own.
    pub(crate) fn new(ours_keeps: bool, window_bits: u8, theirs_keeps: bool) -> Self {
        let window_bits = window_bits.clamp(8, 15);
        Self {
            deflate: ours_keeps.then(|| Box::new(Deflate::with_window(LEVEL, window_bits))),
            window_bits,
            inflate: theirs_keeps.then(|| Box::new(Inflate::new())),
        }
    }

    /// Compresses one message's payload into `out`, without the final four
    /// bytes.
    pub(crate) fn compress(&mut self, payload: &[u8], out: &mut Vec<u8>) {
        let run = |d: &mut Deflate, out: &mut Vec<u8>| {
            d.compress(payload, false, out);
            d.flush(out);
            debug_assert!(out.ends_with(&[0, 0, 0xff, 0xff]));
            out.truncate(out.len() - 4);
        };
        match &mut self.deflate {
            Some(d) => run(d, out),
            None => SHARED_DEFLATE.with(|s| {
                let mut s = s.borrow_mut();
                let bits = self.window_bits;
                let d = s[usize::from(bits - 8)]
                    .get_or_insert_with(|| Box::new(Deflate::with_window(LEVEL, bits)));
                d.reset();
                run(d, out);
            }),
        }
    }

    /// Decodes one message's payload (as received, without the final four
    /// bytes), up to `limit` bytes.
    pub(crate) fn decompress(
        &mut self,
        payload: &[u8],
        limit: usize,
    ) -> Result<Vec<u8>, InflateError> {
        match &mut self.inflate {
            Some(d) => inflate(d, payload, limit),
            None => SHARED_INFLATE.with(|s| {
                let mut s = s.borrow_mut();
                let d = s.get_or_insert_with(|| Box::new(Inflate::new()));
                d.reset();
                inflate(d, payload, limit)
            }),
        }
    }
}

fn inflate(d: &mut Inflate, payload: &[u8], limit: usize) -> Result<Vec<u8>, InflateError> {
    const TAIL: [u8; 4] = [0, 0, 0xff, 0xff];
    if payload.is_empty() {
        // Not deflate data at all (the empty message compresses to one
        // byte, 0x00), but zlib-based peers read it as an empty message
        // and some may send it: so does giong, leaving the decoder as it
        // was.
        return Ok(Vec::new());
    }
    // Not `clamp`: a limit under 255 bytes would put its bounds the wrong
    // way round, and panic.
    let mut out = Vec::with_capacity((payload.len() * 3).max(256).min(limit.saturating_add(1)));
    // Input the decoder did not take (a block header cut short) must come
    // again, followed by more: the payload's last bytes, then the tail.
    let mut carry: Vec<u8> = Vec::new();
    for (last, part) in [(false, payload), (true, &TAIL[..])] {
        let joined = if carry.is_empty() {
            None
        } else {
            carry.extend_from_slice(part);
            Some(std::mem::take(&mut carry))
        };
        let mut input = joined.as_deref().unwrap_or(part);
        loop {
            if out.len() == out.capacity() {
                out.reserve(out.len().max(1024));
            }
            // Decoded into the spare capacity, zeroed first: giong-flate
            // writes into a slice.
            let len = out.len();
            let cap = out.capacity();
            out.resize(cap, 0);
            let step = d
                .decompress(input, &mut out[len..])
                .map_err(|_| InflateError::Invalid)?;
            out.truncate(len + step.written);
            if out.len() > limit {
                return Err(InflateError::TooLarge);
            }
            input = &input[step.read..];
            if d.is_done() {
                // A final block (BFINAL) inside a message: the peer starts
                // its next message as a new stream.
                d.reset();
                return Ok(out);
            }
            if step.written < cap - len {
                // Stopped with room to spare: it needs more input.
                if !input.is_empty() {
                    if last {
                        // The message ends in the middle of a block header.
                        return Err(InflateError::Invalid);
                    }
                    carry = input.to_vec();
                }
                break;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip_with_and_without_windows() {
        for (ours, bits) in [(false, 15), (true, 15), (false, 8), (true, 9)] {
            let mut tx = Codec::new(ours, bits, false);
            let mut rx = Codec::new(false, 15, ours);
            let messages: Vec<Vec<u8>> = (0..50)
                .map(|i| {
                    format!("{{\"id\": {i}, \"text\": \"hello hello hello {i}\"}}")
                        .repeat(i % 7 + 1)
                        .into_bytes()
                })
                .collect();
            let mut total = 0;
            for m in &messages {
                let mut wire = Vec::new();
                tx.compress(m, &mut wire);
                total += wire.len();
                assert_eq!(rx.decompress(&wire, 1 << 20).ok().as_deref(), Some(&m[..]));
            }
            assert!(total < messages.iter().map(Vec::len).sum::<usize>());
        }
    }

    #[test]
    fn limits_and_garbage() {
        let mut tx = Codec::new(false, 15, false);
        let mut rx = Codec::new(false, 15, false);
        let mut wire = Vec::new();
        tx.compress(&vec![b'a'; 100_000], &mut wire);
        assert!(matches!(
            rx.decompress(&wire, 99_999),
            Err(InflateError::TooLarge)
        ));
        assert_eq!(
            rx.decompress(&wire, 100_000).ok().map(|v| v.len()),
            Some(100_000)
        );
        assert!(matches!(
            rx.decompress(&[0xff, 0xff, 0xff], 1000),
            Err(InflateError::Invalid)
        ));
        // A payload that ends inside a block header: refused, not looped
        // on (found by the fuzz target, with an empty payload, now read as
        // an empty message).
        assert_eq!(rx.decompress(&[], 1000).ok(), Some(Vec::new()));
        assert!(matches!(
            rx.decompress(&[0x02], 1000),
            Err(InflateError::Invalid)
        ));
        // The empty message as compressors send it: one byte.
        assert_eq!(rx.decompress(&[0], 1000).ok(), Some(Vec::new()));
        // A limit smaller than the first buffer (found by the fuzz target).
        let mut small = Vec::new();
        tx.compress(b"hi", &mut small);
        for limit in [0, 1, 2, 100] {
            let got = rx.decompress(&small, limit);
            assert_eq!(got.is_ok(), limit >= 2, "{limit}");
        }
    }
}
