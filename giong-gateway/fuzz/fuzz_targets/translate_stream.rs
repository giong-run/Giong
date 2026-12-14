//! Arbitrary bytes as an engine's Chat Completions stream, whole and in pieces:
//! the same Messages events either way, each well formed.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    giong_gateway::fuzzing::translate_stream(data);
});
