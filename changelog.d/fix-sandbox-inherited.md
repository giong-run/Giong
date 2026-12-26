### Security

- A service whose sandbox allows less than that of the process that started it kept what that
  process was allowed, on Linux 7.0 or newer, while `giong::sandbox::report()` said `Applied` for
  its own: with `FileAccess::ReadOnly` under a `FileAccess::ReadWrite` parent, a new io_uring could
  open files for writing, and it and the workers' own could delete and rename files and create
  directories. Code that took over such a service could use that, if the service had not called
  `seal()`. The kernel lets no process replace what it inherited, so giong now adds a filter for
  every operation its own sandbox does not allow. The workers' rings of a second runtime of one
  process (`Sandbox::best_effort()`) that allows less than the first had the same fault. What giong's
  own functions refuse was refused before too, and nothing else was affected. Since 1.6.0.

### Fixed

- `giong::sandbox::report()` no longer says that connect filters (`unstable-grants`) are applied on a
  worker of the epoll driver, which connects with `connect(2)`, nor on new rings when the effect
  manifest came with a later runtime of the process: the filter is then added.
- `giong::sandbox::report()` says so when new rings do not have the open filters of a second
  runtime's `FileAccess::ReadOnly`, because the first one allowed more.
