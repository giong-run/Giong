### Fixed

- **giong**: under `giong dev` on io_uring, a worker whose thread was blocked (a handler
  calling `std::thread::sleep`) no longer keeps new connections from the other workers or,
  after a restart, from the next build. io_uring's accept waits on the shared listening
  socket as an exclusive waiter, so each new connection woke only the blocked worker, which
  could not take it: fresh connections timed out until the old build exited. Inherited
  listeners now wait for the socket to be readable and accept themselves. Only `giong dev`'s
  path changes; listeners a service binds itself are untouched.
