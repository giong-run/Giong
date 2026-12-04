### Added

- **giong**: `giong::sandbox::seal()` seals a sandboxed process once start-up is done: a
  Landlock domain (ABI 8, every thread at once) and a seccomp filter (every thread at once)
  refuse running a program, reading another process, new io_uring rings, mounts, namespaces,
  modules, `bpf`, operations by path beyond the sandbox's `FileAccess` and sockets beyond its
  new `Network` setting (`Sandbox::network`, `Network::Connect` by default, `Network::None`
  for no new socket). Then a self-proof tries what is forbidden, by system call and on every
  worker's ring inline and on io_uring's kernel workers, and fails with `GIONG-E0600` if
  anything gets through. `Report::advisories` names kernel bugs that concern the sandbox
  (CVE-2026-80713 on Linux 7.0 to 7.1.7, closed by the seal). Off unless called.
