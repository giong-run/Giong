### Changed

- **giong-tls**: what is left of a write after 64 KiB, if it is no more than 16 KiB, is encrypted and
  sent with them and not in a send of its own. HTTP/2 writes 64 KiB and a few bytes at a time, so
  each of its writes was two sends, and on io_uring the small one kept the large ones of other
  connections waiting. Answers of 16 MiB over HTTP/2 and TLS, one server CPU: 16 connections 57%
  more MB/s from memory and 55% more from a file, one connection 17% and 14% more
  (`bench/results/downloads`).
- **giong-http**: small pieces of a streamed body (`Body::channel`) that are ready one after the
  other leave in one write of about 64 KiB, over HTTP/1.1 and HTTP/2, and not in a write each. A
  piece with nothing ready behind it is written at once, as before. A body sent in pieces of 4 KiB
  over 16 connections: 717 -> 2,752 MB/s over HTTP/1.1, 726 -> 1,866 with TLS, 628 -> 1,747 over
  HTTP/2; in pieces of 16 KiB 17 to 49% more.
