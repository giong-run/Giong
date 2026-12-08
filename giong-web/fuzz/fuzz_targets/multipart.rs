//! The input as a `multipart/form-data` body, read whole and in pieces of
//! sizes its first two bytes pick: both reads agree, and every file name is
//! a bare name (see `giong-web/src/fuzzing.rs`).
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_web::fuzzing::check_multipart(data);
});
