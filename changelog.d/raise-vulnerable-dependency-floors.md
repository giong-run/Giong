### Security

- **giong-quic**, **giong-tls**: the lowest dependency versions the crates
  accept now leave out releases with published security fixes, so an older `Cargo.lock` can
  no longer keep a vulnerable version under them. quinn-proto 0.11.19 (was 0.11.15) fixes
  [RUSTSEC-2026-0523](https://rustsec.org/advisories/RUSTSEC-2026-0523.html), one
  `MAX_STREAM_DATA` frame naming a high bidirectional stream that made a server open every
  stream below it (up to 2^40 for `accept_bi`), and
  [RUSTSEC-2026-0524](https://rustsec.org/advisories/RUSTSEC-2026-0524.html), an unbounded
  Retry token on the client. rustls 0.23.46 (was 0.23.33) carries four fixes, among them a
  1 GB pre-authentication allocation in certificate decompression. rustls-webpki 0.103.16
  (was 0.103) and webpki-roots 1.0.10 (was 1) stop trusting the distrusted emSign
  certificates ([RUSTSEC-2026-0382](https://rustsec.org/advisories/RUSTSEC-2026-0382.html),
  [RUSTSEC-2026-0381](https://rustsec.org/advisories/RUSTSEC-2026-0381.html)). A new
  giong-quic test sends the RUSTSEC-2026-0523 frame inside a real connection: the server
  closes it with `STREAM_LIMIT_ERROR` and hands out no streams past its limit (with
  quinn-proto 0.11.18 it handed out 34 against a limit of 8). No API change; a fresh
  `Cargo.lock` already resolved to the fixed versions.
