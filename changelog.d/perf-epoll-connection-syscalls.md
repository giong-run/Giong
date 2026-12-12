### Changed

- **giong**: a TCP connection on the epoll driver costs 15 system calls instead of 19 on
  Linux. Sockets giong makes or accepts there are made non-blocking from the start instead
  of with an `ioctl` each (a socket from `from_std` or `from_raw_fd` still gets one), a
  connect ends with a second `connect` instead of `getsockopt` and `getpeername`, and a new
  client stream skips the receive it would make before any data could have come. Errors
  and results are as before; io_uring and the other systems are unchanged.
