### Fixed

- **giong**: on the epoll and kqueue drivers, a wait on a socket that is given up no longer
  stays with the socket. A `recv_from`, `read_from` or `accept` dropped before it was served
  (under a `timeout`, in a `select`) left its task's waker in the socket's list until the
  socket next became readable: on a UDP socket or a listener that stays silent, one for
  every task that ever waited there, each keeping its task's memory, and each compared with
  every task that came to wait. 200,000 receives given up on a silent socket, 20,000 at a
  time: 177 MB resident → 24 MB, 23.7 s → 1.6 s (`bench/results/waits-given-up`).
- **giong**: with io_uring, every task that waits in `accept` on one listener is woken for a
  connection. The listener kept the task that asked last only: of two tasks accepting on
  the same listener, the first never got a connection.
- **giong**: with io_uring, a task that waits in two `recv_from` on one socket and drops one
  of them keeps the other. The task's place among those waiting went with the one dropped,
  and the next datagram did not wake it.
- **giong**: with io_uring, a worker ends at once when thousands of operations were given up
  just before, or are still waiting. Shutting down took the square of their number, in the
  kernel, where no signal ends the process (8,000 receives: 13.7 s, now 5 ms), and the
  driver and its buffers were leaked at the end of it.
