### Changed

- **giong**: the epoll driver tests inline whether a descriptor is registered already
  (every socket operation asks), and no longer drains empty lists of waiting tasks for
  every event or calls out to look for blocking-thread results on every wait; a worker
  with timers armed looks at the timer wheel on a turn only once its next check time has
  passed (one comparison instead of a call that built and dropped an empty list). On
  epoll a TCP round trip takes 9.8% fewer instructions, a UDP one 8.4%, an HTTP/1.1
  request 6.4%, giong-redis commands 6.4% and giong-web routes 4.7%; on io_uring
  HTTP/1.1 requests 1.0% and giong-redis commands 1.9%. Cases without timers are
  unchanged (callgrind, `scripts/instr.py`).
