### Fixed

- **giong**, **giong-http**: a server started after `giong::sandbox::seal`, as a sealed
  giong-gateway does, now refuses new connections when memory runs out
  (`Server::min_free_memory`), and its default `max_buffered_request_bytes` goes by the
  container's memory limit. The sealed sandbox kept it from opening the files that say how
  much memory is left, so it took connections until the kernel killed it. `seal` now opens
  them, for reading only, before it seals.
