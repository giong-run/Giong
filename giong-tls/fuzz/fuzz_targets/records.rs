//! giong-tls' own TLS 1.3 records (src/records.rs) reading what a peer
//! sends after the handshake: data, records of any content type and
//! content, key updates asked for or not, padding and corrupted bytes, in
//! reads of any size. Never panics; reads exactly the data sent while every
//! record is well-formed; a failure stays.
#![no_main]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;

/// A certificate for "localhost", made once.
fn cert() -> &'static (String, String) {
    static CERT: OnceLock<(String, String)> = OnceLock::new();
    CERT.get_or_init(|| {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("a certificate");
        (key.cert.pem(), key.key_pair.serialize_pem())
    })
}

fuzz_target!(|data: &[u8]| {
    // Byte 0: seed for the read sizes. The rest: what the peer does.
    let [seed, input @ ..] = data else {
        return;
    };
    let mut state = u32::from(*seed) | 1;
    let piece = move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state as usize
    };
    let (cert, key) = cert();
    giong_tls::fuzzing::check_records(cert.as_bytes(), key.as_bytes(), input, piece);
});
