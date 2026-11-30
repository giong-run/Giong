# HTTP/2 connections wait on one alarm

Change: `giong-http/src/h2/server.rs` and `giong-http/src/client/h2.rs`
(`changelog.d/perf-h2-alarm.md`).

An HTTP/2 connection, served or opened by the client, waits for the earliest of its
deadlines: the idle timeout, the write timeout of a write in flight, and the others the
connection keeps. Before, it waited on a `Sleep`, and whenever the earliest deadline moved,
which is twice a request (the write's deadline, then the idle one again), the `Sleep` was
reset: its entry left the timer wheel and joined it again. A served connection also kept
a second future, `until_shutdown`, only to hear about the runtime's shutdown.

Now both wait on one `giong::time::Alarm` (the registration giong-http's HTTP/1.1
connections and the HTTP/1.1 client already use). It is armed from one wait to the
next: a deadline that moves later is only noted in its entry, and the wheel fires it then
or finds it moved. A served connection asks the same alarm for the shutdown
(`Alarm::poll_until`), and once it is shutting down only for its deadline
(`Alarm::poll_deadline`). The write deadline and the fallback deadline an hour ahead are
read from the worker's clock of the turn (`giong::time::turn_clock()`) instead of a clock
read each.

Behaviour is the same: the HTTP/2 tests of idle, write and shutdown timeouts pass
unchanged (`scripts/preflight.sh`).

## bench/instr

`scripts/instr.py measure --rounds 3` on main 408ed51 merged with #588, with the HTTP/2
encoder and client request changes (`bench/results/hpack-encode/`,
`bench/results/client-request/`), and on that with this change, the same 4-vCPU cloud VM
(Intel Xeon 6975P-C, Linux 6.18, rustc 1.97.0, valgrind 3.22.0). Output:
`instr-main.txt`, `instr-change.txt`; every round: `instr-*-raw.csv`.

| case | io_uring, main | change | | epoll, main | change | |
|---|---:|---:|---:|---:|---:|---:|
| `h2` instructions | 25,468.7 | 24,703.8 | −3.0% | 26,500.0 | 25,722.4 | −2.9% |
| `h2-streams` instructions | 199,899.8 | 199,141.2 | −0.4% | 201,152.3 | 200,419.7 | −0.4% |
| `idle-h2` heap per connection | 2,398.5 | 2,310.2 | −3.7% | 2,414.6 | 2,326.2 | −3.7% |
| `idle-h2-tls` heap per connection | 6,275.1 | 6,186.8 | −1.4% | 6,291.8 | 6,203.5 | −1.4% |

An idle HTTP/2 connection keeps 88 bytes less: the alarm is smaller than the `Sleep` and
the shutdown future it replaces. `h2-streams` gains less than `h2` because its ten
requests share one connection's deadline moves. The resident-set rows of the two idle
cases fall with the heap (−1.4% to −3.7%). Every other row is within 0.1% on both drivers,
and allocations are unchanged.

## How to reproduce

```sh
scripts/instr.py measure --rounds 3            # on main, then on the change
```
