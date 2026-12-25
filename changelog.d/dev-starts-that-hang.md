### Fixed

- **giong-cli**: `giong dev` no longer waits for all of `--ready-timeout` (30 s) on a build that
  hangs before it serves: a save that mends it is built after a second (after 2, 4, ... seconds
  when several in a row hang), and `giong dev stop` ends such a start, or a build of the
  project's own code, at once instead of after 30 or 5 seconds.
- **giong-cli**: `giong dev` started right after Ctrl-C was at times refused its port
  (GIONG-E5014): the kernel lets go of an io_uring socket some milliseconds after its process
  is gone. It waits for that now.
- **giong-cli**: after `giong dev stop`, a program that the service had started before it bound
  its address (a CSS or bundler watcher) no longer keeps the port open on Linux.
- **giong-cli**: a line of many megabytes in the service's output goes to `.giong/dev.log` only.
  The runner kept up to 400 such lines in memory, and `.giong/dev.json` got all of one when
  the service then ended.
