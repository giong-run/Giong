### Fixed

- **giong-cli**: the terminal of `giong dev`, and `giong dev logs --follow`, cut a backtrace to the
  frames of the project's own code, as `giong dev logs` does. A panic in a handler printed 83
  frames after its message, which was then no longer on the screen. `giong dev logs` showed most of
  them too when a request was logged between two frames. `.giong/dev.log` has them all.
- **giong-cli**: on Windows a panic of a service that `giong dev` runs has its backtrace. It said
  `stack backtrace:` and not one frame: `giong dev` runs a copy of the program there, so that cargo
  can write the next one, and the symbols, which Windows looks for beside the program, had stayed
  behind.
- **giong-cli**: `giong dev --background` says that it builds, and a build that compiles
  dependencies says after 4 s and then every 10 s how many crates are done. The first start of a
  new project said nothing for a minute.
- **giong-cli**: a service that stops as it starts is reported with what it said last, such as
  `API_KEY is not set`, and with the variable to set or correct in `.env`. It was "the service
  stopped with status 1" and the advice to fix the code.
- **giong-cli**: a migration that fails when the service starts has the file, by its path from the
  root of the workspace, and with SQLite the line (in projects made from now on), and one fix. The
  message had the rest of the file in it.
- **giong-cli**: a `Cargo.toml` that cargo cannot read is reported with its line, and a failure of
  cargo starts at its error, not at what cargo did before it.
- **giong-cli**: `giong dev status` names a worker that a handler holds (`GIONG-E5055`, as a
  warning), and `giong routes` and `giong openapi` fail with the same code when every worker is
  held. `giong dev status` said that all was well, and `giong routes` that the service had no
  routes.
- **giong-cli**: the fix for a `LISTEN` that is no address is one to copy, with the port that was
  written. It spoke of `localhost` whatever was wrong.
- **giong-cli**: a new gRPC project reports a mistake in its `.proto` as one line with the place,
  not as a panic of `build.rs`. The README of a new project no longer says that its tests read
  `.env` when they do not.
- **giong-cli**: the advice for blocking code names `giong::spawn_blocking` and
  `giong::spawn_compute`, in `giong check`, `giong top`, the error pages and the `AGENTS.md` of a
  new project. It said a thread of its own.
- **giong-cli**: the comment that `giong db new` writes says how the file is applied in this
  project. It spoke of PostgreSQL in a project with SQLite.
- **giong-cli**: the tests of a new worker project on MySQL no longer fail now and then. They
  counted on the order of two jobs, and on the first claim finding the only one. A claim that finds
  its queue empty locks the first job of the next queue for an instant, and a claim there passes
  over a locked job. The test with four claimers now fails when a job runs twice, on PostgreSQL too.
