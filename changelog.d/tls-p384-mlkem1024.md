### Added

- **giong-tls**, **giong-quic**: the post-quantum hybrid key exchange SecP384r1MLKEM1024
  (draft-ietf-tls-ecdhe-mlkem, codepoint 0x11ED: P-384 ECDH with ML-KEM-1024, the
  parameters NSA's CNSA 2.0 names), on giong-tls' own P-384 and a new ML-KEM-1024 that is
  the same code as its ML-KEM-768 at rank 4. TLS 1.3 only. Offered after X25519MLKEM768,
  so a client still sends X25519MLKEM768's key share first and names the larger group in
  its list only; a server takes SecP384r1MLKEM1024 from a client that sends it, in one
  round trip. `GIONG_TLS_KX=post-quantum-only` keeps both hybrids, `classical` neither.
  Client side 184 µs against 198 µs for the same group put together from aws-lc-rs' parts,
  server side 168 µs against 175 µs; ML-KEM-1024 alone 34 µs against 48 µs. Checked
  against every ML-KEM-1024 case of NIST's ACVP server, against libcrux's formally verified
  ML-KEM-1024 by the fuzz target `mlkem_reference`, and by handshakes both ways with the
  aws-lc-rs referee; `scripts/ct.sh` checks ML-KEM-1024 for constant time.

### Changed

- **giong-tls**, **giong-quic**: P-384 is faster than aws-lc-rs where TLS uses it. The
  field product and square are each one `mulx`/`adcx`/`adox` block (BMI2 and ADX), every
  inversion uses Bernstein and Yang's division steps (constant time for secrets), a fixed
  base point is added from affine tables, and a server makes its key pair and the shared
  secret with one inversion. A signature takes 34.5 µs (aws-lc-rs: 68.5 µs), a key pair
  29.7 µs (42.3 µs), a verification 136 µs (165 µs); a server's own work on a full
  handshake with a P-384 key and secp384r1 191 µs (212 µs), a client's on a P-384 chain
  609 µs (744 µs). The shared secret alone is still 6% slower (126 µs against 119 µs), so a
  client's secp384r1 exchange is 3% slower (164 µs against 160 µs). Raw data in
  `bench/results/p384` and `bench/results/p384-secret`.
