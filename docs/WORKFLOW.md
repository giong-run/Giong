# The development workflow, versioned

How a change gets from a branch into `main` has a version number, like the code, so that
each change to the process is measured against the one before and kept only if it is
faster without lowering the bar. This page holds the current version, what changed from
the last one, and the numbers. [DEVELOPMENT.md](DEVELOPMENT.md) holds the day-to-day
rules that follow from it; [AGENTS.md](../AGENTS.md) the rules for the code.

**Current: Workflow v3.5** (2026-12-27): a queue run cut into parts that run side by side, new
tests tried under bad conditions before they can enter the queue, flaky tests kept as
issues, and short instructions for the agents that do the work. v3.1 stops the queue runs
that nothing can come of. v3.2 lets the queue have the runners first. v3.3 runs the same
tests on fewer of them, and v3.4 gives each test binary a network of its own there. v3.5
opens an issue when fuzzing fails on `main` or for a release.

**Numbering.** A small change to the current version (a setting, a tier, a rule) is a
minor version: v2.1, v2.2. A change to how work flows (what runs where, how pull requests
are formed or merged) is a major one: v3. Each version gets a section below with what
changed, why, and its numbers, measured with `scripts/workflow-metrics.py` over a real
window of merged pull requests, the raw data committed under `docs/workflow/data/`.

**What never changes between versions.** `main` is protected and changes only through a
pull request in the merge queue. Before anything with code in it lands, every job runs on
`main` with the change merged: lint, MSRV 1.80, the tests on io_uring and on epoll with
every repetition, ThreadSanitizer, Miri, Kani, the kernels, macOS and Windows. A version
may move a job between the pull request and the queue; it never removes one from the
queue. No merge on red, no test skipped or rerun to green (the one exception is below).

## Workflow v3

### What changed from v2.5, and why

Measured over the 91 pull requests merged from 2026-12-15 to 2026-12-22, release pull
requests left out ([data](workflow/data/v2.5/README.md)): v2 had grown slower as the
project grew.

| Per pull request | v2 | v2.5 |
|---|---|---|
| ready to merged, median | 62 min | **108 min (worse)** |
| ready to merged, p90 | 141 min | **262 min (worse)** |
| time in the merge queue, median | 39 min | 67 min |
| a passing queue run, median | 39 min | 63 min |
| a passing run on a pull request, median | 22 min | 41 min |
| ejections per 100 merges | 17 | 24 |

Two causes explain nearly all of it, and each part of v3 removes one.

**The queue run was one long chain.** Of the 100 passing queue runs measured, the median
spent 28 minutes in `build` (185 test binaries, each linked with fat LTO on one runner),
then 33 minutes in `test` and in each `fallback` job, whose five rounds ran one after the
other. Everything else had finished by minute 39. Runners were not short: jobs waited a
median of 0 minutes for one.

**Tests that hold only on a quiet machine.** 42% of the commits to `main` since
2026-12-14 (52 of 124, by their titles) were about a flaky test or the CI around it. The 46 tests listed as
flaky since v2 were a median of 7 days old when listed; by then they had ejected pull
requests that had nothing to do with them. A flaky test usually is flaky from its first
day: of 245 studied in open-source projects, 75% were when they were added, and running
new and directly edited tests more would have found 85%
([Lam et al., OOPSLA 2020](https://2020.splashcon.org/details/splash-2020-oopsla/78/A-Large-Scale-Longitudinal-Study-of-Flaky-Tests)).

| | v2.5 | v3 |
|---|---|---|
| Release build | one job | four, `build (1/4)` to `build (4/4)` (`scripts/build-shards.py`), and the jobs that need it unpack all four |
| Five rounds of the tests | in one job per suite | in three: round 1 with the doc tests, 2 and 3, 4 and 5 |
| ThreadSanitizer | three whole runs | three runs of everything but giong-flate, whose single-threaded comparisons with other encoders took 9 of 33 minutes, and one run of giong-flate |
| Linux arm64 | two rounds in a job | a round a job |
| Each test job | built `giong-cli` and `rest-api` again, two minutes | builds nothing: `scripts/shared-build.sh` pins the times of directories too, which their build scripts watch |
| New and edited tests on a pull request | run once, like the others | also `burn-in`: over and over on a slow, crowded, paused machine (below) |
| A flaky test in the queue | an issue and a pull request adding a line to `.github/known-flakes.txt`, by hand | the gate opens the issue with the evidence; the label `known-flake` puts it on the list |
| What agents read first | an AGENTS.md of 40 KB | one of 17 KB, and pages by subject in `docs/agents/` |

Every job, test and repetition the queue ran before still runs, in other jobs.

Measured before the merge, on two full runs of the branch started by hand, 2026-12-22
([job times](workflow/data/v3/first-runs.tsv)); the queue's own runs are what counts, and
come later:

| | v2.5, median of 100 queue runs | first v3 run | second v3 run |
|---|---|---|---|
| the whole run | 63 min | 39 min | **34 min** |
| until the last `test` and `fallback` job ended | about 63 min | 39 min | 25 min |
| runner time | 13.6 h | 16.7 h | 14.4 h |

Between the two is one fix. ring's build script lists its files to cargo in the order the
disk gives them, another one on each machine, and cargo then took test binaries that use
ring for out of date and linked them again, in every job, for 5 to 13 minutes. The
`build` jobs keep the sources of the dependencies in memory now, where the order is the same
everywhere, and `scripts/shared-build.sh` warns, with cargo's reason, when a job compiles
anything again. What a run waits for now is Linux arm64 and ThreadSanitizer, 33 minutes each.
A run on a pull request took 23 minutes, against a median of 41.

### Burn-in

`scripts/burn-in.py` finds the tests a change adds or edits and runs each alone, for six
minutes in all, on both drivers and under five conditions: **calm**; **crowded**, one CPU
shared with three busy loops; **paused**, everything stopped for 20 to 300 ms at random
moments, as a virtual machine is by its host; **ports**, a network of its own with 256
ports, a quarter of them held for a moment each by another process, so that a port that was
free a moment ago is not; **together**, two copies of its whole test binary at once. A failure fails the pull
request, and is fixed there, by the author who still has the test in mind. Two kinds are
reported and do not fail it: a test the change does not touch, only a helper it uses; and a
failure under `ports` of a test older than the change.

Tried on 25 tests that were flaky here ([data](workflow/data/v3/burn-in.md)), in the commits
that added them: **9 failed within 1.5 minutes each**, before the queue had met them. On `main`, with
their fixes, 22 of the 25 held, and the other 3 share one real port race in their harness.
So it is far from a proof: it missed 16, most of them first seen on macOS, Windows, arm64,
ThreadSanitizer or an old kernel.

It does not find a failure that needs macOS, Windows, another kernel or ThreadSanitizer, or
an old test that a change of the code makes flaky. The queue still does.

### Instructions for agents

Most of the work here is done by agents, and what they read first is part of the process.
AGENTS.md had grown to 40 KB, every task paid for all of it, and it still described
Workflow v2.1. It now holds what every task needs: how to work (start from the outcome and
its check, do what was asked, check claims instead of passing them on, test in proportion),
how to write a test that holds, and the rules reviewed. The map of the code, the traps and
the list of commands are pages read when a task touches their subject, moved as they were.
DEVELOPMENT.md says how to [hand a task to an agent](DEVELOPMENT.md#handing-a-task-to-an-agent).
A line stays in these files as long as leaving it out would cost somebody time: when a
check, a type or a script makes it pointless, it is deleted in the same pull request.

### How v3 is measured

As v2 was, over at least 30 merged pull requests from the merge of v3 on, into
`docs/workflow/data/v3`: ready to merged, a passing queue run, ejections and their causes,
runner time, and how often `burn-in` failed, on what, and whether it was right. The goals,
set before measuring: a passing queue run at a median of 35 minutes or less, ready to merged
at 60 or less, and ejections by a test under three days old at none. Splitting costs runner
time, since each job sets itself up: if a queue run takes more than 15% more runner time
than v2.5's, a split that saves little is undone.

### v3, measured

30 pull requests, 2026-12-22 to 2026-12-24 ([data](workflow/data/v3/README.md)): better than
v2.5 on every row that counts, and three of the four goals missed, two of them narrowly.

| Per pull request | v2.5 | v3 | Goal |
|---|---|---|---|
| ready to merged, median | 108 min | 66 min | 60 min, missed |
| ready to merged, p90 | 262 min | 91 min | |
| time in the merge queue, median | 67 min | 46 min | |
| a passing queue run of every job, median | 66 min | 37 min | 35 min, missed |
| ejections per 100 merges | 24 | 20 | |
| ejections by a test under three days old | | 2 | none, missed |
| runner time of a queue run | 13.6 h | 14.5 h (+7%) | at most +15%, met |

Part of the first two rows is a habit and not v3: more pull requests stay drafts until their
own CI is green.

What v3 did not see coming: a run that is not one long chain any more needs twice the
machines at once, and the 60 Linux runners are shared with everything else. Alone, a queue
run takes 34 minutes, beside other full runs 42 to 47, and up to 100 when all runners are
taken. Full runs dispatched on branches used 26% of the Linux hours and the short fuzz runs
after each merge 8%, and both can wait where the queue cannot. That is what comes next.

Ejections hardly fell: old tests still turn out flaky in the queue, one at a time, and the
burn-in only sees tests that a pull request adds or edits. Each of the four had its issue
from the gate within two minutes and its fix within five hours.

## Workflow v3.1

A queue run used to go to its end whatever happened to it. `scripts/ci-gate.py watch`, one
job for the whole queue (`.github/workflows/queue-watch.yml`), looks at the runs going on
once a minute and stops two kinds:

- **One that has failed for good**: a test, a lint or a build failed, and not by known
  flakes only. The gate fails at once, so the pull request leaves the queue and the groups
  behind it start again without it; the issue with the evidence is opened as before; the
  rest of the run is cancelled. What may still be rerun (a network step, a lost runner, a
  job out of time, a known flake) waits for the end, as before.
- **One whose group is gone**: after a failure ahead of it the queue tests the pull request
  again in a new group, and the run of the old one went on for nothing.

Each is acted on when two looks agree. Runs on pull requests, on `main` and those started by
hand are never stopped, nor is any workflow but CI.

Tried on the queue runs of v2.5's week: of the 34 that failed, all would have been stopped,
each naming a test or job that did fail, a median of 28 minutes before their end; the two
that passed after a rerun would have been left alone. By the same data it would have saved
about 194 of 1,876 runner hours, and the watching itself takes up to 98: about 5% in all.
The gain is the time of whoever waits in the queue, more than the machines'.

The price: a stopped run shows its first failure and not what else would have failed. To see
everything, dispatch CI on the branch.

## Workflow v3.3

The runners are the limit: 60 for everything, and a merge group used 15.5 hours of them. Of
the last 12 full groups that passed (2026-12-24 13:55Z to 2026-12-25 01:42Z) four found the
runners free and took 35 to 37 minutes; the other eight took 44 to 70, six of them waiting
for a `fallback` job, which had itself waited up to 32 minutes for a runner. v3.3 changes how
two groups of jobs use theirs, and no test, round, driver or tier.

**Four test binaries at once.** `cargo test` runs the test binaries one after another, and a
test mostly waits, for a timer or a peer. One round of giong's 190 binaries, without the doc
tests, on a cloud machine with four CPUs:

| binaries at once | time | CPU time |
|---|---|---|
| 1 | 368 s | 159 s, 11% of the machine |
| 2 | 182 s | 159 s |
| 4 | 92 s | 149 s |
| 8 | 49 s | 140 s |

In the merge queue `scripts/check.sh test` and `fallback` now run four at once
(`TEST_JOBS=4`, `scripts/side-by-side.py`), and one job holds the five rounds of a tier that
three held: 6 jobs instead of 18. Cargo still builds and lists the binaries and gives each its
directory and environment. What a binary prints comes in one piece when it ends, so the gate
names a failed test as before; one that hangs is named every minute, and again when the job is
stopped.

A test that hangs used to hold its job until the limit, and the queue with it: 41 minutes on
2026-12-25, for one `fallback` job with the other 96 done. `scripts/ci-watch.py` now ends the step
after 15 minutes without output, once libtest has announced a slow test. In six good queue runs the
longest such silence was 389 s. The gate reads the test's name and opens the issue, as for a failure.

A pull request still runs its round one binary after another, as a developer's `cargo
test` does, so that a test that needs the machine for itself, or cannot bear company, is met by
both.

Tests that held only alone had to be mended first. In the first 45 rounds with eight or four
at once, four were red, by three tests: one bounded CPU work by the clock on the wall, one had
two processes share a file that the second rewrote, and one gave a small hash table a random
key, which failed once in 3,000 runs whatever ran beside it. With those three mended, 100
rounds with four at once and 100 with eight were all green, over the default io_uring, epoll,
three older forms of io_uring and the sandbox ([each round](workflow/data/v3.3/rounds.tsv)).
That machine had no MySQL and no PgBouncer, so the tests that need them were not tried there.

**Linux arm64 links its tests once.** Each of its four test jobs built every binary for itself,
25 minutes, before 10 minutes of tests. Four `arm64-build` jobs now make one build in parts,
as `build` does for x86_64, and two jobs run the tests on it, one for each driver.

**Measured in CI**: one full run dispatched on the branch (2026-12-26, run 51878894701), beside
the seven queue runs that passed before it (medians, counted the same way):

| | v3.2 | v3.3 |
|---|---|---|
| runner time of a group | 16.8 h | 12.1 h |
| jobs | 99 | 88 |
| `test` and `fallback` | 4.6 h in 18 jobs | 1.6 h in 6 |
| arm64 | 3.6 h | 2.0 h |

A round takes about two minutes there. Now ThreadSanitizer is last, with up to 37 minutes in
one job: a group that finds the runners free is not faster than before, one in a crowd is, as
it asks for less. Of the 30 rounds one was red, by `follows_a_failover` of giong-redis: it took
the moment in a failover at which Redis names no owner of a slot for the end. It now waits
through it.

In the merge queue v3.3 then failed once (run 51890101412), by a test of the HTTP/3 client
that gave a connection 400 ms to open. That took 41 ms with one test binary on the machine, 79
ms with four copies at once and 377 ms with 16: a limit too close even before, which company
made closer. To find others like it, all 193 test binaries then ran with 16 at once. The tests
that held only on a machine with time to spare, in giong-http, giong-tls and giong, now have
limits far from what they measure, or count instead of timing. It also led to a fault in
`Server::serve_h3`, which can close a connection before the client has heard of the shutdown.
It is being mended on its own.

In the six hours after it came to main, the eleven groups that passed took 12.3 to 13.1 hours
of runners (median 12.9) and 34 to 67 minutes (median 48). Five others were thrown out: one by
a fault of its own, one by a fault of giong-gateway that was there before, one by a time bound
in a job v3.3 does not touch, and two by weak tests. One of those had closed a listener and
took its port for free, and a PostgreSQL of another test answered on it. A test that needs a
port nobody answers on holds it with a socket that does not listen.

**Each test binary has a network of its own** (v3.4). Of the next three groups thrown out two
failed over a port again: a Redis sentinel found the port taken that its test had picked six
seconds before, from the range giong-cli's tests pick from too, and a test had a port on
127.0.0.1 that another program had on 127.0.0.2. The binaries that run at the same time now
share no ports. Each starts in a network namespace (`scripts/own_network.py`) that has the
loopback addresses, one other address, and a default route on which nobody answers, so a test
that needs an address of the machine, or one that stays silent, finds it. The two that talk to
containers over ports Docker opens stay on the machine's network. With 16 binaries at once the
201 binaries ran six rounds that way: no test failed over a port, none skipped more than
before, and one of giong-postgres failed once, by a bound of 5 ms, and was mended. In CI a
round fails at once where the machine gives no such network.

**A machine too slow to compile gets one more try.** On 2026-12-26 a Windows machine needed 10
min 40 s for a clippy that takes others 2 min 20 s, ran into the job's 45 minutes while it still
linked the tests, and threw a pull request out of the queue, twice. When a job runs out of time
and its log shows cargo compiling and no test started, the gate reruns it once.

**A day of it** (2026-12-26 12:30Z to 2026-12-27 11:30Z, 30 pull requests merged). A group that
passed at once took 12.9 to 13.9 hours of runners (medians 13.1 before v3.4 and 13.5 after,
against 16.8 for v3.2) and about 50 minutes. The queue got no calmer: it threw out 19, where it
had thrown out 6 for 22 merged on 2026-12-24 and 9 for 30 on 2026-12-25. Two of the first eight
were ports that two binaries wanted. Of the eleven since v3.4 none was: two were faults of the
change itself, three were tests that failed on Linux, and six failed on Windows or macOS, five by
a test and one by the time limit of its job (30 minutes, now 45). `burn-in` tries new tests on
Linux only.

## Workflow v3.5

The short fuzz run after a merge and the nightly one have no pull request, so a failure turned
nothing red that anybody looks at. `acme_hello` of giong-tls failed 8 of the 56 short runs that
ended from 2026-12-25 to 2026-12-27, always for the same reason, and nobody knew; then it failed
on the pull request of 1.6.40, which has no author to look at it. A failure on `main` or on a
release's pull request now opens an issue labelled `fuzz-failure` (`scripts/fuzz-report.py`),
one for each target, with what it printed and its input. A job that failed before it fuzzed
opens none.

## Workflow v3.2

v3's queue run is as fast as it was meant to be only when it is alone: 34 minutes, against 42
to 47 beside other full runs and up to 100 when all 60 Linux runners are taken. GitHub hands
runners out in the order of asking and knows no priorities, so who can wait has to wait by
itself.

**A run of CI dispatched on a branch takes its turn.** Its `plan` job
(`scripts/ci-gate.py turn`) lets the other jobs start when

- no run dispatched earlier is still going on, and
- every queue run going on has its runners: its last wave of jobs, the tests, exists and
  none of its Linux jobs waits for a machine;

or after an hour, whatever goes on: a busy queue delays such a run and never stops it. While
it waits it holds one runner, `lint` and `msrv` run, and the CI gate of the commit is
pending. A run that Prepare release dispatches, or anybody on a `release/` branch, does not
wait. Runs that GitHub never ended (one of 2026-12-07 still says queued) are not waited for.

By the 48 hours after v3: 19 dispatched runs would have waited a median of 30 minutes, 9 of
them the full hour. Those runs took 26% of the Linux hours, and four of them once started
within two seconds of each other.

Soaks and the long fuzz runs do not take turns yet.

**The one-minute fuzz runs take a job per crate, not per target.** Every merge used to start 85
jobs at once, more than there are runners, most of them building the same crate again. A
crate's targets are now built once and run side by side (`scripts/fuzz-short.sh`): 16 jobs.
The nightly run keeps a job, and ten minutes, per target.

**What a push to `main` runs.** Nothing, when the merge queue passed the very commit, now also
when it changed the CI workflows: 3 of 40 pushes did, and each ran every job once more, taking
half of the runners from the queue for most of an hour. What that run was for, the caches that
only a run on `main` can leave to pull requests, comes from one run in the night after such a
push, which takes its turn. A commit without a green run of the queue still runs every job at
once.

**Two repairs of v3.1.** The gate and the watch ask for a run's jobs 50 at a time where
GitHub answers a page of 100 with 502. It does so for some runs every time, which blinded
both for 25 minutes on 2026-12-23. And no job goes on in a run that was stopped: the tests
used to start or run to their end, for up to 19 minutes, and the jobs that only collect
results still asked for a runner each, which also held back the run of a newer push.

## Workflow v2.2

One job added to the merge queue: `arm64`, on GitHub's `ubuntu-24.04-arm` runners
(4 cores, Linux 7.0 on 2026-12-03). Before it no job ran giong on Linux arm64: arm64 was a
release build target only, and macOS arm64 runs kqueue. It runs the tests on io_uring and
on epoll (two rounds each, with a build of their own, since `build`'s is x86_64) and
ThreadSanitizer once on each driver, as four jobs side by side. That is giong's own
io_uring binding, syscall layer and lock-free code under a weak memory model, where a
missing barrier shows that x86 hides, and aarch64's ABI (an unsigned `c_char`, other struct
layouts). Measured on its pull request: the release build takes about 14.5 minutes and a
round of the tests about 6 on these runners, so two rounds keep the job within the queue's
time; the x86_64 jobs keep their five. A pull request does not run it (the fast set is
unchanged); one that wants it dispatches CI on its branch, as for macOS and Windows.

Its first run found that ThreadSanitizer could not start on Linux arm64 at all: see
`run_tsan` in `scripts/check.sh` (compiler_builtins is now left uninstrumented). One
heavier run on the pull request (#700) found nothing else: five rounds on io_uring and
on epoll, every fallback tier, the lost wake-up race five times, and the runtime and
TLS soaks for ten minutes each (11.7 million connections, kernel TLS on), all green.

## Workflow v2.1

One change to v2, from v2's measurement ([data](workflow/data/v2/README.md)): the
`instr` job (instruction, heap and RSS counts against `bench/instr/baseline.csv`, 200
seconds on one runner) runs on every pull request again, in the fast set. In v2's first
34 hours it caused 3 of the 7 queue ejections, two of them by changes that moved the
counts themselves and found out only in the queue. Everything else is v2, below.

## Workflow v2

### What changed from v1, and why

Measured over the 59 pull requests of 1.5.0 to 1.5.1 ([data](workflow/data/v1/README.md)):
a pull request took a median **201 minutes** from ready for review to merged (p90 449),
and **162** of them were spent in the merge queue, waiting behind others: the queue built
two groups at a time, 38 minutes each, with 8 to 12 pull requests in line for almost half
the window. 15 ejections, 11 of them flaky tests the pull request did not touch, each
cost about four more hours and restarted the groups behind it. The pull requests' own CI
took 30 minutes and was not the problem, but it used 347 runner-hours running every job
once before the queue ran them all again (557 hours), and the runners it took are what
kept the queue at two groups.

| | v1 | v2 |
|---|---|---|
| CI on a pull request (draft or ready) | ready: every job once, macOS and Windows; draft: a short set | the fast set: lint, MSRV, default features, the build, one round of the tests on io_uring and on epoll |
| macOS and Windows on a pull request | every ready pull request that changed code | only when it changes platform code (below); otherwise in the queue |
| Merge queue | every job, every repetition | the same, unchanged, for any group with code; a group of only docs runs lint and MSRV |
| Merge queue settings | 2 groups built at a time | 4 at a time (the runners the pull requests no longer take) |
| Required check on `main` | `lint`, `msrv`, `test`, `fallback`, `tsan`, `all-checks` | `CI gate` only, which reruns failures outside the code and known flakes in place |
| Pull requests | one fix, one pull request | related small fixes from one line of work share a pull request |
| A flaky test in the queue | fixed in a pull request of its own, through the queue, while it keeps ejecting others | listed in `.github/known-flakes.txt` within the hour (a docs-only pull request, minutes to land), then fixed |

### CI tiers

`scripts/ci-scope.py` (the `plan` job) decides; `scripts/test_ci_scope.py` tests it.

| The run | What runs |
|---|---|
| Pull request, draft or ready, that changes no file a build or test reads (`site/`, `changelog.d/`, `bench/results/`, `docs/workflow/`, prose, `.github/known-flakes.txt`) | `lint` (fmt, clippy, docs, `release.py check`) and `msrv` |
| Any other pull request | the above, `default-features`, `build`, `test` (one round, io_uring), `fallback (epoll)` (one round), `instr` (since v2.1), `constant-time` (since v2.3), `burn-in` (since v3); not Miri, Kani, TSan, the kernels, the servers, semver, h2spec, h3spec, h3-interop, epp-envoy, musl, Docker, gVisor, Linux arm64 |
| ...that is ready for review and touches macOS or Windows code | also the macOS or Windows workflow, as in v1 |
| Merge queue, group with code; a dispatch of CI; a push to `main` no queue run tested | every job with every repetition (five rounds, five fallback tiers, three TSan runs), macOS and Windows, as in v1; Linux arm64 since v2.2 |
| Merge queue, group with only docs | `lint` and `msrv` |

**Platform code** (`ci-scope.py --platform`): the platform layer (`src/sys/`, the kqueue
or IOCP driver), a Rust file whose source names the platform in a `cfg` (`target_os =
"macos"`, `windows`, `kqueue`, `std::os::windows` and the like), any `Cargo.toml` or
`Cargo.lock`, and the platform's workflow. Anything else reaches macOS and Windows in the
queue.

**When the fast set is not enough**: a change to the unsafe core, a driver, the scheduler
or cross-thread wake-ups, or one the queue ejected for a job the fast set does not run.
Run the full set on the branch before enqueueing: Actions, CI, Run workflow, on the
branch (or `actions_run_trigger` / `gh workflow run ci.yml --ref <branch>`), once the pull
request's own checks are green, one run at a time; several related pull requests can be
merged into one branch and share a run. It is the
queue's run, macOS and Windows included, and the CI gate reports it on the commit.
`scripts/preflight.sh` already runs what a local machine can (both drivers, TSan for
unsafe and cross-thread code, loom, Kani for the unsafe core, `instr.py check`); run it
before marking ready, as in v1.

**The cost of moving jobs to the queue**: a failure that only a heavy job finds
(Miri, a kernel, macOS) now ejects the pull request from the queue instead of showing on
the pull request. That is the trade v2 makes, and its measurement says whether it pays:
v1 had 15 ejections in 59 merges, almost all flakes the pull request's own run had
passed anyway.

### Flaky tests

A test that fails in the queue on code the pull request did not touch is a bug, and the
one exception to "never rerun" applies to it (project rule: a single known flake with a
fix in progress). Since v3:

1. **The CI gate opens the issue**, labelled `queue-failure`, with the run, the jobs, the
   test's output and the pull request being tested, or adds a comment to the open issue
   that names the test. It does so for at most three tests of a run: more is a broken
   change.
2. **The owner of the ejected pull request decides**, within the hour. The change is at
   fault: fix it there and close the issue. It is not: add the label **`known-flake`**.
   From then on the gate reruns the failed jobs once when the tests of such issues (their
   `flaky-test:` lines, regular expressions for the name libtest prints) are the only
   failures, and names the issue in the run's summary.
3. **Enqueue again** right away.
4. **Fix the cause** in a pull request with `Fixes #N` (or in the next batch). Its merge
   closes the issue, and with it the exception ends. The first question is whether the
   code is at fault: #945, a test that failed once in the queue on macOS, was a send that
   delivered bytes twice.

The test is never skipped, `#[ignore]`d or deleted to get green. A failure of a listed
test together with any other failure fails the gate as before. Only issues opened by the
repository's members or by the gate count. Lines still in `.github/known-flakes.txt`, the
list before v3, count until they are gone; no new ones go there.

### Batching fixes

Related small fixes from one line of work (the same crate, the same debug round) go into
one pull request: each fix its own commit with its own test, the description listing
`Fixes #N` for each. At most about five per pull request, so that one red job does not
hold back a large batch, and never mixed with the unsafe core, a driver or a public API
change, which keep a pull request of their own. Fewer pull requests means fewer queue
runs; one queue run of five fixes costs the same 38 minutes as one of a single fix.

### Settings only a maintainer can change

Repository Settings, Rules or Branches, `main`:

1. **Required status checks**: remove `lint`, `msrv`, `test`, `fallback`, `tsan` and
   `all-checks`; require only **`CI gate`** (a commit status, set by
   `.github/workflows/ci-gate.yml`). The gate passes exactly when the whole CI run passed
   (`all-checks` included, macOS and Windows in the queue), and reruns in place what
   failed for a reason outside the code. It also ends the trap where cancelling a macOS
   or Windows run on a pull request blocked its queue entry.
2. **Merge queue, Build concurrency**: **4** (was 2). Each group still runs every job.
3. **Merge queue, Merge limits**: minimum **1**, maximum **5**, wait time **0**: no pull
   request waits to fill a group, and when a later group passes, the ones before it
   merge together.
4. Keep **Only merge non-failing pull requests** on, the merge method squash, and the
   status check timeout at 120 minutes.

### How v2 is measured

After v2 has merged and the settings are in, take a window of at least 30 merged pull
requests (release pull requests left out), and run:

    python3 scripts/workflow-metrics.py fetch --since <start> --until <end> --out docs/workflow/data/v2
    python3 scripts/workflow-metrics.py report docs/workflow/data/v2 --csv docs/workflow/data/v2/prs.csv

Compare with [v1](workflow/data/v1/README.md): ready to merged, time in the queue,
ejections and their causes, runner time on pull requests and in the queue. The result
goes below, losses included. A number v2 makes worse is either fixed in v2.1 or the
change behind it is reverted.

### v2, measured

Over its first 34 hours (2026-11-26 16:14 to 2026-11-28 03:00 UTC), the 42 pull requests
ready after it landed, release pull requests left out ([data](workflow/data/v2/README.md)):

| Per pull request | v1 | v2 |
|---|---|---|
| ready to merged, median | 201 min | **62 min** |
| ready to merged, p90 | 449 min | **141 min** |
| time in the merge queue, median | 162 min | **39 min** |
| ready to first queue entry, p90 | 54 min | **86 min (worse)** |
| ejections per 100 merges | 25 | 17 |
| runner time on pull-request runs | 5.9 h | **1.9 h** |
| runner time in the queue | 9.4 h | 7.2 h |

Kept: everything. Changed in v2.1: `instr` back on pull requests (3 of 7 ejections).
Open: the slower p90 to the first queue entry fell in a window with five releases, when
pull requests are held back for the release's queue run; the next window will show
whether it is CI or the releases. Build concurrency 4 has not yet been tested at full
load (at most three groups built at once).

## Workflow v1 (2026-11-15 to 2026-11-26): the baseline

The process from the merge queue (#93) to the CI gate (#357), as DEVELOPMENT.md
described it before v2: one concern per pull request; a draft ran a short set and a pull
request ready for review every job once, macOS and Windows included; the merge queue ran
every job with every repetition, two groups at a time; the required checks were `lint`,
`msrv`, `test`, `fallback`, `tsan` and `all-checks`; a flaky test was fixed in a pull
request of its own. Measured over 1.5.0 to 1.5.1: [workflow/data/v1](workflow/data/v1/README.md).

## Changelog

- **v3.5** (2026-12-27): fuzzing that fails on `main` or on a release's pull
  request opens an issue labelled `fuzz-failure`.
- **v3.4** (2026-12-26): test binaries that run at the same time have a network each, so
  none can take another's port.
- **v3.3** (2026-12-26): in the merge queue four test binaries run at once, and one job holds
  the five rounds of a tier; the arm64 tests share one release build; a test that hangs ends
  its step after 15 silent minutes; the gate reruns once a job whose machine was too slow to
  compile. A group costs 12.1 hours of runners instead of 16.8.
- **v3.2** (2026-12-24): a run of CI dispatched on a branch waits, an hour at most, until the
  merge queue has the runners it needs and no earlier dispatched run is going on; no job
  goes on in a stopped run; the short fuzz runs take 16 jobs instead of 85; the gate reads
  a run's jobs in pages GitHub does answer.
- **v3.1** (2026-12-22): queue runs that have failed for good, or whose group is gone, are
  stopped (`.github/workflows/queue-watch.yml`).
- **v3** (2026-12-22): the release build in four jobs, the rounds of the tests in three, the
  slow part of ThreadSanitizer and arm64 split; `burn-in` of new and edited tests on pull
  requests; known flakes are issues labelled `known-flake`, opened by the CI gate; AGENTS.md
  cut to what every task needs. v2.5 measured: ready to merged 62 to 108 minutes (median),
  a passing queue run 39 to 63.
- **v2.5** (2026-12-12): `constant-time` runs as two jobs side by side. `constant-time
  (stable)` is the check as it was. `constant-time (older compilers)` runs it again with
  Rust 1.88, the oldest compiler that builds the tests, and then scans the libraries for
  division instructions as Rust 1.80 (giong-tls) and 1.85 (giong-quic) build them with
  cargo's default release profile, which is what a service on the minimum compiler links
  (`scripts/ct.sh old`, `scripts/ct.sh libs`). Why: whether code is constant-time is a
  property of the binary, not of the source, and one compiler shows one binary
  (CVE-2026-22705 was a division only some optimisation levels emitted). The first run
  found three: LLVM 18 and 19 worked out the number of blocks in a layer of ML-DSA's AVX2
  transform with a `div`, where Rust 1.100 uses a shift. The operands are public (256
  and the layer's length), so nothing leaked; the loops now count their blocks, and the
  rule that the module has no division holds on every compiler checked.
- **v2.4** (2026-12-10): `miri` runs as five jobs side by side (`miri (lib)`,
  `miri (tests)`, `miri (crates)`, `miri (tls)`, `miri (flate)`;
  `scripts/check.sh miri <part>`), gathered by a `miri` job as `tsan` gathers its
  runs; the same tests. As one job it took 43 to 69 minutes in the merge queue on
  2026-12-10 and once ran past its 75, ejecting #843. Seven tests that only repeat the
  same steps run fewer of them under Miri (giong's unit tests 798-1,480 s to 435 s,
  tests/executor.rs 468-812 s to 99 s). Measured on the pull request: 8 to 9 minutes
  per part, the longest (giong-tls and giong-flate in one part) 15, now two parts.
  The Windows runtime's 30 repetitions of its suites became a job of their own,
  `runtime-repeat`, for the same reason: `runtime` took 26 to 28.5 minutes against its
  30 and once ran past it.
- **v2.3** (2026-12-04): `constant-time` on every pull request with code: giong's own
  ML-KEM-768 and SHA-3 under Valgrind's memcheck with their secrets marked undefined,
  release profile (`scripts/ct.sh`, a few minutes).
- **v2.2** (2026-12-03): `arm64` in the merge queue: the tests on io_uring and on epoll
  and ThreadSanitizer on Linux arm64 (`ubuntu-24.04-arm`).
- **v2.1** (2026-11-28): `instr` runs on every pull request again (v2 measured: 3 of 7
  queue ejections were `instr`). v2 measured: ready to merged 201 to 62 minutes (median),
  queue 162 to 39, runner time on pull requests 5.9 to 1.9 hours each.
- **v2** (2026-11-26): fast set on pull requests, the full set in the queue only;
  macOS and Windows on pull requests only for platform code; docs-only merge groups run
  lint and MSRV; `CI gate` the only required check; queue concurrency 2 to 4; batched
  fixes; known flakes listed within the hour.
- **v1** (2026-11-15): the merge queue, tiers for drafts and docs, the CI gate.
