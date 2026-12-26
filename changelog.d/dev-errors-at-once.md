### Changed

- **giong-cli**: a change that does not compile is told at once. `giong dev` said so, to the
  terminal, `giong dev status` and `giong dev wait`, only after the build that served had
  stopped: in the web template 346 ms after the save, 124 ms now, and with one request still open
  10.3 s, 0.13 s now. On Linux the port also refuses clients from that moment, where they
  waited in a queue nobody took from, and the next save builds without waiting either.
- **giong-cli**: a save while `giong dev` builds ends that build, with everything cargo started,
  and the newest files are built at once; the errors of a build older than the files are not
  shown. A build starts 10 ms after a save instead of 30 (macOS and Windows: 10 ms after the
  change is seen instead of 120), since it can be given up for the next one.
- **giong-cli**: on macOS `giong dev` and `giong dev wait` ask the system about processes
  themselves instead of starting `ps`, two for each of many looks a second, and `kill`. A giong of
  1.6.38 or older, such as the `giong mcp` that an editor still runs, does not see a `giong dev`
  of this version there: restart that one after the update.

### Fixed

- **giong-cli**: `giong dev` started again right after Ctrl-C, or after the runner was killed, was
  refused with `GIONG-E5014` because the service it had just stopped still held the port. It waits
  for that service now, and after a second tells it to end (nobody had on macOS, nor a service
  built without giong): it serves 0.46 s after the Ctrl-C.
- **giong-cli**: a `SIGTERM` that ends `giong dev`, as an editor or a script sends it, ends its
  service too. On macOS, and for a service built without giong, the service stayed and kept the
  port.
- **giong-cli**: `giong dev status`, `wait`, `stop` and `logs` run inside a git submodule find the
  `giong dev` of the project around it, whose service is built from the submodule's files too.
