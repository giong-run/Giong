### Changed

- **giong-redis**: a command is one future again. Since the cluster client
  (1.6.16) every command went through a second future that only awaited the
  first; without it a `GET` takes 32 instructions fewer on both drivers
  (6,893 to 6,861 on io_uring, 7,335 to 7,303 on epoll, `bench/instr`).
