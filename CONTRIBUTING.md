# Contributing to giong

Thanks for taking an interest. This file explains how to build and test giong, what a
change has to satisfy before it is merged, and how to write commits.

## Your first contribution

New here? Welcome. A good way in:

1. Pick an issue labelled
   [`good first issue`](https://github.com/giong-run/Giong/labels/good%20first%20issue)
   or [`help wanted`](https://github.com/giong-run/Giong/labels/help%20wanted), or fix a
   bug you found yourself.
2. Comment on the issue to say you are working on it, so nobody duplicates the work. A
   maintainer will assign it to you. If you stop, say so; that is fine.
3. Set up as described below, reproduce the problem with a test, then fix it.
4. Open a pull request early, as a draft if it is not finished. Questions in a draft are
   welcome and are the fastest way to get help.

Pull requests from forks are the normal route. CI on a first-time contributor's pull request
starts once a maintainer approves the run, so do not worry if the checks wait at first.

Labels you will see: `bug`, `enhancement`, `documentation`, `good first issue`,
`help wanted`, `confirmed` (a maintainer reproduced it) and the `area: …` labels, which
name the part of the code involved (`driver`, `fs`, `net`, `http`, `tls`).

## Before you start

- For anything larger than a small fix, **[open an issue](https://github.com/giong-run/Giong/issues) first** and describe
  what you want to change. It avoids duplicated work and patches that do not fit the design.
- Check [ROADMAP.md](ROADMAP.md), including its non-goals.
- Bugs: include the kernel version (`uname -r`), the Rust version, and the smallest
  program that shows the problem.

## Setting up

You need **Linux with kernel 6.0 or newer** and a stable Rust toolchain to test the Linux
drivers. Every crate also builds and passes its tests on macOS and on Windows, but changes
are measured and gated on Linux: on a Mac or a Windows machine use WSL2 with a 6.x kernel,
a virtual machine, or a container with the seccomp profile from
[docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) as well. In a container with
Docker's default profile, which blocks io_uring, or on an older kernel, giong runs on its
epoll driver, so the tests pass but the io_uring driver goes untested.

```bash
cargo build --workspace --all-features
cargo test --workspace --all-features
cargo run --release --example http
```

The repository is a Cargo workspace of eight crates: `giong` (the runtime, at the root),
`giong-http`, `giong-tls`, `giong-postgres`, `giong-mysql`, `giong-redis`, `giong-web` and
`giong-mcp`.
The servers under `bench/` are separate workspaces.

## Checks every change must pass

Continuous integration runs these, and so should you:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps
scripts/check.sh test        # the whole suite in release mode, five times over
scripts/check.sh fallback    # the same on the io_uring setups of kernels older than 6.1,
                             # then on the epoll driver
```

If you touched `unsafe` code, buffer handling, the driver or anything that crosses
threads, also run:

```bash
scripts/check.sh tsan        # ThreadSanitizer; needs nightly with the rust-src component
scripts/check.sh asan        # AddressSanitizer and LeakSanitizer; the same toolchain
scripts/check.sh loom        # loom models of the cross-thread wake-ups (src/notify.rs) and of the oneshot channel
scripts/check.sh soak        # 5 minutes of churn, plain and then over TLS, then checks for leaks (SOAK_SECS=…)
scripts/check.sh seccomp     # io_uring blocked as Docker blocks it: giong must pick epoll
scripts/kernels.sh           # the suite on real 5.15, 6.0 and 6.1 kernels in QEMU; needs
                             # qemu-system-x86, busybox-static, cpio (slow without KVM)
scripts/valgrind.sh          # needs valgrind; takes a few minutes
```

A change to code that reads bytes from the network (a parser, a decoder, a connection
state machine) should be fuzzed for a few minutes (needs nightly and
`cargo install cargo-fuzz`). Each crate that has such code has a `fuzz/` directory:

```bash
cd giong-http
cargo +nightly fuzz run head           # the server's request-head parser
cargo +nightly fuzz run chunked        # the chunked body decoder
cargo +nightly fuzz run connection     # a whole connection, over an in-memory transport
cargo +nightly fuzz run response_head  # the client's response-head parser
cargo +nightly fuzz run url            # URLs and redirect locations
cargo +nightly fuzz run inflate        # gzip and deflate bodies
cargo +nightly fuzz run hpack          # HTTP/2 header compression
cargo +nightly fuzz run h2             # a whole HTTP/2 connection, the server's side
cargo +nightly fuzz run h2_client      # the client's side of HTTP/2
cargo +nightly fuzz run response_body  # the client's response body framing
cargo +nightly fuzz run h3             # HTTP/3 frames and QPACK field sections
cargo +nightly fuzz run h3_server      # a whole HTTP/3 connection, over QUIC on loopback
cargo +nightly fuzz run h3_client      # the HTTP/3 client against a hostile server, over QUIC on loopback
cd ../giong-postgres && cargo +nightly fuzz run messages   # also: scram, session, url
cd ../giong-mysql && cargo +nightly fuzz run rows          # also: payload, framing, session, url
cd ../giong-redis && cargo +nightly fuzz run replies       # also: connection, url
cd ../giong-web && cargo +nightly fuzz run request         # also: routes
cd ../giong-tls && cargo +nightly fuzz run ktls_records    # record framing and handshake messages around kernel TLS; also: records, key_shares, mlkem_reference
cd ../giong-mcp && cargo +nightly fuzz run request         # the MCP server's checks and dispatch
cd .. && cargo +nightly fuzz run dns_response              # also: resolv_conf (the core crate's resolver), grant_rules
```

Starting inputs are in each `fuzz/seeds/`; what the targets check is in each crate's
`src/fuzzing.rs` (in `giong-http`, `src/invariants.rs`, `src/client/mod.rs`,
`src/client/h2.rs` and `fuzz/fuzz_targets/connection.rs`; in `giong-tls`, the end of `src/ktls.rs`). The randomised tests (`src/fuzz_tests.rs`) run the
same checks on every `cargo test`. CI fuzzes every night and on pull requests that touch
these crates. If a target finds a crash, add the input as a regression test.

A change to how a worker is woken from another thread (`src/notify.rs`, the injector,
`TaskWaker`) needs its loom model updated in the same pull request.

## Rules for the code

### Tests

- A bug fix comes with a test that fails without the fix.
- A new feature comes with tests for its normal path **and** for what happens when it is
  interrupted (see cancellation below).
- Tests must not depend on tight timing. Use generous upper bounds; CI machines are slow.

### `unsafe`

giong talks to the kernel, so some `unsafe` is unavoidable. Keep it small and justified.

- Every `unsafe` block has a `// SAFETY:` comment stating why it is sound.
- Prefer a safe design over a faster unsafe one unless a benchmark shows the difference
  matters.
- New `unsafe` code needs a test that would catch its misuse, and a clean valgrind run.

### Cancellation safety

This is the rule that is easiest to break. io_uring keeps using the memory an operation
points at until the kernel reports completion, whatever happens to the Rust future. On the
epoll driver, a file operation running on a blocking thread does the same.

- Any new operation must keep its buffers alive until its final completion arrives, even
  if its future is dropped first. Use `Op`, which already does this, rather than
  submitting entries by hand.
- State in the documentation of every new `async fn` whether it is cancel safe, meaning
  whether dropping it can lose data.
- Add a test that drops the operation while it is in flight and then checks
  `giong::observe::worker_stats()` for leaked operations and buffers. `tests/cancel.rs` has examples.

### Performance claims

- A change described as faster needs numbers: before and after, from `bench/run.sh` or a
  benchmark you add, with the machine and kernel stated.
- Report the median of several runs and the spread, not the best run.
- Say what you did not measure.

### Dependencies and API

- New dependencies need a reason. The runtime depends on three crates; `giong-tls` adds
  `rustls`, and `giong-http`'s server adds nothing (its `client` feature adds
  `miniz_oxide` for gzip, and `tls` or `client` giong-tls).
- Public items need documentation. The API was settled for 1.0 in 0.7.0
  ([docs/reviews/2026-11-api-freeze.md](docs/reviews/2026-11-api-freeze.md)): add rather
  than break. giong means to stay on major version 1 for many years, so every addition
  follows four rules: one way to do each thing; misuse fails at compile time, or at run
  time with a coded error; every behaviour code relies on is documented; a release only
  adds, and never changes what existing code means. A breaking change needs an issue first and an entry in the changelog that
  says how to migrate.
- The Rust samples in the root README, `docs/API.md`, `docs/DEPLOYMENT.md`, `docs/errors/README.md` and
  the crate READMEs listed in `examples/rest-api/src/lib.rs` are compiled by
  `cargo test -p rest-api --doc`, and run unless marked `no_run`; a change to the API changes
  them in the same pull request.

## Commits

Commits follow [Conventional Commits](https://www.conventionalcommits.org/):

```
<type>(<scope>): <summary in the imperative, lower case, no full stop>

<why the change is needed and what it does, wrapped at 72 columns>

<footers, e.g. "Fixes #12" or "BREAKING CHANGE: ...">
```

**Types:** `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `bench`, `ci`, `chore`.

**Scopes:** the runtime's parts (`runtime`, `executor`, `driver`, `net`, `fs`, `time`,
`sync`, `buf`), a companion crate by its name without `giong-` (`http`, `tls`, `web`,
`postgres`, `mysql`, `redis`, `mcp`, `compat`), and `examples`, `bench`, `site`,
`release`. Leave the scope out when a change spans several.

Examples:

```
fix(driver): cancel a paused multishot receive when its stream is dropped
feat(net): add UdpSocket
perf(time): skip the timer wheel when no timer is armed
docs: explain how to run under WSL2
```

- One logical change per commit. Formatting-only changes go in their own commit.
- A breaking change is marked with `!` after the type or scope (`feat(net)!: ...`) and a
  `BREAKING CHANGE:` footer.
- The body explains *why*. The diff already shows *what*.

## Pull requests

1. Branch from `main`. Name the branch `<type>/<short-description>`, for example
   `fix/recv-pause-on-drop`.
2. Keep the pull request focused; several small ones are reviewed faster than one large one.
3. For anything a user would notice, add a changelog entry as a new file in
   [changelog.d/](changelog.d/README.md) rather than editing `CHANGELOG.md`, so that pull
   requests in flight do not conflict. `scripts/preflight.sh` runs the checks your change
   needs before you push.
4. Fill in the pull request template. Say how you tested the change.
5. All checks must be green. A draft runs a short set of checks; marking it ready for
   review runs every check once. A maintainer reviews the pull request and adds it to the
   merge queue, which runs every check, with every repetition, on `main` with the pull
   request merged, and merges it when they pass. Pull requests are squash-merged, so the pull request
   title must itself be a valid commit summary; the queue takes the commit message of a
   pull request with one commit from that commit.

## Releases

Releases are automated; maintainers start one from the **Prepare release** workflow and
merge the pull request it opens. Every crate in the workspace shares one version and is
published together, to crates.io and as a GitHub Release whose notes come from
`CHANGELOG.md` and thank everyone who contributed. The whole process, including adding a
new crate, is in [docs/RELEASING.md](docs/RELEASING.md).

What that asks of a contributor is in the list above: a changelog entry in `changelog.d/`
and a pull request title in the commit convention, since both feed the release notes.

Contributors are credited by their GitHub handle: the changelog entry for the change ends
with `thanks to [@name](https://github.com/name)`, which puts the name in the release's
thank-you line, and the README lists everyone under *Contributing*. When a maintainer
finishes a contribution in a pull request of their own, the original commits keep their
author and the squash commit names them with a `Co-authored-by:` trailer.

## Security

Please do not open a public issue for a vulnerability such as a memory-safety bug that
can be triggered remotely. Report it privately at
<https://github.com/giong-run/Giong/security/advisories/new> so it can be fixed before it is disclosed.
[SECURITY.md](SECURITY.md) says what to put in the report, which versions get fixes, and the
threat model: what giong defends against and what is not a vulnerability.

## Conduct

Everyone taking part is expected to follow the [code of conduct](CODE_OF_CONDUCT.md). In
short: be respectful, assume good faith, and criticise code, not people. Report problems to
conduct@giong.run.

## Licensing of contributions

giong is dual-licensed under MIT and Apache-2.0. Unless you state otherwise, any
contribution you submit is licensed under the same terms, without additional conditions.
