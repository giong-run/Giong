# Short polls first (`Builder::short_polls_first`)

A worker polls every task that was ready when its turn began, in the order they
woke. A task that takes a long time of CPU per poll (a CPU-heavy handler, a large
body to compress or encrypt) delays every short request queued behind it, and a
request that arrives during the turn waits for the whole turn to end. With
`Builder::short_polls_first(true)`:

- each task keeps its recent poll time in the driver's cycle counter (`rdtsc`,
  `cntvct`), halved at each poll before the poll's own time is added;
- a turn polls the tasks below 50 us first, in the order they woke, and the others
  after them, one at a time (least attained service, Rai et al., SIGMETRICS 2003;
  SRPT for web servers, Harchol-Balter et al., TOCS 2003);
- after each long task the worker exchanges work with the kernel and polls the short
  tasks that woke meanwhile (new requests), before the next long task, so a short
  request waits for one long poll at most;
- each long task still runs once per turn, so none starves; long tasks woken during
  the turn wait for the next.

Off by default; off, nothing changes but one store per spawn (`scripts/instr.py`:
spawn +1 instruction, 0.1%; every other case equal).

## Results

`run.sh 7 5`: one server core, at once wrk with 16 connections on `/json` (short) and
wrk with 8 connections on `/compute?n=27` (about 370 us of CPU each); then `/json`
alone with 50 connections. Off, on, and Tokio (multi-thread runtime, one worker).
giong's server was built with functions aligned to 64 bytes, Tokio's was not. Medians
of 7 rounds; latencies in microseconds.

GitHub runner, 4-vCPU Intel Xeon 6975P (`ubuntu-24.04`):

| load | server | req/s | p50 | p90 | p99 |
|---|---|---:|---:|---:|---:|
| short (mixed) | off | 2,699 | 6,110 | 6,295 | 6,413 |
| short (mixed) | on | 21,523 | 804 | 911 | 1,034 |
| short (mixed) | Tokio | 4,083 | 4,038 | 4,317 | 4,717 |
| heavy (mixed) | off | 2,582 | 3,084 | 3,130 | 4,691 |
| heavy (mixed) | on | 2,390 | 3,343 | 3,727 | 3,845 |
| heavy (mixed) | Tokio | 2,152 | 4,136 | 4,217 | 4,661 |
| short alone | off | 250,192 | 194 | 211 | 317 |
| short alone | on | 246,542 | 197 | 214 | 428 |
| short alone | Tokio | 235,088 | 216 | 230 | 724 |

GitHub runner, 4-vCPU Arm Neoverse V3 (`ubuntu-24.04-arm`):

| load | server | req/s | p50 | p90 | p99 |
|---|---|---:|---:|---:|---:|
| short (mixed) | off | 5,230 | 2,695 | 5,363 | 5,444 |
| short (mixed) | on | 32,031 | 377 | 745 | 766 |
| short (mixed) | Tokio | 5,870 | 2,695 | 3,004 | 3,321 |
| heavy (mixed) | off | 2,962 | 2,690 | 2,728 | 2,789 |
| heavy (mixed) | on | 2,636 | 3,029 | 3,062 | 3,091 |
| heavy (mixed) | Tokio | 2,995 | 2,685 | 3,004 | 3,317 |
| short alone | off | 245,293 | 200 | 208 | 225 |
| short alone | on | 245,980 | 200 | 209 | 223 |
| short alone | Tokio | 215,570 | 237 | 247 | 255 |

Under the mixed load the short requests' p50 falls by 87% (x86) and 86% (arm64),
their p99 by 84% and 86%, and they are answered 8.0 and 6.1 times as often.

What it costs, stated plainly:

- the heavy requests: 7.4% (x86) and 11% (arm64) fewer per second, p50 8% and 13%
  later; p99 18% earlier on x86, 11% later on arm64. On arm64 they are 12% behind
  Tokio's (2,636 against 2,995 req/s), where they were level without it.
- with no heavy request, on x86 1.5% fewer requests per second (243k to 248k against
  248k to 255k in every round: two reads of the time-stamp counter per poll); on arm64
  no difference. The x86 p99 of that load moves between 229 and 1,470 us from round
  to round, on and off alike ([raw](runners-2026-12-08/x86-xeon-6975p/raw.log)).

Raw data: [runners-2026-12-08](runners-2026-12-08/), and 7 rounds on a 4-vCPU cloud
VM ([vm-2026-12-08](vm-2026-12-08/raw.log)): short p50 3,044 to 792 us, p99 6,358 to
1,190 us, heavy -10% req/s.
