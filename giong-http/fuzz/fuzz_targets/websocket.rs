//! The WebSocket frame parser (both directions, with and without
//! permessage-deflate): never panics, gives the same messages however the
//! input is split, keeps every message within the limit, and every message
//! encodes back to itself.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Byte 0: direction, compression and limit. Byte 1: seed for the
    // piece sizes.
    let [flags, seed, input @ ..] = data else {
        return;
    };
    let masked = flags & 1 != 0;
    let deflate = flags & 2 != 0;
    let max = [0, 1, 125, 126, 65_536, 1 << 20][usize::from(flags >> 2) % 6];
    let mut state = u32::from(*seed) | 1;
    giong_http::fuzzing::check_websocket_frames(input, masked, deflate, max, || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state as usize
    });
});
