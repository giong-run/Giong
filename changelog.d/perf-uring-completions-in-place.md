### Changed

- **giong**: the io_uring driver handles each completion straight from the completion
  ring instead of copying every batch into a scratch list first (the 4 KiB list per worker
  is gone), and a busy event loop no longer enters the kernel only to submit queued
  receives: they go with the next submission, at most four polls later. A TCP round trip
  takes 4.0% fewer instructions, a UDP one 3.4%, an HTTP/1.1 request 2.1%; giong-redis,
  giong-postgres and giong-mysql queries make two `io_uring_enter` calls instead of three
  (redis-get -2.0%, postgres-query -3.1% wall clock on a loopback benchmark).
