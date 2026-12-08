### Added

- **giong**: `Builder::hang_guard(Duration)`, off by default: a thread of the runtime's own
  reports a worker that stays awake without moving on for the given time (a task that
  blocks its thread or computes without awaiting), on stderr as one JSON line with the task
  that holds it, the CPU time its thread used, the system call it waits in (Linux) and the
  fix (`GIONG-E0027`), and again when it moves on. `Handle::hangs()` returns the last 32
  as `observe::Hang`. Workers do no extra work for it: it reads the counters `Handle::pulse`
  reads.
- **giong-mcp**: `overview` lists the hangs the runtime's hang guard reported, so an agent
  sees stalls that ended before it looked.
