### Added

- **giong**: `TcpStream::splice_to` and `UnixStream::splice_to` move bytes from one stream
  to another until the source ends or a limit is reached, what a proxy does with a body or
  a tunnel. On Linux the bytes never enter the program: each step is a non-blocking
  `splice(2)` through a pipe, made when the socket is ready, on io_uring and on epoll alike
  (io_uring's own splice would hold a blocking kernel thread per waiting connection). A
  one-worker proxy moving 8 streams spent 23% less CPU per GiB than a `read` and
  `write_all` loop and 20% less than one with `recv_into`, and moved 30% more per second;
  forwarded bodies of 64 KiB and 1 MiB cost 32% less CPU each, 16 KiB ones 11% less, and
  calls of 4 KiB or less copy through a buffer, so they cost the same as the loop. It may
  follow `recv` on the same stream (what `recv` already took in goes first, and a limit
  inside it leaves the rest to the next `recv`). Each worker keeps up to 4 empty pipes for
  later calls; pipes that carry a stream are enlarged to 1 MiB within a quarter of the
  user's pipe pages (`fs.pipe-user-pages-soft`), so a busy proxy never shrinks the pipes of
  other programs. On macOS and Windows the same call copies through one 64 KiB buffer. No
  new error code, and no change for code that does not call it. Method and raw data:
  `bench/pipelines`, `bench/results/pipelines-splice/`.
