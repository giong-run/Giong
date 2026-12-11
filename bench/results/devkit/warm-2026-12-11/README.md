# `giong dev --warm`: the first `giong check` and `giong test`, with and without it

2026-12-11. Shared cloud container, 4 vCPUs (Intel Xeon @ 2.10 GHz), Linux 6.18.44,
Rust 1.100.1 with clippy; other agents built on the same machine during the runs (the
`load1` column). `giong` was a release build of the branch that adds `--warm`.

## Method

The project is `giong new web1` (web template, SQLite), with `LISTEN=127.0.0.1:18101` in
`.env`. `bench.py` drives the real binary; `summarize.py` prints the tables below from its
CSV files. Every number is the wall time of one command, as an agent would see it, or the
CPU (user + system) of every process it waited for. Variants alternate (ABBA) round by
round.

- **edit** (`edit.csv`, 6 rounds per cell): the check and test builds are current; `giong
  dev --background [--warm]` starts (for `--warm`, the start's own cycle ends, with nothing
  to build); `src/lib.rs` gets a new `pub fn` (the library, the binary and the tests
  compile again); `giong dev wait --json`; a pause of 0 s (the agent runs check at once) or
  10 s (it first reads the answer); then `giong check --json`, then `giong test --json`
  (both drivers). Build store on (the default).
- **cold** (`cold.csv`, 5 rounds per cell): dx-audit finding 12's case. Each round has an
  empty target directory of its own and `GIONG_STORE=off` (the first project on a machine:
  nothing to take from the build store); `giong dev --background [--warm]` returns once the
  service serves; a pause of 0 s or 30 s; then the session's first `giong check --json` and
  `giong test --json`.
- **load** (`load.csv`, 5 rounds per cell): **cold** with a 10 s pause, while 4 processes
  spin at normal priority (the machine's 4 vCPUs taken, besides the other agents).

`runner_cpu_s` is the CPU of the `giong dev` runner and of every process it reaped (the
dev builds, the warm builds), read from `/proc/<pid>/stat`: in **edit** from just before
the edit to the end of the round, in **cold** and **load** from its start. "total CPU" adds
`check_cpu_s` and `test_cpu_s`.

## Results: median [min-max], seconds

**edit**

| pause | variant | n | wait | check | test | check CPU | test CPU | runner CPU | total CPU |
|---|---|---|---|---|---|---|---|---|---|
| 0 | off | 6 | 0.56 [0.54-0.64] | 0.41 [0.35-0.46] | 1.07 [1.03-1.32] | 0.60 [0.51-0.67] | 1.98 [1.86-2.18] | 0.62 [0.61-0.68] | 3.17 [2.98-3.50] |
| 0 | warm | 6 | 0.59 [0.55-0.63] | 0.40 [0.38-0.45] | 1.07 [1.01-1.18] | 0.59 [0.54-0.60] | 2.02 [1.93-2.24] | 0.70 [0.64-0.86] | 3.32 [3.20-3.70] |
| 10 | off | 6 | 0.61 [0.56-0.66] | 0.42 [0.38-0.46] | 1.03 [0.94-1.11] | 0.59 [0.57-0.65] | 2.01 [1.86-2.10] | 0.72 [0.68-0.78] | 3.35 [3.21-3.47] |
| 10 | warm | 6 | 0.57 [0.53-0.65] | 0.18 [0.17-0.20] | 0.32 [0.30-0.37] | 0.18 [0.17-0.19] | 0.33 [0.31-0.37] | 2.97 [2.77-3.04] | 3.47 [3.32-3.56] |

The warm cycle after an edit took 1.50 s [1.25-1.51] (`warm_took_ms`).

**cold**

| pause | variant | n | start | check | test | check CPU | test CPU | runner CPU | total CPU |
|---|---|---|---|---|---|---|---|---|---|
| 0 | off | 5 | 12.57 [12.08-12.89] | 11.16 [10.28-12.21] | 13.99 [13.61-14.68] | 21.68 [20.15-24.52] | 26.86 [25.53-27.37] | 40.27 [38.89-41.63] | 89.77 [85.13-91.67] |
| 0 | warm | 5 | 12.67 [12.17-13.48] | 11.38 [10.53-12.24] | 14.22 [13.67-14.98] | 22.70 [20.52-25.22] | 26.72 [25.87-28.27] | 41.32 [39.80-43.32] | 91.21 [86.19-94.89] |
| 30 | off | 5 | 13.18 [11.97-13.38] | 11.07 [10.55-11.55] | 14.06 [13.41-14.34] | 22.35 [21.22-24.33] | 26.75 [24.95-27.17] | 42.85 [38.84-43.54] | 91.95 [87.27-93.94] |
| 30 | warm | 5 | 12.57 [11.97-13.48] | 0.17 [0.17-0.19] | 0.31 [0.28-0.34] | 0.17 [0.17-0.19] | 0.32 [0.29-0.35] | 88.25 [83.22-94.21] | 88.76 [83.70-94.71] |

The session's first warm cycle took 24.3 s [23.5-26.3].

**load** (10 s pause)

| variant | n | start | check | test | check CPU | test CPU | runner CPU | total CPU |
|---|---|---|---|---|---|---|---|---|
| off | 5 | 22.31 [21.18-24.91] | 15.72 [15.25-18.61] | 20.01 [19.86-22.32] | 21.79 [20.95-24.35] | 24.90 [24.44-27.34] | 39.67 [37.65-42.68] | 88.64 [83.82-91.36] |
| warm | 5 | 22.60 [22.10-24.63] | 16.37 [15.95-17.66] | 20.35 [20.11-22.05] | 22.02 [21.03-23.51] | 25.28 [24.97-27.40] | 39.46 [39.10-43.25] | 88.61 [85.53-94.12] |

At `nice -n 19` on a saturated machine the warm build was still in its first step when
`giong check` started (`warm_at_check`: `running` in every round); check asked it to make
way and did the work itself.

## Reading

- After an edit, with a pause of a few seconds, `giong check` goes from 0.42 s to 0.18 s
  and `giong test` from 1.03 s to 0.32 s. At a session's start (cold), with the 30 s an
  agent's first turns take, from 11.1 s to 0.17 s and from 14.1 s to 0.31 s.
- Run at once (pause 0), or on a machine too busy for the warm build to progress, they take
  as long as without `--warm`: nothing is lost.
- CPU: the warm builds move work rather than add it when `giong check` and `giong test`
  follow (total +3.6% after an edit, -3.5% cold, both within the spread). When nothing
  follows, they cost the runner 2.25 s per save here (2.97 - 0.72) and 45 s for a session's
  first state (88.25 - 42.85).

## Before `giong check` and `giong test` asked the warm build to make way

`before-make-way/` holds runs of the first version, where `giong check` and `giong test`
waited for cargo's lock behind a warm build at low priority (`edit.csv`, 6 rounds; `cold.csv`,
2 rounds per cell, stopped when the change was made; `load-noyield.csv`). On a machine at
load 3-7, the cold `giong test` run at once took 18.5 s and 21.1 s against 15.4 s and 14.1 s
without `--warm`, and a cold `giong check` 30 s in took 6.2 s while the warm clippy was still
running. With the 4 spinning processes, a `giong check` of a build that did not make way
(`GIONG_WARM_NOYIELD_BENCH=1` on a binary built with that switch, not in the branch) waited
behind the starved warm build for over 14 minutes before the run was stopped by hand; it is
not in the CSV. That is why `giong check` and `giong test` now ask it to stop.

## Files

- `bench.py`, `summarize.py`: the driver and the tables.
- `edit.csv`, `cold.csv`, `load.csv`: one row per round, in the order run.
- `before-make-way/`: the runs of the first version described above.
