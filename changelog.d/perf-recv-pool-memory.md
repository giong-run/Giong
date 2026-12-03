### Changed

- **giong**: an io_uring worker makes less of its receive buffer pool resident. The ring of
  whole buffers now counts the buffers its readers still hold against its target, so the ring
  and its readers together stay within it, instead of the ring being refilled to its full
  target on top of them (the kernel takes ring entries in order, so every buffer that passes
  through a ring becomes resident); at least a quarter of the target stays in the ring for the
  next batch, and the target still doubles when the ring runs dry. The packed ring starts with
  4 buffers instead of 16. The HTTP server of `bench/run.sh` holds 4.10 MB after load instead
  of 4.65 MB on one core (Tokio: 3.93 MB), 7.85 instead of 8.52 MB at 200 connections, and
  5.98 instead of 6.61 MB on two cores; the pool's resident pages go from 168 to 92. On a
  Linux arm64 runner: 3.6 instead of 4.1 MB on one core (Tokio: 3.3), 5.4 instead of 6.2 MB
  on two. Requests per second are unchanged except the `users` route, 0.25-0.36% lower on
  arm64, and `bench/instr` counts move by at most 0.27% (udp-echo +10 instructions per
  datagram). `bench/results/pool-memory/`.
