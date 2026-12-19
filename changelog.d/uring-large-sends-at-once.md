### Changed

- **giong**: with io_uring, a stream write of 64 KiB or more from a buffer of the task's
  own (a `Vec`, a `String`, an owned `Cow`) goes to the kernel at once, also while other
  tasks of the worker are runnable, instead of waiting in the submission queue for the end
  of the worker's turn: by then the bytes the task had just written had left the cache and
  the answer had waited for the others to be built. Smaller writes and shared bytes
  (`'static`, `Rc<[u8]>`, `Arc<[u8]>`) are sent as before. On one core, with a load
  generator that never sleeps: `giong-http` answers of 64 KiB built for each request over
  64 connections, 54,500 → 67,300 requests per second (epoll 64,600); of 256 KiB over 16
  connections, 19,600 → 23,800, the 99th percentile of the latency 1,421 → 936 µs; a raw
  server's 64 KiB answers over 16 connections, 58,900 → 63,100, 532 → 378 µs
  (`bench/results/large-sends`).
