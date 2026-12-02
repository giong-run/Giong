### Fixed

- **giong**: a child process started with `process::Command` no longer runs on the one CPU
  of the pinned worker that started it. A Linux child inherits the CPUs of the thread that
  starts it, so every program a service ran took turns with that worker on its CPU, and
  saw one CPU (`nproc` said 1) when it sized its own threads: a child shell running four
  CPU-bound loops took 1.94-2.08 s with workers pinned (the default) against 0.53-0.56 s
  without pinning. The child now starts on every CPU the process could use before the
  workers were pinned, and the worker goes back to its own CPU right after: three system
  calls next to the spawn's own, none when no worker was ever pinned
  ([#652](https://github.com/giong-run/Giong/issues/652)).
