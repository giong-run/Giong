### Fixed

- **giong**: a wait on a socket that is given up no longer stays with the socket. On the
  epoll and kqueue drivers a `recv_from`, `read_from` or `accept` dropped before it was
  served (under a `timeout`, in a `select`) left its task's waker in the socket's list
  until the socket next became readable: on a UDP socket or a listener that stays silent,
  one for every task that ever waited there, each keeping its task's memory, and each
  compared with every task that came to wait. 200,000 receives given up on a silent
  socket, 20,000 at a time: 177 MB resident → 22 MB, 21.7 s → 0.17 s
  (`bench/results/waits-given-up`). On Windows the same wakers stayed in the driver's
  lists; they no longer do.
- **giong**: with io_uring, a connection goes to the task that has waited longest in
  `accept`, and every task that waits there gets one. The listener kept only the task that
  asked last: of two tasks accepting on the same listener the first never got a
  connection, and when the task that was woken for one had dropped its `accept`, nobody
  else was woken for it.
- **giong**: with io_uring, a task that waits in two `recv_from` on one socket and drops one
  of them keeps the other. The task's place among those waiting went with the one dropped,
  and the next datagram did not wake it.
- **giong**: with io_uring, a worker ends at once when thousands of operations were given up
  just before, or are still waiting. Shutting down took the square of their number, in the
  kernel, where no signal ends the process (8,000 receives: 17 s, now 4 ms), and the
  driver and its buffers were leaked at the end of it.

### Changed

- **giong**: tasks that wait in `accept` on one listener, or in `recv_from` on one datagram
  socket, no longer cost each other anything, and are woken one at a time, the one that
  has waited longest first, on every driver (epoll and kqueue woke all of them for each
  connection or datagram). Every driver looked through the tasks already waiting when one
  more came; now each waiting future has a seat in a list it joins and leaves without a
  search. One wave of 200,000 `recv_from` under a timeout on one socket: 11.4 s with
  io_uring and 22.9 s with epoll → 0.23 s and 0.28 s (Tokio 1.54: 0.31 s). One task
  waiting, the usual case, uses no list at all. A task that keeps its `accept` or
  `recv_from` without polling it (the other arm of a `select` is busy) holds up nobody
  behind it: when it was woken and has not looked by the end of its turn, the next one is
  woken instead, and its wait goes to the back of the line until it polls again.
- **giong**: with io_uring, a closed connection no longer costs a lookup in a hash table
  that was nearly always empty. Instructions per operation (`bench/instr`): a TCP
  connection opened, used once and closed −4.2%, a UDP echo −7.8%, a TCP echo −1.2%.
