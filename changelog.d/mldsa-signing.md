### Added

- **giong-tls**, **giong-quic**: a server or client can hold an ML-DSA-44, ML-DSA-65 or
  ML-DSA-87 certificate of its own. `Certificates::from_pem`,
  `Certificates::from_pem_isolated`, `TlsConnector::client_auth` and giong-quic's
  configurations take an ML-DSA private key in PKCS#8 (RFC 9881: the seed, the expanded
  key or both, as OpenSSL 3.5 writes them) and sign the handshake with it, with giong's
  own FIPS 204 signing (hedged), since *ring* has none. It passes every pure keyGen and
  sigGen case of NIST's ACVP server (345), matches libcrux's ML-DSA byte for byte under
  fuzzing, and its signatures are checked by aws-lc-rs in handshakes. One ML-DSA-65
  signature takes 110 µs against 124 µs for aws-lc-rs (10% to 26% faster over the three
  sets); key generation is up to 17% slower than aws-lc-rs', once per key
  (`bench/results/mldsa-sign`). `GIONG_TLS_SIG=classical` refuses ML-DSA private keys
  along with the verification. No new API.

### Security

- **giong-tls**, **giong-quic**: the constant-time check (`scripts/ct.sh`) now also runs
  ML-DSA key generation, loading an expanded key and signing with the key and the random
  bytes marked secret: no branch, conditional move, memory address or division depends on
  them. A planted leak (the rejection of an attempt decided on a secret) is caught.
