//! The input as a bearer token, and inside the claims of a token signed
//! here and then changed at a byte the input picks: no panic, the signed
//! token passes and the changed one is refused (see
//! `giong-web/src/fuzzing.rs`).
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_web::fuzzing::check_jwt(data);
});
