//! Arbitrary bytes through the serde backend: no panic, and it judges every
//! input as `parse_bytes` does (the same value, or an error of the same
//! kind at the same byte), skipping included; and the serde writer writes
//! what `parse_bytes` read as `to_string` does. See
//! `giong_json::fuzzing::serde_agrees`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    giong_json::fuzzing::serde_agrees(data);
});
