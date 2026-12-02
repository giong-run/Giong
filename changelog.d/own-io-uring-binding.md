### Changed

- **giong**: the io_uring driver runs on giong's own binding (`src/sys/uring.rs`) instead
  of the `io-uring` crate, which leaves giong's dependencies (it stays a test
  dependency: a test checks that each of the 32 kinds of submission entry giong builds is
  byte for byte the entry that crate builds). The ring keeps its own copies of the
  submission tail and the completion head instead of making a queue view, with a load
  and a store of the shared indices, at every use. Nothing changes in the API or in
  behaviour.
