### Changed

- **giong-cli**: `-h` is `--help` of `giong` and of every command, and `giong -V` is `giong
  --version`. They were refused, with the long form as the fix.
- **giong-cli**: `giong bench` refuses a project that takes no HTTP request before it builds it: a
  gRPC service, or one that listens nowhere, such as a queue of jobs. It built a release of either
  first, for a minute or more, and then said so. One that depends by path on a crate outside the
  workspace, which may listen, is still built and asked. `--path` measures one it takes for such a
  project.
