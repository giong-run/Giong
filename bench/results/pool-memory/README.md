# Receive buffer pool: resident memory

Why Gióng's HTTP server held 0.6-0.8 MB more resident memory than the same program on Tokio
(`giong` against `tokio-raw` in `bench/run.sh`, on x86_64 and on Linux arm64, see
[`../arm64`](../arm64/README.md)), and what this change does about it. Measured on a 4-vCPU
cloud VM (`machine.txt`), Linux 6.18, 2026-12-03: main at d5cdd1f (`giong-main`) against the
change (`giong`).

## Where the memory went

An io_uring worker lends receive buffers (16 KiB each, 512 per worker, reserved but not
resident until written) to the kernel through two buffer rings: one of whole buffers, which
single-shot receives and datagrams take one at a time, and a packed ring, which multishot
stream receives fill piece by piece. The kernel takes a ring's entries in order and every
buffer given back goes to the end, so every buffer that passes through a ring is written and
becomes resident, however few are in use at once.

With the pages of the pool mapping counted from `/proc/<pid>/pagemap` after the load of
`bench/run.sh` (one core, 50 connections; a temporary debug build of the same code printed the
pool's address, not part of this change):

| | main | change |
|---|---:|---:|
| ring of whole buffers | 104 buffers, 1 page each | 64 buffers, 1 page each |
| packed ring | 16 buffers, 4 pages each | 7 buffers, 4 pages each |
| pool pages resident | 168 (672 KiB) | 92 (368 KiB) |
| same at 200 connections | 444-454 pages | 302-304 pages |

1. **The ring of whole buffers kept its target on top of the buffers its readers held.** A
   saturated worker receives single-shot (`Driver::recv_once`, #583): each busy stream holds
   one whole buffer until its reader drops it. The ring's target grew to 64 for 50 streams
   (the kernel found it empty at 16 and 32), and the pool refilled it to 64 while up to 40 more
   were held: 104 distinct buffers cycled. The change counts the buffers readers hold against
   the target (`BufPool::goal`): the ring and its readers together stay within it, with at
   least a quarter of the target left in the ring for the next batch. If that runs out, the
   target doubles as before. The ring ran dry as often as on main (16 times at start-up in
   both, then never, counted with a temporary counter on `ENOBUFS`).
2. **The packed ring started with 16 buffers.** A batch takes 0 or 1 of them (each holds
   16 KiB of data), but the kernel writes each one to the end before it moves on, so all 16
   became resident: 256 KiB. It now starts with 4 and doubles when a batch needs more.
3. **The io_uring submission and completion queues** (1,024 and 4,096 entries) are written
   cyclically too, about 136 KiB per worker. A smaller default (`Builder::ring_entries`) cut
   about 150 KiB in a trial but changes a default that large servers depend on, so it is
   not part of this change.

## Results (`http-*/`, `bench/run.sh` method, medians)

`bench/run.sh` with `giong-main` added as a server; `memory` is the server's RSS after the
pipelined load. One core: 10 rounds of 5 s (two runs of 5); 200 connections: 3 rounds; two
cores (100 connections, two wrk threads): 5 rounds.

| | 1 core: main | change | Tokio | 200 conns: main | change | Tokio | 2 cores: main | change | Tokio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **memory (MB)** | 4.65 | **4.10** | 3.93 | 8.52 | **7.85** | 7.71 | 6.61 | **5.98** | 5.35 |
| json (req/s) | 142,215 | 143,718 | 141,012 | 157,062 | 152,708 | 155,091 | 283,018 | 287,399 | 292,941 |
| users (req/s) | 57,681 | 55,451 | 32,281 | 51,894 | 50,093 | 29,535 | 107,344 | 105,678 | 71,597 |
| compute?n=25 (req/s) | 4,919 | 5,194 | 5,022 | 4,838 | 5,072 | 4,818 | 9,518 | 10,195 | 9,492 |
| pipelined (req/s) | 1,448,962 | 1,429,496 | 1,477,150 | 1,481,886 | 1,477,938 | 1,409,123 | 2,663,220 | 2,843,191 | 3,088,705 |

The gap to Tokio goes from 0.72 to 0.17 MB on one core, 0.81 to 0.14 MB at 200 connections,
and 1.26 to 0.63 MB on two cores (two workers).

**Speed.** This VM moves by ±10% from run to run. In the tables `users` is lower with the
change in every configuration (−1.6% to −3.9%) and `compute` higher (+4.8% to +7.1%), though
neither handler touches the code that changed. `bench/run.sh` always runs `giong-main` first,
so the two may share a position effect. Measured in alternating pairs instead (`users-pairs.csv`,
main then change, `users` only, 5 s each): −0.8% at 50 connections (the change faster in 9 of
24 pairs) and −0.9% at 200 (6 of 12). That is within the noise, but it is the one number that
leans the wrong way.

**Instructions** (`instr-main.csv`, `instr-change.csv`, `scripts/instr.py measure`, 3 rounds
each): every row within 0.3%. io_uring udp-echo +10.0 per operation (+0.27%; a datagram's
buffer is counted out and back), tcp-echo −5.9, http1 −8.1, redis-get −8.0; epoll +2 at most.

## Linux arm64 (`arm64-*/`)

The same comparison on a GitHub `ubuntu-24.04-arm` runner (Neoverse-V3, 4 vCPUs), run by
`bench-arm64.yml` with main's `bench/giong` built beside this change's, 7 rounds of 5 s. This
runner is far quieter than the VM above (min and max within 1%).

| | 1 core: main | change | Tokio | 2 cores: main | change | Tokio |
|---|---:|---:|---:|---:|---:|---:|
| **memory (MB)** | 4.1 | **3.6** | 3.3 | 6.2 | **5.4** | 4.5 |
| json (req/s) | 190,972 | 190,990 | 193,121 | 394,373 | 394,487 | 406,948 |
| users (req/s) | 83,131 | 82,832 (−0.36%) | 69,242 | 166,678 | 166,265 (−0.25%) | 140,322 |
| compute?n=25 (req/s) | 7,782 | 7,799 | 7,825 | 15,597 | 15,607 | 15,608 |
| pipelined (req/s) | 1,819,798 | 1,826,735 | 1,813,808 | 3,637,312 | 3,648,001 | 3,739,589 |

`users` is 0.25-0.36% lower here too, with the ranges of main and the change barely touching
(1 core: 82,762-83,251 against 82,627-82,894). Taken with the paired runs above, a loss of
about 0.3% on `users` looks real; its cause is not found (instruction counts and `ENOBUFS`
are the same).

## Reproduce

```sh
# Build main's bench/giong in another worktree, add it to bench/run.sh's CMD and PORT tables
# as giong-main (port 3006), then:
SERVERS="giong-main giong tokio-raw" bench/run.sh 5 5
CONNS=200 SERVERS="giong-main giong tokio-raw" bench/run.sh 3 5
SERVER_CPU=2,3 LOAD_CPU=0,1 WRK_THREADS=2 CONNS=100 SERVERS="giong-main giong tokio-raw" bench/run.sh 5 5
```
