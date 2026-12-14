//! Arbitrary bytes as a request body: no panic; the scanner judges the body
//! as giong-json does (same `model` and `stream`), and a model rewritten
//! into an accepted body leaves the rest of it unchanged.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    giong_gateway::fuzzing::scan(data);
});
