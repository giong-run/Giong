### Fixed

- **giong-cli**: `giong dev` no longer waits for all of `--ready-timeout` (30 s) on a build that
  hangs before it serves: a save that mends it is built after a second (after 2, 4, ... seconds
  when several in a row hang), and `giong dev stop` ends such a start, or any build, at once
  instead of after 30 or 5 seconds.
- **giong-cli**: `giong dev stop` during the first build of a project, or one of its dependencies,
  ends cargo and what it started too. They went on, and a build script that did not come to an end
  kept cargo's lock, so that the next `giong dev` waited without end.
- **giong-cli**: when the project comes to name a toolchain that is not installed while `giong dev`
  runs (`rust-toolchain.toml`, after a `git switch` for example), `giong dev` says that rustup
  installs it, and `giong dev stop` and the key `q` end that too. A save does not: it left a part of
  the toolchain, with which nothing builds. An error about such a part now says what to run, and an
  install that failed (no network) is no longer told as a mistake in the code.
- **giong-cli**: what `giong dev --background` builds no longer waits for good for a password that
  git asks for where nobody can answer: git says that it cannot ask, and the build fails with that
  and what to do. What `--warm` builds ahead waited too, with cargo's locks, and ends there now.
- **giong-cli**: what git and ssh say of a fetch that fails (`Authentication failed`,
  `Repository not found`) is shown, before git asks again and with the error of cargo. For want of a
  password or a key `giong dev` says what to do about that, where it said to fix the code.
- **giong-cli**: a build that fails names its error where cargo first showed the mistake in a
  `Cargo.toml` of a git dependency that nobody needs, one of a test for example. Cargo goes on
  without that one, and `giong dev`, `giong fix` and others named it as the cause.
- **giong-cli**: `giong test` names the compile error when cargo is told to write in colour
  (`CARGO_TERM_COLOR=always`, as CI sets it). It said `cargo test failed without a test failing`.
- **giong-cli**: a build that has to ask for something while the shell has `giong dev` in the
  background (`bg`, `&`) waits for `fg`. The kernel stopped all of `giong dev` for it, and with it
  the service. A save that takes the question out of a build script needs no answer any more.
- **giong-cli**: `giong dev` and `giong cache fill` no longer raise every dependency to its newest
  version in a project whose lock cargo keeps elsewhere (`resolver.lockfile-path`): they found no
  `Cargo.lock` at the root, and had cargo write one.
- **giong-cli**: a mistake in a macro that makes tens of thousands of compiler errors no longer
  keeps `giong check` and `giong dev` busy: 150,000 errors were read in 39 s and are in 2.3.
- **giong-cli**: `giong dev` started right after Ctrl-C was at times refused its port
  (GIONG-E5014): the kernel lets go of an io_uring socket some milliseconds after its process
  is gone. It waits for that now.
- **giong-cli**: after `giong dev stop`, a program that the service had started before it bound
  its address (a CSS or bundler watcher) no longer keeps the port open on Linux.
- **giong-cli**: a line of many megabytes in the service's output goes to `.giong/dev.log` only.
  The runner kept up to 400 such lines in memory, and `.giong/dev.json` got all of one when
  the service then ended.
