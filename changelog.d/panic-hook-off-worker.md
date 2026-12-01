### Added

- **giong**: `giong::observe::install_panic_hook`, off unless called: a panic on a worker
  writes its first lines at once and leaves symbolizing its backtrace (with `RUST_BACKTRACE`
  set) to a thread of its own, so the worker's other tasks are not held up. With the standard
  hook, the first panicking giong-http handler held up every request on its worker for
  72-90 ms (102-135 ms with debug info), and each later one for about 2 ms with debug info;
  with this hook the `500` comes back in 0.2-0.4 ms and the other requests stay within the
  no-panic noise. Panics off the workers still go to the hook installed before. Benchmark
  and raw data: `bench/panic-hook.sh`, `bench/results/panic-hook/`
  ([#262](https://github.com/giong-run/Giong/issues/262)).
