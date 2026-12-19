### Added

- **giong-gateway**: `Builder::seal` (`"seal": true`), off by default: once it serves, the
  gateway seals its process with `giong::sandbox::seal()` (seccomp on every thread, Landlock
  where the kernel has ABI 8, checked by the self-proof), so it can no longer run a
  program or open a file by its path. It keeps reaching its engines, its key files and
  its receipts' log, and it can still open connections. Engines it starts go through a launch helper made before the seal,
  which starts and stops only the configured engines. Linux only; new code
  `GIONG-E4418`. The `giong-gateway` command builds its runtime with a sandbox when
  the file seals.
- **giong-gateway**: `Backend::api_key_file` (`"api_key_file"`): an engine's key read
  from a file the gateway keeps open into each worker's key vault (giong-tls), so it is
  neither in the configuration nor on the heap. A request to the engine still carries it,
  and its buffers are not wiped when they are freed.
