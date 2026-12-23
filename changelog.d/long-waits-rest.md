### Changed

- **giong**: on io_uring, a stream that has waited for data for 15 to 30 seconds (`recv` on a
  `TcpStream` or `UnixStream`, and so HTTP/2 and gRPC connections) waits in the kernel with a poll
  request instead of a receive, as connections parked by giong-http already did. With 8,000 idle
  connections a plain TCP connection takes 904 bytes in all, process and kernel, instead of 1,503,
  and an HTTP/2 connection 2,686 instead of 3,285. Connections that receive something at least
  every 15 seconds cost what they did; the others 5 to 7 µs more of CPU per wake-up, and 6 to 12 µs
  once, the first time. Above about 16,000 connections per worker some keep the receive. Not on
  Linux 6.0 and 6.1.0 to 6.1.6 (`bench/results/long-waits`).
