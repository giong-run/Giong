### Changed

- **giong-http**: on io_uring, a WebSocket that has been silent for half its idle timeout waits in
  the kernel with a poll request instead of a receive, on the server and in the client. With 8,000
  silent connections each takes about 1,477 bytes in all, process and kernel, instead of 2,080.
  Going silent costs 13 µs more of CPU, once after each time it was busy
  (`bench/results/idle-rest`).
