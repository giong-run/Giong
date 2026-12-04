//! The RSA public key a server sends when the client asks for it (PEM,
//! base64 and DER read by giong-mysql's own code): an error or a usable
//! key, never a panic.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_mysql::fuzzing::check_public_key(data);
});
