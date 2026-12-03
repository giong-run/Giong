### Changed

- **giong-http**: an HTTP/2 connection over TLS with no stream open gives its expanded record
  keys back after `Server::park_idle_after` (1 s by default), as an HTTP/1.1 one does, and
  builds them again with the next record. An idle HTTP/2 connection over TLS holds 3,970 bytes
  of heap instead of 5,058 (bench/instr `idle-h2-tls`), and 8,000 of them take 38.1 MiB of
  resident memory instead of 45.2 (54.3 before giong-tls encrypted its own records;
  `bench/results/h2-tls-rest/`).
