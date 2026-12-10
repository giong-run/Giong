### Fixed

- **giong-cli**: a failing test's `GIONG-E5083` finding has the `file`, `line` and `column`
  where it panicked (`panicked at tests/service.rs:81:9`), and its fix runs the test again
  through `giong test --quick -- <name> -- --nocapture`, which reads `.env`, instead of bare
  `cargo test`. The second run (epoll) streams only its progress and results, so the output of
  each failure is no longer printed twice before the summary.
