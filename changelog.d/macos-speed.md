### Changed

- **giong**: macOS makes fewer system calls. A TCP message is received with one call instead
  of two, a new connection is accepted and registered with two instead of six, and an answer
  no longer raises an event when the peer acknowledges it. A busy worker that looks for
  events no longer sleeps up to 12 µs when there are none. Tasks that share a UDP socket ask
  an empty one once, not once each. `fs::read`, `fs::Root::read` and `fs::write` go to a
  blocking thread once for the whole file, not once a step. While short reads of an open file
  follow each other closely, the blocking thread waits a few microseconds for the next one
  before it sleeps.

### Fixed

- **giong**: on macOS a read of a named pipe (`fs::read`, `File::read_at`) could wait forever:
  the system does not report that the last writer has gone, nor what a writer adds in the
  middle of a long write. The read now also looks on a timer.
- **giong**: `File::read_at` and `File::write_at` with more than 2 GiB failed with `EINVAL`
  on macOS; they now transfer part of it, as on Linux.
