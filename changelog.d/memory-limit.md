### Added

- **giong**: `Builder::memory_limit(bytes)`, off by default: the runtime keeps the process
  under a memory limit (`0`: its cgroup's, a container's `--memory`) by pressure, without
  counting allocations. A thread of the runtime reads the cgroup's working set (use less
  inactive page cache; for a limit in bytes, also the process's resident memory) and PSI
  memory pressure, every 50 ms, every 5 ms once half the limit is used and every millisecond within 10% of it, and walks a ladder: at 20%
  left or 10% pressure the workers give back the memory they keep for reuse, at 10% servers
  pause connections that hold part of a request, at 5% they refuse new work (`GIONG-E0082`),
  at 2% and rising they close the connection holding the most request bytes (`GIONG-E0083`).
  The thresholds keep twice the largest recent burst of growth in reserve, so requests that
  each take a large share of the limit are refused early enough.
  Each change of stage is one JSON line on stderr. `Handle::memory()` returns
  `observe::Memory` (limit, use, pressure, `observe::MemoryStage`). `memory_limit(0)`
  without a cgroup limit fails with `GIONG-E0084`.
- **giong-http**: under the runtime's memory limit, servers refuse new connections and
  requests (`503` with `Retry-After: 1`, `REFUSED_STREAM`, `H3_REQUEST_REJECTED`), pause
  HTTP/1.1 connections that hold part of a request, and close the paused connection holding
  the most, at most every 100 ms in the process.
- **giong-mcp**: `overview` shows the memory limit, use, pressure and stage, and warns past
  `normal`; its own server keeps answering near the limit.
