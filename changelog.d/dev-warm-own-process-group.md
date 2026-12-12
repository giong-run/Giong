### Fixed

- **giong-cli**: `giong dev --warm` stopped a warm build by stopping (`SIGSTOP`) and then
  killing its processes inside the runner's own process group. A kernel that finds a
  process group orphaned while it has a stopped member sends `SIGHUP` to every process of
  the group, and on macOS that could happen during the kill, ending `giong dev` and the
  service (seen as a unit test's process dying of `SIGHUP` on macOS 26). A warm build is
  now a process group of its own, killed with one signal and with no process stopped
  first. As Ctrl-C in the terminal no longer reaches that group, the build ends when its
  runner does, however the runner ends (also when it is killed, which left the build
  running before).
