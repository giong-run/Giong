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

Over TLS (4,000 connections, `tls-4000.csv`): 3.70 KiB in the process before, 1.82 after.

Part of it is a fault found on the way: the
pool of read buffers also kept the buffers of about 57 bytes that the first bytes of an HTTP/2
connection had come in. They held the pages they lay in, and the next connection got one to read
into.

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
