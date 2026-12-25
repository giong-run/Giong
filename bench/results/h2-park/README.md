# Idle HTTP/2 connections park: 613 bytes instead of 3,297

An idle HTTP/1.1 connection of `giong-http` ends its task after a second (`Server::park_idle_after`):
its socket and its place wait in the accept loop until the next request (`../idle-park`). An HTTP/2
connection kept its task, its header tables and the buffers around them for as long as it was
open.

It now parks as well, once no stream of it is open and nothing is left to send. What the next
request needs of the session, the header tables of both directions, the flow-control windows, the
client's settings and the last streams, is written into some hundred bytes. They lie packed next to
those of the other connections: as heap blocks of their own, left between the memory of the ended
tasks, they kept nearly all of it from the system (2,304 bytes per connection, against 2,416
before). The next frame brings the connection back into a task, and so do the idle timeout and a
shutdown, so that the client still gets its GOAWAY.

Machine: `conditions.txt` (4-vCPU cloud VM, Linux 6.18). "main" is 1.6.36, "after" this change
("new" in the raw data), "main again" the same program as "main", which shows what the machine
alone does. Scripts: `../idle-rest/measure.py` and `wake.c` with `PROTOCOL=h2`, `../../tls-idle.sh`;
the server is `bench/giong-http` with one worker.

## Memory per idle connection

8,000 connections, one request each, then 4 seconds of silence; bytes, medians of 2 rounds
(`memory-8000.csv`):

| | | Process | Kernel | Together |
|---|---|---:|---:|---:|
| io_uring | main | 2,435 | 863 | **3,297** |
| | after | 340 | 273 | **613** |
| epoll | main | 2,371 | 353 | 2,724 |
| | after | 388 | 343 | 731 |

81% and 73% less. On io_uring, 600 of the bytes are the kernel's: a parked connection waits with a
poll request at once, where main took 15 to 30 seconds to (`../long-waits`), after which it held
2,690. HTTP/1.1 connections cost what they did (`memory-http1-8000.csv`: 453 and 451 bytes).

Over TLS (4,000 connections, `tls-4000.csv`): 3.70 KiB in the process before, 1.82 after. That is
for connections that came over some seconds. When all come before the first of them parks, the
process holds about as much as before, or more (`idle-h2-tls` in `instr.csv`: 4,694 to 4,907
bytes): see [Over TLS it depends on how fast they came](#over-tls-it-depends-on-how-fast-they-came).

Part of it is a fault found on the way: the
pool of read buffers also kept the buffers of about 57 bytes that the first bytes of an HTTP/2
connection had come in. They held the pages they lay in, and the next connection got one to read
into.

## Over TLS it depends on how fast they came

`tls-4000.csv` (3.79 to 2.00 KiB of resident memory) and the `idle-h2-tls` rows of `instr.csv`
(4,694 to 4,907 bytes, while the heap in use fell from 3,258 to 1,048) are both right. They
differ in how the connections came: the first opened its 4,000 one after another, which takes 3 to
5 seconds here, the second its 2,000 within about one.

Measured again on 2026-12-25, 7690eb01 (the parent of this change) against 5ccee7cc (main with
it), 3 rounds in rotating order while other builds ran on the machine, one worker, memory read 3
seconds after the last connection (`instr`: 2.5). Resident bytes per connection, medians
(`tls-arrival.csv` has every round, the anonymous memory and the heap):

| Connections | Opened in | io_uring before | after | | epoll before | after | |
|---|---|---:|---:|---:|---:|---:|---:|
| **One after another** (the client of `../../tls-idle.sh`; `one-by-one`) | | | | | | | |
| 500 | 0.4 to 1.0 s | 6,062 | 6,529 | **+8%** | 5,915 | 6,570 | **+11%** |
| 2,000 | 1.7 to 2.9 s | 4,583 | 3,793 | -17% | 4,395 | 3,264 | -26% |
| 4,000 | 2.9 to 4.8 s | 3,997 | 2,585 | -35% | 3,965 | 2,580 | -35% |
| 8,000 | 8.6 to 12.4 s | 3,636 | 1,606 | -56% | 3,544 | 1,613 | -54% |
| **Faster** (`bench-instr idle-client`, the same server; `burst`) | | | | | | | |
| 500 | 0.2 to 0.5 s | 5,587 | 6,292 | **+13%** | 5,005 | 6,029 | **+20%** |
| 2,000 | 0.7 to 1.7 s | 4,714 | 4,762 | **+1%** | 4,661 | 4,868 | **+4%** |
| 4,000 | 1.4 to 2.7 s | 4,230 | 3,465 | -18% | 4,105 | 3,067 | -25% |
| 8,000 | 2.7 to 6.9 s | 3,648 | 2,234 | -39% | 3,614 | 2,375 | -34% |
| **`bench-instr idle idle-h2-tls`** (server and meter in one process; `instr`) | | | | | | | |
| 500 | 0.2 to 0.5 s | 5,161 | 5,440 | **+5%** | 4,964 | 5,153 | **+4%** |
| 2,000 | 0.8 to 1.3 s | 4,692 | 4,891 | **+4%** | 4,600 | 4,676 | **+2%** |
| 4,000 | 2.6 to 4.2 s | 3,877 | 2,430 | -37% | 3,737 | 2,743 | -27% |
| 8,000 | 6.0 to 8.7 s | 3,609 | 1,625 | -55% | 3,526 | 1,674 | -53% |

The time decides, not the number: with `park_idle_after` at 10 seconds, so that all 8,000 were open
before the first parked (`all-open`), 4,512 bytes became 4,206 on io_uring and 4,438 became 4,485 on
epoll.

**This is a loss in a real process, not a fault of the reading.** A server whose HTTP/2 connections
over TLS all come within about a second, as after a restart, does not get the half that this change
promises: it holds about as much as before with 2,000 of them (-1% to +6% over the runs above and
`all-open`), and 700 to 1,000 bytes more for each with 500, about 0.5 MB in all at most. Of what 500
of a burst add, some 240 bytes each are anonymous memory (+5% on both drivers). The rest is mostly
pages of the program's file, read in once as the first connections park, however many follow.

**The cause.** Parking ends the task of every connection, and the heap in use falls to about a third
in every case. But two small blocks of each connection stay: the state of its TLS records (344 bytes)
and the name of its protocol, `h2` (24). They lie between the tasks, and the C library gives memory
back in whole pages. When connections come slowly, the next ones take the room of those that have
parked, so few tasks are ever there at once. When all come before the first parks, there is a task
for each, and afterwards nearly every page holds a block that stays: 3.7 KB per connection are free
inside the process and stay resident. What the accept loop keeps of a parked connection (its entry,
its place in the queue, its record) comes on top.

- It is not the moment of reading: another `malloc_trim(0)` after the measurement gave nothing back
  (`rss_after_trim_bytes_per_conn`).
- It is those two blocks: with blocks of both sizes in pages of their own (a preloaded `malloc`, an
  experiment), 2,000 connections of a burst hold 2,505 bytes each instead of 4,743 on io_uring and
  2,533 instead of 4,946 on epoll. Either size alone gives at most 11% (`tls-arrival-slab.csv`).

**The free memory is used again.** After a second burst of 2,000 the process held 2,668 bytes per
connection against 4,005 before this change on io_uring, and 2,769 against 3,738 on epoll
(`tls-arrival-waves.csv`, medians of 3 rounds). HTTPS connections of HTTP/1.1 have parked with the
same effect since 1.6.10 (`../tls-park`).

**What would help, tried and not in this repository.** Before it asks for the free memory, the
accept loop moves the record state of the connections just parked to new blocks, all of them before
it frees the old ones, and `h2` needs no block. In a burst (`tls-arrival-prototype.csv`, medians of
3 rounds, against main with this change): 2,000 connections 3,377 bytes instead of 4,712 on io_uring,
3,301 instead of 4,882 on epoll; 500 connections 6,054 instead of 6,144 and 5,751 instead of 6,169.
It copies traffic keys and needs another function between giong-tls and giong-http.

## Cost

- **A busy connection: 0.2% to 0.7% more instructions.** `scripts/instr.py check` (`instr.csv`),
  io_uring and epoll, against main counted on the same machine (`instr-main.csv`): `h2` 24,247 to 24,408 and 24,892 to
  25,048, `h2-streams` 197,245 to 197,591 and 197,925 to 198,236; `http1` 6,212 to 6,226 on
  io_uring. `https` and `conn-churn` are level.
- **A request every 3 seconds: level.** CPU per request, 8,000 connections, medians of 3 rounds
  (`wake-8000-3000.csv`): 42.6 µs, against 40.3 for main and 43.2 for main again. The first version
  parked and woke such a connection each time, for 52.6 µs against 45.7 and 42.0
  (`wake-8000-3000-first-version.csv`). A connection whose client comes back within 8 times
  `park_idle_after` of a park now waits 10 times as long before the next.
- **Longer pauses: about 20 µs for each.** With a request every 12 seconds a connection parks in
  every pause (`wake-8000-12000.csv`): 87.0 µs per request (70.7 to 94.2 over the rounds), against
  63.5 and 68.9; p50 172 µs against 149 and 152, p99 346 against 331 and 344. For 8,000
  connections, 667 requests a second, that is 1.4% of one CPU, for 21 MB. It is spread over all a
  park does: the timer, the end of the task and the start of the next, one more system call. Parks
  that fall due within 17 ms of each other are done in one go; waking up for each took 97 to 114 µs
  per request (`wake-8000-12000-first-version.csv`).
- **The first park: about 7 µs, once** (`open-8000.csv`: 40.8 µs of CPU to open a connection, answer
  its request and park it, against 34.8 and 33.2).
- **Many connections, each with a PING now and then: no cost for their number.** A PING does not make a
  connection less idle, so its idle deadline is before those of others when it parks again. Such
  entries go on a heap: 29 to 58 ns with 100,000 parked, 48 to 71 ns with a million, where putting
  one in its place in the sorted queue took 7 to 10 µs and 135 to 154 µs (`queue.rs`, `queue.csv`:
  the queue alone, not a server with that many connections).

## Bounds

- Not with `Server::rescue_after`, whose accept loop parks HTTP/1.1 connections only, nor on 32-bit
  systems.
- A connection does not park while a limit of its own is partly used up (resets, frames that do no
  work), so that parking does not hand a client a fresh one.
- It never moves to a new process (`Server::handoff_path`); its client is told at the shutdown.
