//! Arbitrary bytes as a streamed answer, whole and cut into pieces: no
//! panic, the same `usage` either way, and bounded memory between pieces.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    giong_gateway::fuzzing::usage(data);
});
