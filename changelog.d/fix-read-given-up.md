### Fixed

- **giong**: with io_uring, a `read` or `read_from` that was given up, under a timeout or
  in a `select` for instance, no longer takes the bytes or the datagram that arrive right
  after it. Two cases lost them into a buffer nobody read. On every kernel: a read
  dropped in the turn it was first polled in was still handed to the kernel at the end
  of that turn, with its cancellation behind it, and took what was in the socket by
  then; it is now withdrawn before the kernel sees it. On a kernel without deferred task
  work (Linux 6.0): the cancellation of a read the kernel already had waited for the
  worker's next visit to the kernel, and the kernel completed the read as soon as data
  came; the cancellation now goes to the kernel when the future is dropped, at one
  system call for each read given up on those kernels. epoll and kqueue were not
  affected. What `read`'s documentation says is unchanged: bytes a read had already
  taken when it was dropped are lost. The withdrawal holds for every operation, not for
  reads alone: with io_uring a `write`, a `send_to`, a `connect` or a file operation
  whose future is dropped in the turn it was first polled in is not handed to the
  kernel any more, so such a write is not sent, where it usually went out before. A
  close still runs to its end. epoll and kqueue make the attempt at the first poll, as
  before.
