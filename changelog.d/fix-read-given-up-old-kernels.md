### Fixed

- **giong**: with io_uring on a kernel without deferred task work (Linux 6.0), a `read`
  or `read_from` that was given up, under a timeout for instance, no longer takes the
  bytes or the datagram that arrive right after it. Its cancellation waited for the
  worker's next visit to the kernel, and until then the kernel completed the receive
  into a buffer nobody read: the data was lost. The cancellation now goes to the kernel
  when the future is dropped, at one system call for each read given up on those
  kernels. Linux 6.1 and newer, epoll and kqueue were not affected. What `read`'s
  documentation says is unchanged: bytes a read had already taken when it was dropped
  are lost.
