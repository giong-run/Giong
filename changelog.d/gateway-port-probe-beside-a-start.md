### Fixed

- **giong-gateway**: an engine's start is no longer refused with `GIONG-E4412` ("another
  program listens on its port") for a port that nothing holds. The gateway learns whether
  an engine's `{port}` is free by listening on it for a moment, when it is built and before
  each start. A process that another thread started in that moment (an engine of a second
  `Gateway` in the same process) kept a copy of that listener from its fork to its exec,
  and a start that looked at the port before that exec found it taken. The gateway now
  starts no process while it probes a port, and probes none while it starts one. Seen in
  the gateway's own tests, where nine gateways start engines side by side
  ([#1002](https://github.com/giong-run/Giong/issues/1002)); one gateway alone picks its
  ports before it starts anything. A process that your own code starts in that moment
  still keeps the copy until its exec.
