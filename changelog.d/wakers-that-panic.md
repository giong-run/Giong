### Fixed

- **giong**: a panic in a waker that the application wrote itself (`std::task::Wake`) no longer
  ends the runtime when a timer, an operation or an awaited task calls it. Only that wake-up is
  lost, and the panic hook reports it, as with a panic in a task. One called for a signal no longer
  keeps every later signal from waking whoever waits for it. Whoever sends on a channel, or drops
  its end, no longer gets the panic of the waker it calls, which aborted the process when it was a
  task that panicked itself (a send on the unstable `sync::local` still gets it). Where one call
  wakes several (a place given up in a `Budget`, `Notify::notify_waiters`, a channel closed on its
  senders) the others are woken. Nor does such a panic end the guard of `Builder::wait_guard`, which
  wakes whoever waits for a mutex to read again who has it.
- **giong**: a panic in the destructor of what the runtime drops by itself, the buffer of a
  cancelled operation or the last reference to a waker, no longer ends the runtime. Nor does it keep
  a dropped socket open or an operation from being cancelled, whose buffer the kernel then wrote to
  when it was freed. When the runtime stopped, such a panic came out of `block_on` with the rest
  left as it was, and no other runtime could start on that thread (`GIONG-E0012`). What the panic
  carries may panic too when it is dropped: that ended the worker, or, with the value of a
  `spawn_blocking` or `spawn_compute` whose handle was gone, cost the lane a thread for good.
- **giong**: where several tasks wait on one listener or UDP socket, a waker of one that panics
  when it is dropped or cloned no longer costs the next task its wake-up, or the task that was just
  served its connection or datagram. When the event loop called it, it ended the runtime.
- **giong**: a waker made by hand that panics when it is cloned no longer leaves a bounded channel
  or a `Semaphore` counting a task that does not wait, after which nobody else got room or a
  permit. A receive on a bounded channel that has its value returns it whatever the clone does: the
  value was lost, and the sender given its room never heard of it.
- **giong**: on epoll, an operation that could not start because the waker it called panicked keeps
  no I/O slot of its `Budget`, and is not counted as one under way. On epoll as well, a file whose
  operation could not start because the waker panicked when it was cloned is closed when it is
  dropped: it stayed open for good.
- **giong**: a value whose destructor panics no longer keeps others waiting for good: the senders
  of a bounded channel whose receiver is dropped with it, and the receivers of a `watch` channel in
  which it is replaced.
- **giong**: `Budget::reserve`, the handles of `spawn_on`, `spawn_blocking`, `spawn_compute` and
  `Scope::spawn`, and the accept of a listener that workers share let go of a waker without their
  own lock too: one that owns what they wait for made the thread wait for itself for good. And a
  bounded channel that tells a task to yield calls its waker without the lock, as does a second
  `TcpListener` or `UdpSocket` on an address on Windows, which wakes the task that waits on the
  first.
- **giong-postgres**, **giong-mysql**, **giong-redis**, **giong-http**: a panic in a waker that the
  application wrote no longer ends the task that reads a connection which others share, after which
  their queries or HTTP/2 requests on it waited for good or until they timed out. Whoever gives a
  connection back to a pool, or sends a piece of a body, no longer gets the panic of the task that
  waits for it.
- **giong-tls**: nor does a task that sends on a `TlsStream` get that of another that waits to send
  on it, and the others that wait are woken.
- **giong-http**: whoever sends a response body piece by piece, or reads a request's, may do so on
  an executor of its own that runs or drops the task as soon as its waker is called. The body was
  still borrowed then: the client never got the end of the response, or the process aborted.
- **giong-http** (`unstable-handoff`): a waker of the program's own that polls `Server::serve` and
  panics no longer ends the hand-over at a shutdown. The connections whose requests were still
  being answered were lost, and the shutdown took 30 seconds longer (`Server::write_timeout`).
