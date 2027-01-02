//! What a server reads to choose among its certificates: the trust anchors a
//! ClientHello names, the issuer and proof of a Merkle Tree Certificate, and
//! the `CERTIFICATE PROPERTIES` beside it. Never panics; a pattern contains
//! an ID exactly if the numbers in both say so.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_tls::fuzzing::check_trust_anchors(data);
});
