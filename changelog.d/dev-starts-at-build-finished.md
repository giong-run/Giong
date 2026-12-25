### Changed

- **giong-cli**: `giong dev` starts the new build, and tells a compiler error, as soon as cargo
  says that the build is done, not once cargo has exited, and it no longer reads the whole new
  binary first to see whether that one serves already. From cargo's last message to the start of
  the service a save took 26 ms and takes 3 (web template, medians on a busy Linux machine).
- **giong-cli**: `giong check` no longer asks whether clippy is installed before it runs it, only
  when it could not run. With nothing to compile it takes 144 ms instead of 189 (medians, the
  same machine).
