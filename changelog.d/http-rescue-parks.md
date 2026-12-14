### Changed

- **giong-http**: with `Server::rescue_after` (the `rescue` feature), idle connections now
  park as those of any `serve` do (`park_idle_after`), instead of keeping their tasks: an
  idle connection takes 526 bytes of resident memory on io_uring and 662 on epoll instead
  of 1,506 and 1,654 (10,000 idle connections, two workers; 212 and 336 without
  `rescue_after`, unchanged). A parked connection is still one another worker answers on
  while its own is held up; it then gets its task back, and its idle timeout counts from
  that answer. Method and raw data: `bench/results/rescue/` ("Idle connections").
