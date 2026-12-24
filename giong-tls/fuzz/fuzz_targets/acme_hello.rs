//! What a server whose certificates an ACME client keeps reads of a
//! ClientHello before rustls does: whether a certificate authority checks
//! a name (`acme-tls/1`). Never panics; for every ClientHello that rustls
//! takes, it finds the same name and the same protocol as rustls.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_tls::fuzzing::check_hello(data);
});
