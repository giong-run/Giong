### Added

- **giong-tls**: `Certificates::from_pem_isolated(cert, key_file)`, `add_pem_isolated` and
  `replace_pem_isolated` keep a certificate's private key out of the server. A separate
  key process reads the key file, makes itself non-dumpable, seals itself with a seccomp
  filter and only signs handshakes, so a bug that lets an attacker read the server's memory
  or run code in it cannot take the key away. Linux (x86_64, aarch64); off unless used.
  Only full handshakes sign: on a 4-vCPU VM a full handshake took 11-12 µs more with the
  key process on the server's core (+1.5% to +2.9%), 51-66 µs more when it is woken on an
  idle core, and a server on one core made 3.7% fewer full handshakes per second; resumed
  handshakes cost the same (`bench/key-process.sh`). New codes `GIONG-E2030` (the key
  process did not start) and `GIONG-E2031` (it stopped answering).
