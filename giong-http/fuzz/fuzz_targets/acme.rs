//! What a certificate authority answers the `acme` client: the directory,
//! an error, a header, a time. Never panics, and what goes into a message
//! is one line of bounded length.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_http::fuzzing::check_acme_answer(data);
});
