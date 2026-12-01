### Changed

- **giong**: on the epoll driver, a TCP stream whose last receive came back short, or found
  nothing, waits for the next "readable" event instead of calling `recv` once more to learn
  that the socket is empty. A request/response exchange makes a quarter fewer system calls:
  `tcp-echo` went from 8.0 to 6.0 per round trip (`recv` from 4 to 2), and 201,000 round
  trips on one core took 1,110 ms instead of 1,282 ms (medians of 6 runs). A stream that has
  had urgent data, or whose end or an error was reported, is never taken for empty, and
  neither is a socket with kernel TLS (giong-tls), whose receives stop at each record. Unix
  streams (a receive stops short of a message that carries descriptors), datagram sockets,
  kqueue, the completion port and io_uring are unchanged
  ([#291](https://github.com/giong-run/Giong/issues/291)).
