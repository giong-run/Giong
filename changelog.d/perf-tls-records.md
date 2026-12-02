### Changed

- **giong-tls**: after a TLS 1.3 handshake, giong-tls encrypts and decrypts the records
  itself, with *ring*'s AES-GCM and ChaCha20-Poly1305 as rustls does, instead of through
  rustls' general connection; rustls still does every handshake and checks every
  certificate. Peers and programs see no difference: alerts, key updates (asked for, and
  before a key reaches the suite's record limit), session tickets and `close_notify` work as
  with rustls. An HTTPS request takes 13.3% fewer instructions (12.8% on epoll) and 4 fewer
  allocations (12 to 8). TLS 1.2, configurations from `from_rustls` without
  `enable_secret_extraction` and connections kernel TLS takes stay with rustls, and
  `GIONG_TLS_RECORDS=rustls` keeps every connection there. The fuzz target `records` checks
  the new record layer (`bench/results/tls-records/`).
- **giong-http**: an idle HTTPS/1.1 connection gives its expanded record keys back after
  `Server::park_idle_after` (1 s by default) and builds them again when data comes. With the
  record layer above, an idle HTTPS connection holds 2,764 bytes of heap instead of
  5,004 (bench/instr `idle-https`), and 8,000 of them take 27.7 MiB of resident memory
  instead of 44.7 (`bench/tls-idle.sh`, one worker); an idle HTTP/2 connection over TLS
  holds 18.6% less heap (6,211 to 5,058 bytes).
