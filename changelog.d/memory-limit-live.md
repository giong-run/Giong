### Fixed

- **giong**, **giong-http**: a container's memory limit that is changed while the server runs
  (a Kubernetes pod resized in place, `docker update --memory`) now counts.
  `Builder::memory_limit`, `Server::min_free_memory` and the default
  `max_buffered_request_bytes` read it once at the start before, so a server started in 512 MiB
  and lowered to 256 MiB went on taking work until the kernel killed it, and one that was given
  more memory went on refusing work as if it had not. They now follow the limit within a
  tenth of a second.
