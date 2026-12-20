# What a read given up costs on an io_uring without deferred task work

On a ring without `IORING_SETUP_DEFER_TASKRUN` (Linux 6.0; the `coop` and `basic`
ring tiers) the cancel of an operation whose future was dropped now goes to the
kernel at once, with an `io_uring_enter` of its own, instead of at the worker's
next one. This is what that costs where it costs most: `bench/silent-socket`'s
`read_from` case, ten waves of 20,000 receives on a silent UDP socket, each given
up under a timeout, one worker on one CPU.

`run.sh <before binary> <after binary> 11` wrote `waves.csv` on 2026-12-20 (a
4-vCPU cloud VM, Linux 6.18, tiers forced with `GIONG_RING_TIER`; "before" is
`main` at 5184728a). Seconds for the ten waves, median of 11 rounds (smallest to
largest):

| tier | before | after |
| --- | --- | --- |
| `basic` | 1.161 (0.923 to 1.403) | 1.320 (0.933 to 1.679) |
| `coop` | 1.157 (0.848 to 1.522) | 1.293 (0.994 to 1.537) |
| default (deferred task work) | 1.341 (1.258 to 1.702) | 1.188 (1.037 to 1.370) |

The default tier runs the same code before and after and moved by 11% between
the two builds, so these runs cannot tell the 12% to 14% on the other two tiers
from noise. What is certain is the count: under `strace -c`, two waves of 20,000
make 101 `io_uring_enter` calls before and 40,063 after on `basic` (one more for
each read given up), and 107 before and after on the default tier.
