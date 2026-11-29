### Added

- **giong**: the `allocator-api` feature (Rust 1.100, the first release with a stable
  `Allocator` trait; off by default, and the rest of giong stays on Rust 1.80):
  `giong::arena::Arena`, memory for one request that implements `Allocator`
  (`Vec::new_in(arena.clone())`, `Box::new_in`). It serves allocations by moving a pointer
  forward in blocks that the worker reuses (a thread keeps up to 64 free 4 KiB first
  blocks), reuses the room of the last allocation freed (a growing `Vec` grows in place),
  and gives everything back at once when the last clone is dropped.
- **giong-postgres**, **giong-mysql**: with `allocator-api`, `Client::query_in(sql, params,
  &arena)` and `Pool::query_in`: `query` with the rows' values and the list of rows in an
  arena (`Vec<Row, Arena>`, the same `Row`), three of the client's five allocations per
  statement fewer. Against bench/instr's fake servers with glibc's malloc, instructions per
  query -2.5% (io_uring) and -1.8% (epoll) for PostgreSQL, -2.7% and -1.7% for MySQL; with
  the instr gate's fixed-cost allocator, -0.15% to -0.23% (`bench/arena.py`, results in
  `bench/results/arena/`). Built without the feature, nothing changes.
