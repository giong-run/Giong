### Security

- **giong**: with io_uring, a send to a peer that had closed its sending side (as `nc -N` does) and
  did not read waited in a thread of the kernel's, one for each such connection, up to Linux 7.3.4.
  These threads count among those of the process: a server with 40 such clients had 44 threads until
  `Server::write_timeout` ended the connections. With more of them than its limit on threads
  (`pids.max`) allowed, it could start none of its own. A send that finds no room now comes back from
  the kernel and waits as other operations do, whatever the peer has closed; as with epoll, it then
  goes on only while its future is polled. With epoll, and on macOS and Windows, there was no such
  fault.

### Fixed

- **giong**: with io_uring, a vectored write to a socket whose send buffer has a fixed size
  (`SO_SNDBUF`) took a whole CPU while the system was at its limit for TCP memory, if the stream had
  been used with `send_file` or `splice_to` before, or was made from a non-blocking socket of the
  standard library. It now tries again after 1 to 32 ms.
