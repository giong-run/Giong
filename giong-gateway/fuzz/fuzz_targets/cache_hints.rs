//! Arbitrary bytes as a request body marked for a provider's prompt cache:
//! no panic; the marked body still scans and reads as the body the client
//! sent with only the gateway's marks added, none where the client had one.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    giong_gateway::fuzzing::cache_hints(data);
});
