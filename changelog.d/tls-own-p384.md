### Added

- **giong-tls**, **giong-quic**: ECDSA signatures on P-384 (SHA-384 and SHA-256, in
  certificates and in CertificateVerify) are verified by giong-tls' own code instead of
  *ring*'s, which is three times slower for that curve: 176 µs per verification against
  481 µs (aws-lc-rs: 163 µs), and a client's full handshake with a P-384 chain takes
  794 µs instead of 2,030 µs (aws-lc-rs: 728 µs). P-384 is where PKIs are moving as
  Chrome and Edge stop trusting P-256 authority keys on 2027-03-15. Checked against every
  P-384 case of Project Wycheproof, against *ring*, and by the new fuzz target
  `p384_reference`; `GIONG_TLS_SIG=classical` goes back to *ring*'s code.
- **giong-tls**, **giong-quic**: P-384 private keys (PKCS#8 or SEC 1, through
  `Certificates::from_pem`, `from_pem_isolated` and `TlsConnector::client_auth` as before)
  sign with giong-tls' own constant-time ECDSA, and the secp384r1 key exchange is
  giong-tls' own: a signature takes 83 µs instead of 269 µs on *ring* (aws-lc-rs: 65 µs),
  an ECDH 258 µs instead of 496 µs (aws-lc-rs: 156 µs), and a server's own work on a
  full handshake with a P-384 key and secp384r1 290 µs instead of 527 µs (aws-lc-rs:
  203 µs). The nonce is hedged (the key, the hash and 32 random bytes); `scripts/ct.sh`
  checks key generation, ECDH and signing for constant time; *ring* verifies the
  signatures and interoperates on secp384r1 in TLS 1.3 and 1.2; the new fuzz target
  `p384_private_key` compares the key reader with *ring*'s. `GIONG_TLS_SIG=classical`
  leaves P-384 keys to *ring*, `GIONG_TLS_KX=classical` leaves secp384r1 to it.
