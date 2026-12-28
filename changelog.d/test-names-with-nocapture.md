### Fixed

- **giong-cli**: `giong test` with `--nocapture` always names the test that failed and has its
  message. A panic is written to standard error and the list of the names to standard output; when
  the panic was read in the middle of the list, the name was missing from the findings, or the
  message from its test.
