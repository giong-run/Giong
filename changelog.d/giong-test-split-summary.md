### Fixed

- **giong-cli**: `giong test` counts a test binary's results even when a process a test left
  running writes a line in the middle of libtest's summary line ("test result: ", then the
  other line, then "ok. 2 passed; ..."). It reported 0 passed for that binary
  ([#662](https://github.com/giong-run/Giong/issues/662)).
