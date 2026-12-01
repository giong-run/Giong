### Added

- **giong-http** (memory): idle HTTP/1.1 keep-alive connections of `Server::serve` park.
  After `Server::park_idle_after` (default 1 s) without a request, a connection gives up its
  task: only its socket, still watched for the next request, its place under
  `max_connections` and its idle deadline are kept, and a new task serves it again when the
  client sends its next request or closes. With `bench/giong-web` on one worker, 10,000 idle
  connections take 184 bytes each on io_uring instead of 1,214 (5.5 MiB instead of
  15.3 MiB in all) and 240 bytes on epoll instead of 1,221: less than Bun 1.4.5's 0.28 KiB
  per idle connection measured in `bench/results/vs-stacks`. The idle timeout, the shutdown
  and `max_connections` work as before. A connection that sends a request at least once per
  `park_idle_after` never parks, and the request path costs no instructions more
  (`bench/instr`'s `http1` row is unchanged). TLS, HTTP/2 and Unix socket connections do not
  park; `park_idle_after` at least `idle_timeout`, or zero, turns parking off, as does an
  `idle_timeout` of 24 days or more. Method and raw data: `bench/results/idle-park/`.

### Changed

- **giong** (memory): after a burst of tasks ends, a worker gives the memory those tasks
  left behind back to the system: its spare task wakers and free task blocks, then, with
  glibc, the allocator's free pages (`malloc_trim`). It does so when a trim shrinks the task
  table, and the trims of the task and timer tables no longer wait for many sleeps of an
  idle worker (at most one hurried trim per second, before a sleep of 100 ms or more or one
  with no timer). `malloc_trim` holds the allocator's locks while it walks the free memory
  (11 ms for 100 MiB of fragmented heap, 33 ms for 300 MiB, 74 ms for 600 MiB), so the
  process calls it at most once a second, and after each call waits 1,000 times as long as
  it took: the trims take at most a thousandth of the time. Before, glibc kept the freed
  memory of thousands of task blocks resident for good, because longer-lived allocations sat
  between them.
- **giong** (memory): under epoll and kqueue, a stream's reading task waits without an
  allocation of its own (64 bytes per connection before), and a new reader replaces the
  waker of the one before rather than joining it.
