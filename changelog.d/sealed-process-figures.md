### Fixed

- **giong**: `/metrics` (`metrics::Registry::with_runtime`) keeps the process families, such
  as `process_resident_memory_bytes` and `process_open_fds`, after `giong::sandbox::seal`
  with `FileAccess::None`. The sealed sandbox kept giong from opening the files they are read
  from: before Linux 7.0 all but `process_max_fds` went missing, on later kernels
  `process_start_time_seconds`.
- **giong-mcp**: the `overview` tool keeps the process's figures and limits after such a
  seal, when the server was started before it, and says so when it was started too late.
  They were `null`, all of them before Linux 7.0. `workers_from` now comes from the runtime
  and is right in a sealed process and for a server started from a pinned worker, where it
  said `set`. `open_fds` no longer counts the descriptor opened to count them.

### Changed

- **giong**: a scrape of `/metrics` asks Linux 6.2 and later for the number of open
  descriptors instead of listing them one by one, which held up a worker for longer the more
  connections the process had.
