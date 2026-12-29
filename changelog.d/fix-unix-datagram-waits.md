### Fixed

- **giong**: messages that a `UnixDatagram` sends while its receiver's queue is full are no longer
  lost. With io_uring, the driver that Gióng picks by itself from Linux 6.0 on, a message that had
  to wait for room arrived **empty**, and its send returned `Ok(0)`: Linux takes the bytes out of a
  message before it looks at the queue, and the ring then sent what was left. This concerns
  `send_to`, `send_to_addr`, `send_with_fds` and `send_to_with_fds` on all of these kernels, and
  `send` from Linux 6.10 on, in all releases since 1.5.0. (On Linux 6.0 the two that pass
  descriptors failed with "Bad address" instead, and nothing arrived.) Streams, UDP and the epoll
  driver lost nothing. A program that saw `Ok(0)` from such a send, or empty messages at the
  receiver, met this.
- **giong**: with epoll, a `send_to`, `send_to_addr` or `send_to_with_fds` on a `UnixDatagram` that
  waited for room took a whole CPU until there was some.
- **giong**: a `UnixDatagram` that sends to several receivers no longer waits for one that is stuck
  before it sends to another one, and a send that waits ends when its socket is shut down.
- **giong**: with epoll, a `send_file` or `splice_to` that found no room could miss the news of room
  and wait for ever, if its task had used up its share of the turn just then.
