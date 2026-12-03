//! The key shares of X25519MLKEM768 (src/pq) as a peer sends them: to a
//! server (an ML-KEM-768 encapsulation key and an X25519 public key), to a
//! client (a ciphertext and a public key), and as changes to the share of
//! an honest server. Never panics; a share is taken exactly when it is
//! well-formed; a changed ciphertext gives another secret, never an error.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_tls::fuzzing::check_key_shares(data);
});
