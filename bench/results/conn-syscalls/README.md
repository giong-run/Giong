# System calls per TCP connection on the epoll driver

Machine: 4-vCPU cloud VM (Intel Xeon @ 2.10GHz), Linux 6.18, shared with other builds while
measured (load average 4 to 13). Base: main 70a94633 with the `conn-churn` case added
(`bench-instr` built from 5e5f6ef8). Change: core/lane-G at cee07ab2.

`conn-churn` (bench/instr): a client connects, sends one byte, waits for one byte back and
closes; the server accepts, receives, answers and closes. Both ends run in one worker.

## System calls (strace)

    GIONG_DRIVER=epoll strace -f -c -o strace-after-epoll.txt bench-instr run conn-churn 2000 0

| driver | build | calls for 2,000 connections | per connection |
|---|---|---:|---:|
| epoll | base | 38,145 | 19.0 |
| epoll | change | 30,142 | 15.0 |
| io_uring | base | 12,145 | 6.0 |
| io_uring | change | 12,145 | 6.0 |

What went away on epoll, per connection (strace-before-epoll.txt, strace-after-epoll.txt):

- `ioctl(FIONBIO)` 2 → 0: the client's socket is made with `SOCK_NONBLOCK`, and the
  accepted one already was (`accept4` with `SOCK_NONBLOCK`); the driver is told so and sets
  no mode. A socket from `from_std` or `from_raw_fd` still gets the `ioctl`.
- `getsockopt(SO_ERROR)` + `getpeername` 2 → `connect` 1: a second `connect` to the same
  address answers 0 once the handshake is over, `EALREADY` while it goes on, and the
  handshake's error if it failed.
- `recvfrom` 3 → 2: the client's first receive after its send found nothing (`EAGAIN`)
  every time; a client stream now starts marked empty, and the first "readable" event
  clears the mark.

Left: `socket`, `epoll_ctl` ×2, `connect` ×2, `epoll_pwait2` ×2, `accept4` ×2 (one ends the
edge-triggered batch with `EAGAIN`), `sendto` ×2, `recvfrom` ×2, `close` ×2. The order of the
calls of a few connections: seq-before-epoll.txt, seq-after-epoll.txt (`strace -f -e
trace=socket,ioctl,epoll_ctl,connect,getsockopt,getpeername,accept4,recvfrom,sendto,epoll_pwait2,close
bench-instr run conn-churn 6 0`).

## Instructions (callgrind)

    BENCH_INSTR=<binary> python3 scripts/instr.py check     # 3 rounds, median

Every row of main (instr-main.txt) against the change (instr-change-check.md,
instr-change-raw.csv), both measured the same way on this VM: instr-vs-main.csv.

| row | main | change | |
|---|---:|---:|---:|
| epoll conn-churn | 8,112.8 | 7,962.3 | −1.86% |
| io_uring conn-churn | 9,190.6 | 9,200.4 | +0.11% |
| every other instruction row | | | within ±0.07% |

The io_uring cost is the driver's choice read from a thread-local byte on each connect
and the flag carried with each accepted socket (`Accepted`), which keeps a socket that a
balanced listener hands to another worker correct. The `idle-*` heap and rss rows fail
locally on main too: `idle-https` heap is bimodal between runs on main's own binary
(io_uring 862.2 or 911.4, epoll 919.0 or 968.1 bytes).

## Wall clock and CPU

    python3 wall.py BASE CHANGE 21 20000 > wall-21rounds.txt

Each run is 20,000 connections pinned to one core, base and change interleaved; CPU is
getrusage's user + system. Paired ratios (change/base of the same round), median and
interquartile range over 21 rounds (wall-21rounds.txt):

| driver | wall | CPU |
|---|---|---|
| epoll | −3.4% (−8.6 to −0.8) | −4.5% (−6.4 to −2.4) |
| io_uring (control: no system call changed) | +2.5% (−3.0 to +7.3) | +2.3% (−2.8 to +4.5) |

About 85% of a connection's CPU is the kernel's TCP work (sys 21.7 of 24.8 µs on epoll).
On this shared VM the noise is about ±3%: io_uring, whose calls did not change, moved
+2.3%, and an earlier run of 7 rounds (wall-7rounds.txt) had epoll's median wall +5.5%.
The counts above are the result; the times only say nothing got slower by more than the
noise.
