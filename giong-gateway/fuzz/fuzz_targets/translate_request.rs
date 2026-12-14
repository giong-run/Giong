//! Arbitrary bytes as a Messages request and as a Chat Completions answer:
//! no panic, and a coded refusal for what does not translate.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    giong_gateway::fuzzing::translate_request(data);
});
