### Added

- **giong-cli**: a sandbox around what a build runs, on Linux (5.19 or newer, x86-64 and arm64;
  no root, no container). Build scripts and procedural macros of your dependencies get no
  network, see neither your home directory nor the `.env` files of your project nor variables that
  look like secrets, and write only their own output. A crate that asks for such a
  thing fails the build with `GIONG-E5089`, which names it and what it asked for: on 2026-08-20 a
  dependency of arrayref 0.3.10 fetched a program at build time, ran it and read the browser's
  saved logins.
  `--sandbox` and `--no-sandbox` switch it on and off for one run of `giong check`, `test`, `dev`,
  `fix`, `bench` or `image`, `GIONG_BUILD_SANDBOX=1` or `0` for a machine, and
  `build-sandbox = true` under `[package.metadata.giong]` (in a workspace,
  `[workspace.metadata.giong]`) in `Cargo.toml` for a project, in this order. It is off for
  projects that exist; `giong new` writes the line switched on where the sandbox works (in a member
  of a workspace as a comment, since the line of its root decides). Where it does not, the build
  fails with `GIONG-E5052`, except that on macOS and Windows, which have no sandbox yet, a
  project's line is only noted. It protects from what happens while a project is
  built and from nothing after: the finished program and the tests run as before, and so do
  builds that giong does not start (`cargo build`, an editor). Not in it: `giong dev --warm`,
  cross builds with zig, `sccache`, and the `cargo install` by which `giong upgrade` updates a
  command that came from there; and `giong fix` then shows compiler suggestions without
  applying them when macros of others are in the build. `giong dev` asks cargo about the project
  before each build in it (45 ms with 66 packages, 105 ms with 221) and starts what was built once
  cargo has exited, not at cargo's last message. `giong doctor` says whether it works on your
  machine, and `giong dev --background` is `GIONG-E5022` where one runs that builds another way
  ([design and tests](https://github.com/giong-run/Giong/blob/main/docs/design/build-sandbox.md)).

### Changed

- **giong-cli**: when a `Cargo.toml` cannot be read, the error (`GIONG-E5002`) also says where the
  mistake is (`Cargo.toml:4:2`), and has no colour codes of cargo's in it.

### Fixed

- **giong-cli**: `giong dev` passes variables on whose names a shell cannot use, such as
  `CC_x86_64-unknown-linux-gnu`. The first build had them and no build after a save did.
- **giong-cli**: `giong test` fails and says how many tests failed also where their names were not
  printed: it exited with 0 after `giong test -- -q -- --nocapture`. And what a test prints no longer
  counts as a failure or as a compile error where cargo says that all passed: `giong test -- --
  --show-output` failed for every test that printed anything.
- **giong-cli**: `giong test` names the compiler's error also with `CARGO_TERM_COLOR=always`, as CI
  often sets it. It said "cargo test failed without a test failing".
