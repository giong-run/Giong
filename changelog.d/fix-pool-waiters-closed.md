### Fixed

- **giong**: sockets closed while they wait for a receive buffer (a timeout, a task aborted)
  no longer leave an entry and their task's memory behind until a buffer comes back.
