# Idle HTTPS connections park; idle pooled TLS connections give their keys back

Change: `giong-http/src/park.rs` and `server.rs`, and the pools of giong-http's client,
giong-postgres, giong-mysql and giong-redis (`changelog.d/perf-tls-park.md`). Measured against main 5210914 on a 4-vCPU cloud VM
(Intel Xeon @ 2.10GHz, Linux 6.18, rustc 1.97.0, valgrind 3.22.0).

An HTTP/1.1 connection of `Server::serve_tls` idle for `Server::park_idle_after` (1 s by
default) used to give back its record keys and keep its task. It now also parks, as a plain
connection of `Server::serve` has since 1.6.5: its task ends, and the `TlsStream` waits in the
accept loop's `Parking` with its receive armed. The pools give back the record keys of a TLS
connection that has sat free for a sweep period.

## bench/instr

`scripts/instr.py measure --rounds 3`: `--cases http1,https,idle-https` on the change
(`instr-change.csv`, before the tail release below); `--cases http1,https`
(`instr-main.csv`), `--cases idle-https,https` (`instr-main-idle.csv`) and `--cases idle-https`
on an idle machine (`instr-main-idle-unloaded.csv`) on main. The final `idle-https` heap rows
are those of this change's CI run, which the VM gives again run after run (`bench-instr idle
idle-https 2000`). Medians:

| (io_uring / epoll) | main | change | |
|---|---:|---:|---:|
| `idle-https` heap bytes per connection | 2,763.4 / 2,724.1 | **1,591.6 / 1,648.3** | **−42.4% / −39.5%** |
| `idle-https` resident bytes per connection (VM, CI) | 4,147 / 3,916 (VM) | 4,473 / 4,190 (VM), 4,583 / 4,362 (CI) | **+8% / +7%** |
| `idle-https` allocations per connection | 125.6 / 124.6 | 125.5 / 124.5 | |
| `https` instructions per request | 23,604.4 / 24,528.5 | 23,623.7 / 24,552.9 | **+0.08% / +0.10%** |
| `http1` instructions per request | 6,431.1 / 7,274.7 | 6,426.3 / 7,269.3 | −0.07% / −0.07% |

Two losses, stated plainly:

- `https` costs +19 to +24 instructions per request since the change below (+27 to +34
  before it). Callgrind puts it in the connection's `serve` future, which now carries the
  parking path for TLS streams (before, `idle_mode` was a constant `Rest` for them and the
  compiler left that path out). Moving the park-time handling into a cold function
  (`went_idle`) took it from +31 to +21 on epoll, and saved 5 instructions per plain HTTP/1.1
  request.
- The bench's resident memory per connection goes up by 7 to 8% (2,000 connections): the
  parked tasks' memory goes back, but the pages it sat on stay mapped, between live TLS
  sessions, while the `Parking`'s entries (a `TlsStream` each) take new ones. In the real
  server below, at 8,000 connections, resident memory falls by 36%.

**Why the heap row first moved between runs.** The local runs gave 1,709 to 1,739 bytes and CI
gave 1,591.6. The `Parking` gives the parked tasks' memory back (`giong::release_free_memory`)
once 64 connections have parked since the last time; the last connections of a burst, fewer
than 64, kept theirs until the next burst, and how many those were depended on the timing of
the handshakes. The `Parking` now also gives it back once parking has paused for a second
(`Parking::release_at`), and the case counts 2.5 s after the last connection instead of 1.5 s:
1,591.6 and 1,648.3 bytes on every run, on the VM and on CI.

The `idle-https` case used to wait for one task per accepted connection before opening the
next batch; HTTPS connections that park (their handshakes take more than a second) have no
task, so the wait never ended. It now waits for the child's word that the batch has its
answers (`bench/instr/src/cases.rs`).

## A real server: 8,000 idle HTTPS connections

`BINS="main=… park=…" OUT=results/tls-park bench/tls-idle.sh 3 8000`, one worker, the two
binaries in interleaved rounds, with the tail release. `hold.py` now reads the memory 3 s
after the last connection (was 1 s; `SETTLE_SECS` sets it), so that the last connections
have parked and their tasks' memory has gone back. Raw: `tls-idle-raw.csv`,
`tls-idle-summary.txt`.

| | anonymous KiB per connection | resident KiB per connection | resident MiB afterwards |
|---|---:|---:|---:|
| main 5210914 | 2.94 | 2.98 | 27.5 |
| change | **1.88** | **1.90** | **19.3** |

−36% resident memory per idle HTTPS connection; the three rounds of each binary are within
0.06 KiB of each other. (Before the tail release, with a 2 s wait: 2.98 and 1.88 KiB.)

## Pools: idle TLS connections give their keys back

Cases of `rest_cases.rs.txt`, added to bench/instr for the run (not committed): open the
connections, leave them free, and read the drop of the live heap after the pool's sweep. Raw:
`rest-pools.txt`.

| freed heap per idle TLS connection | main | change |
|---|---:|---:|
| giong-http client pool (500 connections) | −0.5 B | **1,085 B** |
| giong-postgres pool, PostgreSQL 16 (200) | 0 B | **1,088 B** |
| giong-redis pool, Redis 7.0.15 (200) | not run | **1,088 B** |

The same on io_uring and epoll. giong-mysql has the same code and was not measured (no MySQL
server on the VM). The keys are built again with the connection's next record, about a
microsecond (`bench/results/tls-records/`). A pool sweeps off the request path: the
database pools in their reaper task (every quarter of the idle timeout or lifetime, 50 ms to
30 s), the HTTP client at most once a second, on a request.
