//! What the ACME client reads of the certificate an authority sends: its
//! dates, its names, and its name for renewal. Never panics.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_tls::fuzzing::check_certificate(data);
});
