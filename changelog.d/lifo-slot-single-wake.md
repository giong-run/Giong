### Changed

- **giong**: `Builder::lifo_slot` polls a woken task at once only when it is the only task
  the running poll woke or spawned (a request handed to another task, its answer). Tasks
  woken or spawned together by one poll (an HTTP/2 connection's streams, a batch of
  spawns) now run in the order they were woken, as without the slot, and what they wake
  waits until all of them have run, so a task that gathers their work (a group commit,
  giong-postgres's `batch_reads`, a connection's writer) finds all of it in one poll. Ten
  HTTP/2 requests at once on one connection now take 0.5% more instructions with the slot
  than without it (1.5% on io_uring and 8.7% on epoll before), giong-durable's group
  commit keeps its batches, and tasks spawned together start in the order they were
  spawned. A round trip between two tasks while 64 others are runnable takes 68% fewer
  instructions than without the slot (66% before).
