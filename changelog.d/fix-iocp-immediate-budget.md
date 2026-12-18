### Fixed

- **giong** (Windows): an operation whose call ends at once on the I/O completion port
  driver (a file read the cache holds, a send into a socket with room) now takes a unit of
  the task's budget, as on the readiness drivers. A task reading a cached file in a loop
  kept its worker to itself before, and the worker's other tasks did not run until the
  loop ended ([#1016](https://github.com/giong-run/Giong/issues/1016)).
