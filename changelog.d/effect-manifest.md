### Added

- **giong**: `Builder::effects(Grant)` (feature `unstable-grants`, off by default) gives the
  process an effect manifest. At `sandbox::seal`, the grant's directories become Landlock
  rules: read beneath a `ReadOnly` one, everything but execute beneath a `ReadWrite` one.
  Its listen and connect ports become Landlock TCP port rules, so the kernel refuses every
  other path and port, on io_uring's rings as well as by system call. The sandbox's
  `FileAccess` stays what is allowed elsewhere. Before the seal, giong checks its own
  operations by path against the manifest. The self-proof also tries a write to a file in
  each read-only directory, and a bind and a connect on a port the manifest does not list.
  Directories wider than the sandbox's `FileAccess` need Landlock ABI 8 (Linux 7.0):
  `Sandbox::require` fails without it, and `Sandbox::best_effort` keeps the sandbox's
  `FileAccess` for them.
