### Fixed

- **giong-postgres**, **giong-mysql**, **giong-redis**, **giong-http** (client): a pooled
  connection no longer belongs to the `giong::budget::Budget` of the task that needed it first. Its
  tasks took places of that tenant for as long as it was open, and its reads and writes waited for
  that tenant's I/O slots: once those were taken, the requests of every other tenant on the
  connection waited too, and with a limit of one the connection stood still at once. The first
  connection of `Cluster::connect` and the task that reads the slot map of a Redis Cluster again
  after a redirection are outside that budget too.
- **giong-http**: so is the task that measures the delay of a worker for `max_queue_delay`, which
  the first request started.
- **giong**: a DNS lookup that several tasks wait for is charged to the budget of none of them. One
  asked again over TCP waited for the I/O slots of the task that asked first, and timed out for
  all.
- **giong-web**: neither is the task that exports the spans of `Otlp`.
- **giong-http** (`unstable-handoff`): a connection that a server takes over at a deploy is charged
  to the budget in which that server runs, as those are that it accepts itself. In 1.6.39 it was
  charged to none.
- **giong**: a handshake of an `IpcListener` no longer belongs to the `giong::budget::Budget` of the
  task whose `accept` took the connection. Any `accept` of the listener may return it, but it waited
  for that tenant's I/O slots: while those were taken, a client that had done its part was refused
  after 5 seconds, also when a task outside the budget waited in `accept`.
