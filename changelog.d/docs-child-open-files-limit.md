### Changed

- **giong**: `docs/DEPLOYMENT.md` and `Builder::raise_open_files_limit` show how to give
  only the children that use `select(2)` the soft open-files limit the process started with,
  and why giong does not do it for every child: a `pre_exec` turns each spawn into a `fork`,
  37.6 ms instead of 1.9 ms from a 1 GB parent
  ([#372](https://github.com/giong-run/Giong/issues/372)).
