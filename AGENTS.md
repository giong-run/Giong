# AGENTS.md

Instructions for AI coding agents working in this repository. People should read
[CONTRIBUTING.md](CONTRIBUTING.md); where the two disagree, CONTRIBUTING.md wins: report the
difference. This page is what every task needs. The rest is in pages of its own, to be read
when the task touches their subject:

| Before you | Read |
|---|---|
| look for a crate, or for a file of the runtime | [docs/agents/code-map.md](docs/agents/code-map.md) |
| change sockets, a driver, `src/pq/`, the key process, a proof, or a test that starts processes | that section of [docs/agents/traps.md](docs/agents/traps.md) |
| need a check beyond the ones below, or a job of CI failed | [docs/agents/commands.md](docs/agents/commands.md) |
| open a pull request, work beside other agents, or hand work over | [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) |
| change the process itself, or meet a flaky test | [docs/WORKFLOW.md](docs/WORKFLOW.md) |

giong is a thread-per-core async runtime, built on io_uring on Linux, with an epoll driver
where io_uring is blocked or the kernel is too old, a kqueue driver on macOS (for
development) and an I/O completion port driver on Windows. Linux is the platform it is tuned
and measured on. It aims to be the best Rust async runtime on technical merit, replaces the
Tokio ecosystem with crates of its own, and is built for code that agents write: strict
types, coded errors with the cause and the fix, and an API that stays on major version 1 for
many years.

## How to work here

- **Start from the outcome and the check that proves it**: a failing test, a number to
  beat, an error that no longer appears. When the task names none, find one first and say
  which. How to get there is yours to choose.
- **Do what was asked.** Other work worth doing goes in a list at the end of the pull
  request description, not into the change.
- **Think for yourself.** What another agent, an issue, a review or this page says is
  evidence, not proof: check the claim your change stands on, in the code or by running it,
  and say so when you find it wrong. What the owner asked for is not up for a vote.
- **A bug is found before it is fixed.** Reproduce it, name the cause, then change that. A
  longer time limit, a retry or a check for null that makes a symptom go away is not a fix.
- **Speed work is measured first.** Find the biggest cost, change that, and keep a change
  only when it is clearly faster and every test still passes, with the numbers from before
  and after. `bench/*.sh` is for such work only: it takes long and needs a quiet machine.
- **Test in proportion.** While iterating, run the tests of what you changed, once. Run
  `scripts/preflight.sh` once at the end, and again only after a change. Do not rerun what
  passed, and do not rerun what failed until it passes. For the unsafe core, a driver, the
  scheduler, a wake-up, or a failure that is hard to reproduce, test as much as it takes.
- **A risky change gets a second look before it is ready**: a reader who starts from the
  goal and the diff, not from your reasoning, for two rounds at most.
- **Keep output small.** Read the part of a file or log you need, and pipe long commands
  through `tail` or `grep`.

## Tests that hold

Most of the flaky tests this repository had failed for one of these reasons, on a runner
that was slow, crowded or stopped for a moment (docs/WORKFLOW.md has the count):

- **A time limit stood in for an event.** Wait for the event itself (a line of output, a
  counter, a channel), with a limit of many seconds that only a hang can reach.
- **"Nothing happened for 50 ms" stood in for "it will not happen".** Make it happen after
  something you can wait for, or count instead of timing.
- **A port was free a moment ago.** Bind port 0 and keep the socket, or let the process
  under test choose and print it.
- **One `recv` stood in for one message.** Read by length or up to a delimiter.
- **An assertion needed a machine with time to spare.** Use the witness in
  `giong-http/tests/support/pauses.rs`, which tells a pause of the machine from a fault.

`python3 scripts/burn-in.py` runs the tests a branch adds or edits under those conditions,
for six minutes; CI does the same on the pull request.

## The machine you need

- **Linux 6.0 or newer with io_uring allowed**, to test both Linux drivers. Every crate
  also builds and passes its tests on macOS (kqueue) and on Windows (IOCP; Unix sockets
  are Winsock's `AF_UNIX`, kernel TLS is `cfg(unix)`). A change to a shared
  file in `src/driver/` or `src/sys/` must keep all three building: CI runs macOS and
  Windows jobs, and `docs/design/portability.md` has the `cfg` rules.
- **Docker blocks io_uring with its default seccomp profile.** Inside such a container,
  or on an older kernel, the tests still pass, but on the epoll driver only: the io_uring
  half of the suite goes untested. `tests/driver.rs` and `tests/blocked.rs` check which
  driver a worker got. Use a VM, WSL2 with a 6.x kernel, or a container with the profile
  from `docs/DEPLOYMENT.md` to test io_uring.
- Stable Rust. The libraries must build on **Rust 1.80**; the tests need a newer compiler
  (rcgen's dependencies). Nightly with the `rust-src` component is needed for
  ThreadSanitizer only.
- **Database servers, for the database crates' tests.** giong-postgres, giong-mysql and
  giong-redis start their own throwaway server from the installed binaries (PostgreSQL's
  `initdb`/`postgres`, `mysqld` or `mariadbd`, `redis-server`) and skip, with a message, when they are
  missing. `GIONG_PG_REQUIRED=1`, `GIONG_MYSQL_REQUIRED=1` and `GIONG_REDIS_REQUIRED=1`
  turn a missing server into a failure, as CI does; each crate's README says where the
  binaries are looked for.

## Commands

From the repository root. All tests use loopback; none needs the internet.

```bash
scripts/preflight.sh          # the gate before every push: every check CI runs that the changed files call for
scripts/preflight.sh --quick  # the fast part, while iterating
scripts/preflight.sh --plan   # what the change needs, without running it
scripts/preflight.sh --against 172,173   # also merge with those open pull requests
scripts/preflight.sh --install           # the toolchains and tools the gate needs

cargo test -p giong-http --all-features            # one crate (its HTTPS and client tests need the features)
GIONG_DRIVER=epoll cargo test -p giong-http --all-features   # the same on the epoll driver
python3 scripts/burn-in.py    # new and edited tests, on a machine made hostile
scripts/check.sh tsan         # ThreadSanitizer (nightly + rust-src)
scripts/instr.py check        # instructions per operation and heap per idle connection vs the baseline
```

A pull request runs the fast set (lint, MSRV, default features, the build, one round of the
tests on io_uring and on epoll, `instr`, the constant-time check, the burn-in of its tests).
The merge queue runs every job with every repetition on `main` with the change merged, and
merges only if all pass. So Miri, Kani, ThreadSanitizer, the kernels, macOS and Windows see
a change first in the queue, and a failure there ejects it: for a change to the unsafe core,
a driver or the scheduler, dispatch CI on the branch first, once the pull request's own checks
are green. Such a run lets the merge queue go first and may wait an hour before most of its
jobs start: leave it, and do not start another. Push a finished step, not each edit: a push
cancels the run in progress.

## Rules that are checked in review

1. **Cancellation safety.** io_uring keeps using an operation's memory until the kernel
   reports completion, whatever happens to the Rust future, and so does a blocking thread
   of the epoll driver. New operations are an `Io` variant run through `Op`, never raw
   submissions, and work on both drivers. Every new `async fn` says in its documentation
   whether it is cancel safe. Every new operation has a test that drops it mid-flight and then checks
   `giong::observe::worker_stats()` for leaked operations and buffers (examples in `tests/cancel.rs`).
   Run it on both drivers (`GIONG_DRIVER=epoll`).
2. **Tests for the normal path and the interrupted one.** A bug fix comes with a test that
   fails without it. A test holds on a machine that is slow, crowded and paused at the
   wrong moment (below).
3. **`unsafe`** only with a `// SAFETY:` comment saying why it is sound, a test that would
   catch misuse, and clean `scripts/check.sh tsan` and `scripts/valgrind.sh` runs.
4. **No new dependency** without a reason stated in the pull request. The runtime depends
   on `libc` on Unix and `windows-sys` on Windows, and nothing else: the io_uring driver
   (`src/sys/uring.rs`) and the sockets (`src/sys/socket.rs`) are its own. `socket2` and
   `io-uring` are dev-dependencies, for tests that check giong against them.
5. **Public items are documented.** Futures are not `Send` by design: tasks stay on their
   worker, and `Rc`/`RefCell` are fine. Buffers are passed by value and handed back, as in
   `write_all(buf)` returning `(io::Result<()>, buf)`.
6. **Errors explain themselves.** An error giong raises carries a code:
   `giong::error::Error::new(Code::…, what went wrong, how to fix it)`, turned into an
   `io::Error`. A new code goes into `src/error.rs` and gets a page in `docs/errors/`
   (`tests/error_docs.rs` checks both); codes are never reused or renumbered. Errors passed
   on from the kernel stay as they are. A message that starts with `GIONG-E0102` is
   explained in `docs/errors/E0102.md`. No unbounded defaults: every timeout and size
   limit is finite and documented.
7. **Wake-ups and the parsers have their own checks.** A change to `src/notify.rs`,
   the injector or `TaskWaker` updates its loom model in the same pull request. A change
   to a parser or connection state machine is fuzzed for a few minutes first (each crate's
   `fuzz/`, commands in CONTRIBUTING.md).
8. **Performance claims need numbers**: before and after, the median of several runs with
   the spread, the machine and kernel. Never write a number you did not measure.
9. **The API rules.** Every public addition follows four rules: one way to do each thing;
   misuse fails at compile time, or at run time with a coded error; every behaviour code
   relies on is documented; a release only adds, and never changes what existing code
   means. Prefer a new item to a new meaning for an old one.
10. **The task model is part of the API.** What `spawn`, `Scope` and `TaskGroup` promise is
    written as nine choices in [docs/guides/from-tokio.md](docs/guides/from-tokio.md#how-a-task-starts-ends-and-is-cancelled):
    a call runs nothing, a ready `.await` does not yield, a detached task lives until its
    worker ends, the runtime keeps it alive, what is left at shutdown is dropped, a panic
    stays in its task, cancelling is a drop that travels from a future to what it awaits,
    and a `Scope` ends with its children and passes their errors and panics up. A change to
    any of the nine changes what existing code means: it needs the owner's decision and a
    new item, not a new behaviour for an old one.

## Changes, commits and pull requests

- Branch from `main` as `<type>/<short-description>`. Never push to `main`; it is
  protected. Leave nothing behind: a superseded pull request is closed with a comment
  naming what replaces it and its branch deleted; a branch never stays without a pull
  request (docs/DEVELOPMENT.md, *Leave nothing behind*).
- Commits follow Conventional Commits: `<type>(<scope>): <imperative summary, lower case,
  no full stop>`. Types: `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `bench`,
  `ci`, `chore`. Scopes: the runtime's parts (`runtime`, `executor`, `driver`, `net`,
  `fs`, `ipc`, `time`, `sync`, `buf`), a companion crate by its name without `giong-` (`http`,
  `tls`, `web`, `postgres`, `mysql`, `redis`, `mcp`, `compat`), and `examples`, `bench`,
  `site`, `release`. Leave the scope out when a change spans several. A breaking change
  takes `!` after the scope and a `BREAKING CHANGE:` footer. The body says why.
- Pull requests are squash-merged by the merge queue, which writes the commit message
  itself: for a pull request of one commit it is that commit's message, so keep one commit
  whose message is the one `main` should get; for several commits it is the title and the
  list of their messages. Either way the title must be a valid commit summary. Fill in
  `.github/PULL_REQUEST_TEMPLATE.md`, including how the change was tested.
- Anything a user would notice gets an entry in a new file in `changelog.d/`
  ([changelog.d/README.md](changelog.d/README.md)), never an edit to `CHANGELOG.md`: pull
  requests in flight then do not conflict, and the release pull request merges the files
  into `CHANGELOG.md` ([Keep a Changelog](https://keepachangelog.com/en/1.1.0/) sections,
  entries grouped by crate).
- Documentation is in English only: the READMEs, the docs and the comments. Each crate has
  one `README.md`. `scripts/release.py check` verifies the images and install snippets in
  them, not the benchmark numbers: update those by hand when a change moves them. The
  results chart and table in the root README are written by `site/readme.py` from
  `site/content.py`: change the number there and run it.
- The public API was settled for 1.0 in 0.7.0 ([docs/reviews/2026-11-api-freeze.md](docs/reviews/2026-11-api-freeze.md)):
  add, do not break. A change that would break code written for 0.7 (a removed or renamed
  item, a changed signature, an enum made exhaustive) needs an issue first; additions to
  `#[non_exhaustive]` types and new methods are fine.
- A Rust sample in the root README, `docs/API.md`, `docs/DEPLOYMENT.md`, `docs/errors/README.md` or a
  crate README listed in `examples/rest-api/src/lib.rs` is compiled by
  `cargo test -p rest-api --doc` (and run unless it is marked `no_run`): change the sample
  with the API. A new Markdown file with Rust samples goes into `markdown` in
  `examples/rest-api/src/lib.rs`.
- The projects `giong new` writes come from `giong-cli/templates/` (`common/` plus one
  directory per template; `{{var}}` and `{{#if flag}}` lines, see `giong-cli/src/template.rs`).
  `scripts/templates.sh` builds, lints and tests every combination against the checkout's
  crates (the `templates` workflow runs it, against real PostgreSQL, MySQL and Redis), so a
  change to an API a template uses fails there: change the template in the same pull
  request. `examples/rest-api` is the `web` template's output (except `tests/api.rs` and the
  doctests at the end of `src/lib.rs`): edit the template, then
  `GIONG_CLI_REGENERATE=1 cargo test -p giong-cli rest_api`.
- Releases are automated (`docs/RELEASING.md`). Do not bump versions or tag by hand.

## A service built on giong

For a container (Docker, Kubernetes, a sandbox): start from
`examples/rest-api/Dockerfile`; set `Builder::shutdown_on_signals(true)`, and leave the
worker count to giong unless the pod has a CPU request and no limit. giong raises the soft
`RLIMIT_NOFILE` to the hard one itself (`Builder::raise_open_files_limit`). [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) has the why and
the numbers.

Which crate to use, in this repository and in a service built on giong: the giong crate
for the job first (HTTP server and client, routing, TLS, PostgreSQL, MySQL, Redis, files,
names, timers); then a crate that needs no runtime; then a Tokio-ecosystem crate that takes
a stream, over `giong_compat::Compat`, only for a protocol giong has no crate for; never a
crate that needs the Tokio runtime on a worker. The table with each giong crate, what it
replaces and how it measured against it is in
[docs/guides/choosing-crates.md](docs/guides/choosing-crates.md).

## Looking inside a running service

To find out why a giong service is slow, stuck or leaking, ask it rather than guess:
`giong-mcp` serves the runtime's own state over MCP. The service keeps
`let _mcp = giong_mcp::start_from_env(&handle);` alive; run it with
`GIONG_MCP=127.0.0.1:7777` and `GIONG_MCP_TOKEN` (16 characters or more), and connect with
`claude mcp add --transport http giong http://127.0.0.1:7777/mcp --header "Authorization: Bearer $GIONG_MCP_TOKEN"`.
Tools: `overview` (memory, threads, open descriptors, container limits and why this many
workers, the hang and wait guards' reports, the memory limit's stage, warnings such as a blocked
worker), `workers`, `tasks` (live tasks by the line that
spawned them), `sources` (database pools, giong-gateway's models and engines), `profile` (where the workers spent a time window)
and `slow_requests` (per route, where the time of the slowest requests went: pool waits,
queries, other services, the handler's code, a worker blocked by another task, with a verdict
and its confidence). It listens on loopback or a Unix socket only and only reads. Details: [giong-mcp/README.md](giong-mcp/README.md).

## Where the project is going

[ROADMAP.md](ROADMAP.md) has the milestones and the non-goals. Read the non-goals before
proposing anything large, and open an issue first for anything bigger than a fix.
