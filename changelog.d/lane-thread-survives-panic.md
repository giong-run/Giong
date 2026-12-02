### Fixed

- **giong**: a panic after a `spawn_blocking` or `spawn_compute` closure returned (its value
  dropped on the lane thread because the handle was gone, a panic payload whose destructor
  panics, a waker that panics) no longer kills the lane thread. The pool kept counting a dead
  thread as busy, so once as many had died as the lane's thread limit, every later closure
  waited forever. Lane threads now run each job under `catch_unwind`
  ([#653](https://github.com/giong-run/Giong/issues/653)).
