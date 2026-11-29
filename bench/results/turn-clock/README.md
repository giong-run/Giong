# One clock read per turn: timers on the worker's nanosecond clock

Change: `src/runtime.rs`, `src/time.rs`, `src/observe.rs` (`changelog.d/perf-turn-clock.md`).

Profiling `bench/instr` on main a51d257 (1.6.1) showed the event loop spending about a tenth
of an HTTP request's instructions on time: `http1` 790 of 6,836 per request, `web` 792 of
9,358, `h2` 2,730 of 27,549. Each turn that slept read the clock four times:

1. `Instant::now()` before the sleep, to turn the next timer's deadline into a wait;
2. `clock_ns()` when announcing the sleep (`Handle::pulse`);
3. `clock_ns()` when it ended;
4. `Instant::now()` again for the turn's clock, which the timers then fired by.

and converted between `Instant` and the wheel's nanoseconds three times
(`Instant::saturating_duration_since`, about 37 instructions in `sub_timespec` each, plus
`Duration` arithmetic), then walked the six levels of the wheel even when nothing could be due.

Now:

- the wheel keeps where it started on `clock_ns` too (`Timers::start_ns`), so the event loop
  computes its wait and fires timers in nanoseconds, with no `Instant` in between;
- the reading that ends a sleep (3., which the pulse takes anyway) is the clock of the turn
  that follows: the timers fire by it, and 4. is gone;
- the turn's `Instant` (for `Sleep`, giong-http's `Alarm` and `Date`) is made from that
  reading when first asked for, an addition instead of a clock read. A `Sleep` polled for
  the first time, or within a tick of its deadline, still reads a real `Instant::now`
  (`Worker::refresh_clock`): a made `Instant` lags the real time by the moment between the
  wheel's two start readings, and a zero timeout, whose deadline is an `Instant::now` taken
  earlier in the turn, must have passed by it. Windows CI caught that with the first
  version of this change (`a_zero_timeout_late_in_a_long_turn_ends_at_once`: on Windows the
  first `clock_ns` reading starts its epoch, a long gap); the timers still fire by the
  nanosecond reading, which is no later than that `Instant`;
- a turn that ends in the millisecond of the last check, with nothing on the due list due,
  returns before looking at the levels (exact: every timer in a level is due at a tick after
  the one the wheel has reached).

Timers fire by the same rule as before: never before their deadline. `clock_ns` is the clock
`Instant` reads (`CLOCK_MONOTONIC`, macOS's `CLOCK_UPTIME_RAW`; on Windows it is counted from an
`Instant`), and `start_ns` is read just after the wheel's `start`, so a time taken relative to
it is never ahead of the same time as an `Instant`: a timer can fire at most the few
nanoseconds between the two reads late.

## bench/instr (the CI gate)

`scripts/instr.py measure --rounds 3` on main a51d257 and on the change, the same 4-vCPU cloud
VM (Intel Xeon 6975P-C, Linux 6.18, rustc 1.97.0, valgrind 3.22.0). Output:
`instr-main.txt`, `instr-change.txt`; every round: `instr-main-raw.csv`,
`instr-change-raw.csv`.

| case | io_uring, main | change | | epoll, main | change | |
|---|---:|---:|---:|---:|---:|---:|
| `http1` | 6,836.4 | 6,495.4 | −5.0% | 7,652.5 | 7,316.2 | −4.4% |
| `web` | 9,358.2 | 9,022.5 | −3.6% | 10,184.5 | 9,843.6 | −3.3% |
| `redis-get` | 7,746.1 | 7,176.7 | −7.3% | 8,390.8 | 7,825.0 | −6.7% |
| `h2` | 27,548.8 | 27,112.3 | −1.6% | 28,580.8 | 28,132.5 | −1.6% |
| `http1-client` | 18,341.4 | 18,036.1 | −1.7% | 19,343.5 | 19,039.7 | −1.6% |
| `https` | 29,205.9 | 28,917.2 | −1.0% | 30,205.8 | 29,913.3 | −1.0% |
| `h2-streams` | 216,945.0 | 216,497.1 | −0.2% | 218,106.5 | 217,678.7 | −0.2% |

Every other instruction row (`spawn`, `yield`, `oneshot`, `channel`, `timeout`, `tcp-echo`,
`udp-echo`, `file-read`, `postgres-query`, `mysql-query`) is the same count to the decimal on
both drivers, allocations are unchanged everywhere, and so are the heap rows of the idle
cases (their resident-set rows move by page noise, within 2%). An earlier version that kept
the turn's `Instant` and its nanoseconds in two cells cost `spawn`, `yield` and `channel` one
store per turn (+0.2 to +0.5%); keeping one reading and making the `Instant` from it on demand
costs them nothing.

The cases that gain are those with a timer armed, which is every server connection (its
alarm) and every client request (its timeouts): the turn no longer reads the clock twice
more and converts it, and the wheel is not walked. `redis-get` gains most: its client arms a
timeout per command, and the fake server's work is small.

## Timer lateness

`bench/timer-lateness` (one worker): `sleep` in a loop for four durations, and a 3 ms
`timeout` among 64 tasks sleeping 50 µs in a loop. Three runs of each build, alternating, on
the same VM; `lateness.txt` has every run. Microseconds after the deadline:

| | main p50 (3 runs) | change p50 (3 runs) | early, main / change |
|---|---|---|---:|
| sleep 100 µs | 958, 946, 958 | 959, 954, 950 | 0 / 0 |
| sleep 1 ms | 50, 65, 63 | 53, 57, 57 | 0 / 0 |
| sleep 2.5 ms | 77, 72, 76 | 78, 73, 61 | 0 / 0 |
| sleep 20 ms | 126, 111, 117 | 121, 115, 131 | 0 / 0 |
| timeout 3 ms, 64 busy tasks | 178, 159, 167 | 182, 142, 176 | 0 / 0 |

The same within the VM's noise, and no timer fired early. (A 100 µs sleep in a loop takes
about 1 ms a turn by design: after timers fire, a worker waits at least a millisecond for the
next ones; see the `giong::time` documentation.) The tails (p99.9, max) are the VM's
scheduling: up to 15 ms on either build, in different runs and cases.

## How to reproduce

```sh
scripts/instr.py measure --rounds 3            # on main, then on the change
cd bench/timer-lateness && cargo run --release # on main, then on the change
```

Where the instructions went, per request: `valgrind --tool=callgrind` on a `bench/instr` build
with `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only` (bench/instr/README.md), then the
self-cost of each function compared. `http1` on io_uring: `Timespec::now` 108 → 0,
`sub_timespec` 185 → 37 (giong-http's alarm still turns its deadline into nanoseconds),
`fire_timers_now` 386 → about 120 (under callgrind a turn takes long enough that a tenth of
them start a new millisecond and walk the wheel; natively far fewer do).
