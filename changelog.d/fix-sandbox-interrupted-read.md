### Fixed

- **giong**: in a sandbox (`Builder::sandbox`, `GIONG_SANDBOX`), a blocking socket read with
  a timeout inside `spawn_blocking` no longer fails once with `Interrupted`. Every thread of
  the runtime opened and closed a small io_uring ring to ask what the kernel supports, and
  the kernel interrupted the thread when it freed the ring. The thread now asks without one
  ([#1157](https://github.com/giong-run/Giong/issues/1157)).
