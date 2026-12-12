# An idle worker is idle, not waiting for I/O

Linux counts a thread that sleeps in `io_uring_enter` with requests pending as waiting for
I/O. A giong worker always has requests pending (its wake-up read, its accepts and receives),
so the kernel reported every idle worker's CPU as 100% `iowait` and 0% idle: in `/proc/stat`,
and in `top`, `vmstat`, node_exporter and every alert built on them. Since Linux 6.15 a
program can say that such a wait is not I/O wait (`IORING_ENTER_NO_IOWAIT`, announced by
`IORING_FEAT_NO_IOWAIT`), and giong now does. Older kernels are entered as before.

All numbers: 4-vCPU cloud VM, Linux 6.18.44, 2026-12-12.

## The accounting

`run.sh 4`: `examples/echo` with 4 workers and no client, for 4 seconds; ticks of all CPUs
(400 per second in total). Raw: [idle.csv](idle.csv).

| case | idle ticks | iowait ticks |
|---|---:|---:|
| io_uring, the kernel's default (before; now `GIONG_IOWAIT=on`) | 0 | 1,599 |
| io_uring | 1,599 | 0 |
| epoll | 1,598 | 0 |

`iow.c` shows the same without giong: one thread with one read pending, asleep for 3 seconds
in `io_uring_enter`, 300 ticks of `iowait` without the flag and 300 of idle with it.

## Latency: nothing this VM can resolve

`latency.sh 11`: closed-loop 64-byte echoes, one worker, 11 alternating rounds of 2 seconds.
With 1 connection the worker sleeps between every two messages. Raw: [latency.csv](latency.csv).

| connections | accounting | round trips/s, median | interquartile range | min to max |
|---:|---|---:|---|---|
| 1 | iowait (kernel default) | 33,023 | 31,108 to 35,877 | 27,628 to 37,346 |
| 1 | idle (giong) | 31,662 | 29,743 to 33,505 | 27,732 to 36,973 |
| 8 | iowait (kernel default) | 205,526 | 191,766 to 235,680 | 162,304 to 338,461 |
| 8 | idle (giong) | 233,875 | 210,906 to 291,078 | 181,153 to 327,799 |

The medians differ by -4% with 1 connection and +14% with 8, in opposite directions and
inside each other's ranges: this VM moves by more than that between two runs of the same
binary. An earlier run of the same comparison gave 33,262 against 33,361 with 1 connection.
The VM has no cpuidle driver and no cpufreq, so the flag has nothing to act on here but the
counters.

## Not measured: real hardware

On bare metal the kernel raises the frequency of a CPU whose task wakes from I/O wait. That
boost was given to every giong wake-up, deserved or not; without it a wake-up from a long
sleep may start at a lower frequency, and idle cores may use less power. Neither is measured
here. `GIONG_IOWAIT=on` restores the kernel's default so that both can be compared on one
machine (p99 at low load, and watts).

## Rerun

```sh
bench/results/iowait/run.sh 4
bench/results/iowait/latency.sh 11
cc -O2 -o /tmp/iow bench/results/iowait/iow.c && /tmp/iow 0 1 && /tmp/iow 1 1
cargo test -p giong --lib --release idle_not_as_waiting_for_io -- --ignored
```
