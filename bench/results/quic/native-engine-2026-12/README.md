# The native QUIC engine against quinn-proto, December 2026

Measured on 2026-12-25 in a 4 vCPU cloud VM (Xeon 2.1 GHz, Linux 6.18, Rust 1.100;
`env.txt` in each folder). `giong-quic` is the crate on quinn-proto, its default engine then;
`giong-native` is the same binary with `GIONG_QUIC_ENGINE=native`; `quinn` is quinn 0.11 on a
current-thread Tokio runtime. `before` is the native engine as it was in main (`07cb7bfa`), before
the changes listed in [`giong-quic/DESIGN.md`](../../../../giong-quic/DESIGN.md), section 6.

What these numbers are not: the longest soak there has been is two hours, 1 h 55 min on each
driver ([`soak/h3.txt`](soak/h3.txt): HTTP/3, 8.7 million requests on 1.9 million connections, none
failed, memory level), and there was no run on bare metal yet. The
tables that explain a difference (what each part of the controller is worth, two flows on one path,
where the time goes, memory while a transfer runs) are from when that part was written, not of the
engine as it is now; each says so.

## Loopback

```sh
OUT=results/quic/native-engine-2026-12/loopback WORKLOADS="rr bulk bulk3" \
  SERVERS="quinn quinn-copy giong-quic giong-quic-chunk giong-native giong-native-chunk" \
  bench/quic.sh 6 5   # delete raw.csv first: rounds are added to it
```

The quinn client (CPUs 1-3) against each server on CPU 0, the order of the servers rotated
from round to round. Median of 6 rounds, the lowest and the highest in brackets;
[`raw.csv`](loopback/raw.csv) has every round. The first three servers write each answer from a
slice, which copies it into the stream; the other three hand it over as `Bytes`, which does not.

| | quinn-copy | giong-quic | giong-native | quinn | giong-quic-chunk | giong-native-chunk |
|---|---|---|---|---|---|---|
| rr, req/s | 191.7k (171.0k-203.0k) | 198.4k (167.5k-214.2k) | 209.6k (194.3k-224.3k) | 183.1k (164.7k-205.8k) | 194.8k (177.6k-213.6k) | 207.9k (182.8k-221.7k) |
| rr, server µs a request | 5.11 (4.78-5.73) | 4.94 (4.55-5.81) | 4.34 (3.98-4.66) | 5.30 (4.76-5.94) | 4.98 (4.55-5.51) | 4.27 (4.03-4.88) |
| rr, p99 µs | 1,418 (1,227-1,504) | 1,362 (1,217-1,649) | 1,342 (1,228-1,460) | 1,518 (1,244-1,538) | 1,378 (1,236-1,457) | 1,363 (1,241-1,556) |
| bulk, Gbit/s | 4.88 (4.08-5.50) | 5.03 (4.83-5.74) | 6.03 (5.74-6.31) | 6.41 (5.82-7.27) | 7.15 (6.68-7.54) | 8.04 (7.35-8.78) |
| bulk, server ns a KiB | 1,682 (1,486-2,000) | 1,618 (1,406-1,686) | 1,353 (1,293-1,406) | 1,268 (1,122-1,398) | 1,136 (1,077-1,216) | 1,014 (926-1,098) |
| bulk, p99 ms | 135 (114-169) | 218 (153-237) | 150 (143-160) | 130 (117-141) | 134 (124-155) | 108 (97-130) |
| bulk3, Gbit/s | 4.98 (4.70-5.64) | 5.37 (4.80-5.72) | 5.74 (5.50-6.58) | 6.43 (5.61-7.43) | 7.13 (6.52-8.03) | 8.29 (7.89-8.94) |
| bulk3, server ns a KiB | 1,640 (1,453-1,730) | 1,514 (1,413-1,695) | 1,413 (1,236-1,474) | 1,267 (1,097-1,460) | 1,132 (1,010-1,246) | 978 (911-1,024) |
| bulk3, p99 ms | 108 (93-137) | 109 (101-138) | 96 (84-105) | 81 (76-99) | 80 (72-85) | 71 (65-80) |

`rr` is 128 requests at a time over 8 connections, each answered with 100 bytes. `bulk` is 4
connections downloading 16 MiB answers from 3 client threads: two of them share a thread,
which spreads the times. `bulk3` has one connection for each thread. The VM shares its processors
and their cache with others, so a round is up to a sixth off the median.

Like with like, round by round (median of the six ratios, the lowest and the highest in
brackets):

| | rr | bulk | bulk3 |
|---|---|---|---|
| giong-native to giong-quic, copied | 1.06 (0.99-1.16) | 1.17 (1.10-1.23) | 1.10 (1.04-1.20) |
| the same, not copied | 1.03 (0.99-1.11) | 1.12 (1.07-1.20) | 1.16 (1.02-1.28) |
| giong-native to quinn, not copied | 1.11 (1.05-1.16) | 1.25 (1.10-1.45) | 1.27 (1.17-1.45) |

An answer that is copied (`write_all` from a slice) costs a quarter to a third of the throughput
on this host, on every engine: against quinn's default, which does not copy, giong-native is 6%
slower in `bulk` and 11% in `bulk3` if it does. How much that is seems to depend on the host. The
day before, on another one of the same kind and with a somewhat earlier state of the native
engine, copied on both giong servers and not on quinn, `bulk` was 6.76 Gbit/s on quinn, 7.14 on
giong-quic and 8.05 on giong-native ([`raw-other-host.csv`](loopback/raw-other-host.csv)); no
engine was run both ways there.

## Simulated paths

```sh
# CPU, five times; delete cpu.csv first, rows are added to it
OUT=results/quic/native-engine-2026-12/path LABEL=after bench/quic-path.sh 0 1
bench/quic-goodput.py run bench/results/quic/native-engine-2026-12/path           # goodput
```

One transfer in memory, both ends without I/O on virtual time
([`path.rs`](../../../quic/src/bin/path.rs)), so that the engine alone is measured, and the
goodput of a seed does not depend on the machine. With quinn-proto on both sides it repeats
exactly; on the native engine it varies a little, as the packet numbers it leaves out are random.
`before` was run with the same tool, built on that engine (`BIN`, and for the CPU `LABEL=before
SENDERS=native`).

CPU a KiB without loss, in ns, median of 5 rounds on one core, `before` and now in turn
([`cpu.csv`](path/cpu.csv)); the other side is quinn-proto:

| path, round trip | sender: quinn-proto | native before | native | receiver: quinn-proto | native before | native |
|---|---|---|---|---|---|---|
| 10 Gbit/s, 1 ms | 1,015 | 1,857 | 956 | 639 | 585 | 523 |
| 100 Mbit/s, 100 ms | 1,640 | 4,636 | 1,533 | 1,295 | 1,370 | 1,122 |
| 1 Gbit/s, 100 ms | 1,720 | 10,408 | 1,558 | 1,166 | 1,112 | 1,039 |

Before, each ACK cost the sender a pass over everything in flight, so its CPU grew with the
window: six times quinn-proto's on the 1 Gbit/s path.

Goodput without loss is the same: 9,470 Mbit/s against 9,489, 87.2 against 87.4 and 670 against
673 with a native sender.

Goodput under random loss on a path of 100 Mbit/s and 50 ms, in Mbit/s, sender to receiver: CUBIC
on both engines; 32 MiB and 30 seeds at 0.1%, 100 seeds with 8 MiB at 1% and 4 MiB at 3% and 5%
([`goodput.csv`](path/goodput.csv)). In brackets the time of a transfer against quinn-proto on both
sides, seed by seed (geometric mean); ± is the standard error of the mean.

| loss | quinn-proto to quinn-proto | quinn-proto to native | native to quinn-proto | native to native | native before to quinn-proto |
|---|---|---|---|---|---|
| 0.1% | 13.77 ± 0.82 | 13.76 (x1.000 ± 0.000) | 15.68 (x0.873 ± 0.008) | 15.67 (x0.873 ± 0.008) | 13.89 ± 0.82 (x0.991 ± 0.008) |
| 1% | 3.12 ± 0.06 | 3.13 (x0.996 ± 0.001) | 3.36 (x0.930 ± 0.002) | 3.38 (x0.922 ± 0.002) | 2.95 ± 0.06 (x1.060 ± 0.002) |
| 3% | 1.63 ± 0.01 | 1.66 (x0.986 ± 0.001) | 1.62 (x1.007 ± 0.002) | 1.68 (x0.972 ± 0.002) | 1.48 ± 0.01 (x1.103 ± 0.003) |
| 5% | 1.22 ± 0.01 | 1.25 (x0.972 ± 0.002) | 1.16 (x1.055 ± 0.002) | 1.23 (x0.993 ± 0.002) | 1.06 ± 0.01 (x1.143 ± 0.002) |

Up to 1% loss the native engine is faster, 13% at 0.1% and 7% at 1%. At 3% it is 0.7% slower to a
quinn-proto receiver and 3% faster to its own, at 5% 5.5% slower and 0.7% faster. The more is lost
from there on, the more it falls behind ([below](#10-loss-and-more-and-short-round-trips)).

## Heavy loss: where the difference comes from

The same path and 100 seeds, measured when the controller was worked on
([`parts.csv`](heavy-loss/parts.csv); the variants were switches in a copy of the engines, not in
the repository; in this section `before` is the engine at that point, that of
[`loss.csv`](heavy-loss/loss.csv), whose rows say `after`: 7% behind quinn-proto at 3% loss and 14%
at 5%). Goodput in Mbit/s, the standard error of a paired difference is 0.006 or less:

| sender | 3% | 5% |
|---|---|---|
| quinn-proto | 1.63 | 1.22 |
| native, before | 1.53 | 1.06 |
| native with quinn-proto's CUBIC in it | 1.62 | 1.21 |
| quinn-proto with the native CUBIC in it | 1.54 | 1.06 |
| native, Reno-friendly window by time, not rounded up | 1.57 | 1.18 |
| quinn-proto, its window not rounded up | 1.58 | 1.18 |
| native NewReno | 1.24 | 0.86 |

All of it is the controller; loss detection, probe timeouts, pacing and retransmission are
level. At 5% (60 traces) both have a smoothed round trip of 50.2 ms, less than 0.5% of the time
with room in the window or after a probe timeout, and in flight what fits the window: 6.3
datagrams of 6.8 on quinn-proto, 5.5 of 6.0 on the native engine, with 4.1 and 3.7 reductions a
second, at 8.0 and 7.3 datagrams. quinn-proto's window is larger for two reasons:

- It grows by the time since the loss (RFC 8312), which runs on through the round trip of
  recovery, a fifth of the time here, and while the receiver holds ACKs back.
- It adds up, for every ACK, how far the window is behind the Reno-friendly one, and adds a
  whole datagram once the sum is one, so it is ahead of its own formula: 3% of the goodput.

Neither is in RFC 9438, and the native engine has taken over neither. What it lost where the
RFCs allow more, to a quinn-proto receiver:

| | 3% | 5% | |
|---|---|---|---|
| Reno-friendly window divided by the whole datagrams in it, which are all a sender can use | +3.8% | +6.0% | kept |
| a packet goes at once when the window is made smaller (RFC 9002, 7.3.2) | +0.3% | +1.0% | kept, but not into a queue |
| what is sent in the instant of the reduction ends recovery (the same) | +0.4% | +1.0% | kept; less on a real path |
| the two before together | +1.6% | +2.9% | |
| all three | +5.5% | +8.7% | |
| proportional rate reduction (RFC 9937) | +0.1% | +0.4% | not kept |
| a smaller datagram fills the window | +2.5% | +4.5% | not kept: 6% more packets for less |

The third is a matter of the clock. On the virtual one of `path`, what is sent for a loss leaves
at the very time the loss was found; the driver reads the clock again in between, unless a timer
found the loss. With sends 1 µs later in `path` (100 seeds) the native engine had 1.060 at 5%
before instead of 1.056, and has 1.148 as without; quinn-proto has 1.207 instead of 1.219. The
native engine is then 4.9% behind at 5% and 0.9% at 3%.

The receiver matters more: it held the ACK of an odd packet back for up to 25 ms, and at 5% a
packet was in flight for 56 ms on average. ACKs for every packet are worth 8.5% at 3% and 12.4%
at 5%. The native engine waits 1 ms for a second packet, for 16 packets after a hole in the data
of a stream. A hole in the packet numbers alone does not count, as both engines leave numbers out
on purpose: on a path that loses nothing, 1,000 requests one after another, each on a stream of its
own and answered after 5 ms, took 1,419 datagrams from the server with that for a sign (and 64
packets), and take 1,090 now, as before.

It costs ACKs where little is under way after a loss. 1,000 messages of 100 bytes on one stream,
20 ms of round trip, answers after 5 ms (a unit test; mean of 5 runs): datagrams the answering side
sends, and timers that fire on both sides.

| at a time | loss | before | with it |
|---|---|---|---|
| 1 | 0, 1%, 3% | 1,012, 1,081, 1,192; 0, 47, 123 timers | 1,011, 1,079, 1,194; 0, 46, 124 |
| 4 | 0, 1%, 3% | 507, 523, 551; 0, 10, 25 | 507, 526, 579; 0, 20, 77 |
| 16 | 0, 1%, 3% | 437, 463, 459; 0, 3, 8 | 437, 482, 503; 0, 30, 79 |

Why 16 packets and not more (100 seeds, against quinn-proto on both sides; the drops are those of
two quinn-proto senders on 5 Mbit/s, 20 ms and a queue of 20 ms, 408 ± 8 before):

| packets | quinn-proto to native, 3% and 5% | native to native, 3% and 5% | dropped |
|---|---|---|---|
| 16 | +1.6%, +2.8% | +2.2%, +0.1% | 424 ± 6 |
| 64 | +2.9%, +4.1% | +5.0%, +2.9% | 506 ± 18 |

At 5% to a quinn-proto receiver the native engine stays behind, by what the time-based window adds.
Before, 7 of 100 transfers at 5% and 3 at 3% ended with datagrams of 1,200 bytes, for losses in a
row that passed for a black hole; none does now. All end at 1,452: 4 to 5 of 100 at 5% would stay at
1,437 for good, after one lost probe of the largest size, if that size were not tried again.

**Two flows on one path** ([`share.txt`](heavy-loss/share.txt), 24 seeds, `path --rival`): what a
native sender gets of what it and a quinn-proto one get together, to quinn-proto receivers, mean
of both orders of starting, each ± 0.02 or less:

| path | before | with it |
|---|---|---|
| 100 Mbit/s, 50 ms, 3% loss | 0.48 | 0.50 |
| the same, 5% loss | 0.46 | 0.48 |
| 20 Mbit/s, 50 ms, queue of 5 ms, no random loss | 0.51 | 0.52 |
| the same, queue of 50 ms | 0.58 | 0.58 |
| 5 Mbit/s, 20 ms, queue of 20 ms | 0.49 | 0.48 |

What two flows had dropped on that last path, of about 17,000 datagrams, where they fill the link
in every case (mean of both orders; standard error 10 or less):

| senders | quinn-proto receivers: before | with it | native receivers: before | with it |
|---|---|---|---|---|
| quinn-proto, quinn-proto | 416 | 416 | 408 | 424 |
| quinn-proto, native | 411 | 396 | 393 | **440** |
| native, native | 391 | 412 | 371 | 367 |

One of each to native receivers has more dropped than before: 481 if quinn-proto began, 395
before; 398 against 391 if the native engine did. The ACKs that come sooner after a loss do it,
likely, though not tested, because quinn-proto's window grows with the number of ACKs (above). The
packet that goes at once after a reduction had raised the 391 to 470, which is why it stays back
where there is a queue. On 20 Mbit/s with a queue of 5 ms, too short to tell, one native flow has
68 ± 5 dropped, 70 ± 4 before and 84 ± 1 on quinn-proto.

Without random loss, 16 MiB on the same path to a quinn-proto receiver take as many instructions as
before (callgrind, both ends and the tool: 507 M against 501 M, 6 M of them for the tool's second
flow), to a native one 479 M against 482 M, and arrive within 0.2% of the same time.

## 10% loss and more, and short round trips

1 MiB at 1 Gbit/s with a queue of 50 ms, 40 seeds, goodput in Mbit/s and the time against
quinn-proto on both sides, as above:

| round trip, loss | quinn-proto to quinn-proto | native to quinn-proto | native to native | time to quinn-proto | time to native | before, to quinn-proto | before, to native |
|---|---|---|---|---|---|---|---|
| 2 ms, 5% | 31.44 | 28.39 | 30.60 | x1.12 ± 0.03 | x1.03 ± 0.03 | x1.20 ± 0.03 | x1.18 ± 0.03 |
| 2 ms, 10% | 15.94 | 9.58 | 12.50 | x1.69 ± 0.05 | x1.29 ± 0.04 | x1.77 ± 0.05 | x1.77 ± 0.05 |
| 2 ms, 20% | 6.91 | 2.32 | 3.25 | x2.97 ± 0.06 | x2.13 ± 0.05 | x3.35 ± 0.09 | x3.31 ± 0.08 |
| 2 ms, 30% | 2.96 | 0.90 | 1.07 | x3.23 ± 0.14 | x2.71 ± 0.11 | x4.13 ± 0.17 | x4.14 ± 0.16 |
| 10 ms, 5% | 6.91 | 6.55 | 6.98 | x1.06 ± 0.02 | x0.99 ± 0.01 | x1.14 ± 0.01 | x1.14 ± 0.01 |
| 10 ms, 10% | 4.16 | 3.23 | 3.71 | x1.30 ± 0.02 | x1.12 ± 0.01 | x1.38 ± 0.02 | x1.38 ± 0.02 |
| 10 ms, 20% | 2.25 | 1.22 | 1.55 | x1.85 ± 0.03 | x1.46 ± 0.02 | x2.03 ± 0.02 | x2.01 ± 0.02 |
| 10 ms, 30% | 1.21 | 0.56 | 0.67 | x2.10 ± 0.07 | x1.77 ± 0.06 | x2.62 ± 0.08 | x2.68 ± 0.10 |
| 50 ms, 5% | 1.40 | 1.40 | 1.42 | x1.01 ± 0.02 | x0.99 ± 0.01 | x1.10 ± 0.01 | x1.10 ± 0.01 |
| 50 ms, 10% | 0.88 | 0.77 | 0.84 | x1.15 ± 0.01 | x1.06 ± 0.01 | x1.21 ± 0.01 | x1.21 ± 0.01 |
| 50 ms, 20% | 0.51 | 0.37 | 0.42 | x1.39 ± 0.01 | x1.23 ± 0.02 | x1.49 ± 0.01 | x1.50 ± 0.02 |
| 50 ms, 30% | 0.32 | 0.20 | 0.21 | x1.59 ± 0.02 | x1.47 ± 0.02 | x1.88 ± 0.03 | x1.87 ± 0.03 |

quinn-proto to quinn-proto lost one connection of 40 at 2 ms and 30%, which is left out.

quinn-proto is ahead from 5% on where the round trip is short, and from 10% on everywhere, most of
all at 2 ms. That is mostly the price of its window that grows with time, also while nothing can be
sent, which RFC 9438 does not have. And at 20% 8 or 9 of 40 native transfers to quinn-proto, at 30%
14 to 20, end with datagrams of 1,200 bytes, after losses in a row that pass for a black hole; of
quinn-proto's own it is one, in one set. `before` was slower on every one of these paths, to its own
receiver most of all, as it held ACKs back after a loss
([`before/goodput.csv`](path/before/goodput.csv)).

Answers on a connection that is kept, 50 ms, 20 Mbit/s, a quinn-proto client that asks 100 ms after
the answer before ([`fetches.csv`](path/fetches.csv), 40 seeds, the first 19 answers after the one
with the handshake): mean and 95th percentile in ms, and the time as above. Connections that were
lost are left out: with a native sender 1 of 40 (100 kB, 20%) and 3 of 40 (100 kB, 30%), with
quinn-proto 1 of 40 (10 kB, 30%).

| answer, loss | quinn-proto | native | time | time before |
|---|---|---|---|---|
| 1 kB, 1% | 54, 50 | 56, 51 | x1.03 ± 0.01 | x1.02 ± 0.01 |
| 1 kB, 5% | 68, 185 | 64, 190 | x0.95 ± 0.03 | x0.97 ± 0.03 |
| 1 kB, 10% | 88, 303 | 81, 212 | x0.93 ± 0.03 | x0.94 ± 0.03 |
| 1 kB, 20% | 150, 462 | 181, 390 | x1.01 ± 0.10 | x0.97 ± 0.06 |
| 1 kB, 30% | 386, 1,370 | 447, 904 | x0.88 ± 0.09 | x0.79 ± 0.06 |
| 10 kB, 1% | 64, 104 | 62, 104 | x0.96 ± 0.02 | x1.08 ± 0.03 |
| 10 kB, 5% | 107, 234 | 116, 230 | x1.08 ± 0.03 | x1.19 ± 0.02 |
| 10 kB, 10% | 150, 292 | 187, 356 | x1.24 ± 0.03 | x1.28 ± 0.03 |
| 10 kB, 20% | 334, 658 | 394, 742 | x1.20 ± 0.05 | x1.16 ± 0.06 |
| 10 kB, 30% | 729, 1,797 | 770, 1,677 | x1.01 ± 0.04 | x1.18 ± 0.06 |
| 100 kB, 1% | 251, 410 | 263, 459 | x1.04 ± 0.01 | x1.16 ± 0.02 |
| 100 kB, 5% | 646, 921 | 741, 1,128 | x1.15 ± 0.01 | x1.26 ± 0.01 |
| 100 kB, 10% | 1,001, 1,402 | 1,236, 1,803 | x1.23 ± 0.01 | x1.32 ± 0.01 |
| 100 kB, 20% | 1,753, 2,456 | 2,446, 3,310 | x1.40 ± 0.01 | x1.49 ± 0.01 |
| 100 kB, 30% | 2,939, 4,771 | 4,360, 6,259 | x1.49 ± 0.03 | x1.73 ± 0.03 |

Answers of 1 kB take 3% longer at 1% loss and are level or faster above. Of 10 kB they are 4% faster
at 1%, and up to 24% slower above. Those of 100 kB are slower at every rate, the more the more is
lost. At 20 and 30% the mean of 1 kB hangs on a few very late answers (native up to 18 and 40 s,
quinn-proto 2.3 and 16 s): with 40 seeds the difference of the means, 32 ± 36 and 60 ± 76 ms, is
within the error.

How often such a connection is lost, over 600 seeds each ([`lost.txt`](path/lost.txt), sender to
receiver, which is the client):

| answer, loss | quinn-proto to quinn-proto | native to quinn-proto | quinn-proto to native | native to native |
|---|---|---|---|---|
| 10 kB, 30% | 7 | 10 | 1 | 0 |
| 100 kB, 30% | 8 | 13 | 10 | 4 |

At 20% it was one of 4,800, with quinn-proto on both sides. The one followed packet by packet
(native to quinn-proto, 100 kB, 30%, seed 2) ended at the client: its request was lost, its probes
ask only for an acknowledgement and do not carry the request again, and two of them, 8 and 16 s
apart after a slow handshake, took it to the idle timeout of 30 s.

Large answers one after the other over 200 ms and 200 Mbit/s with a queue of 100 ms, 19 answers
after the first, 24 seeds, mean time of one in ms:

| answer, loss | quinn-proto | native | time | native to native, time | before |
|---|---|---|---|---|---|
| 1 MB, 0.03% | 623 | 586 | x0.92 ± 0.02 | x0.93 ± 0.02 | x0.98 ± 0.01 |
| 1 MB, 0.1% | 1,628 | 1,488 | x0.89 ± 0.02 | x0.89 ± 0.02 | x0.92 ± 0.01 |
| 3 MB, 0.03% | 1,752 | 1,688 | x0.95 ± 0.02 | x0.95 ± 0.02 | x0.95 ± 0.01 |
| 3 MB, 0.1% | 5,753 | 5,547 | x0.96 ± 0.00 | x0.96 ± 0.00 | x0.99 ± 0.01 |

**Where the time goes** (when this part was written). With 2 ms and 20% loss both links are empty
for 49% of the time until the sender's timer fires and for 31% until the receiver's delayed
acknowledgement (55 and 27% before; quinn-proto 41 and 26%). A probe timeout on that path is 28 ms,
of which 25 are the peer's max_ack_delay (RFC 9002, 6.2.1). quinn-proto needs fewer of them because
its window grows with time, also in these pauses.

**What would close the gap, and was not done.** A minimum window of 4
datagrams where RFC 9002 recommends 2: 1.09, 1.19, 1.41 and 1.53 times
quinn-proto's time at 2 ms and 5, 10, 20 and 30%, 1.02 to 1.07 at 10 ms, 0.88
to 0.98 at 50 ms (30 seeds); what it does to other connections was not
measured. A max_ack_delay of 5 ms, native on both ends: 0.87 to 0.99 at 2 ms,
1.07 to 1.15 at 10 ms, 1.06 to 1.19 at 50 ms, at 10 to 30%; the
acknowledgements it adds were not counted.

## A server behind a slow interface

```sh
cp bench/results/quic/native-engine-2026-12/full-socket/net.rs giong-quic/examples/full_socket.rs
cargo build --release -p giong-quic --features unstable-native-quic --example full_socket
sudo WORKERS=4 python3 bench/results/quic/native-engine-2026-12/full-socket/run.py \
  target/release/examples/full_socket quinn small 50   # quinn or native; small, mid3 or mid20; Mbit/s
```

The server's interface, a veth into another network namespace, sends 50 Mbit/s (or 10, or 200) and
drops nothing, so that its sockets, one a worker, are full most of the time. For 12 s there are

- `small`: 20 downloads, and from the third second on a client that asks for 100 bytes again and
  again;
- `mid20` and `mid3`: 20 or 3 downloads with 100 ms on the way, and from the fourth second on six
  new clients, one a second, that ask for 1 MB each.

`main` is `56d46ea7`, on which each batch waited for the socket in a task of its own. Medians, the
lowest and the highest round in brackets; the order of the versions, engines and scenarios was
rotated and turned round from round to round ([`raw.txt`](full-socket/raw.txt),
[`env.txt`](full-socket/env.txt)). The times of an answer are counted from when its client is
connected.

Four workers, 5 rounds at 50 Mbit/s (10 of `mid3`) and 4 at 200 and at 10:

| Mbit/s | | engine | | answer, median ms | answer, longest ms | longest connect, ms | packets declared lost | downloads, MB |
|---|---|---|---|---|---|---|---|---|
| 50 | small | quinn-proto | main | 122 (119-126) | 759 (441-1,803) | 128 (120-5,546) | 1,272 (1,159-1,340) | 71.1 (71.0-71.1) |
| 50 | small | quinn-proto | this | 11 (10-11) | 36 (33-42) | 35 (30-37) | 0 (0-0) | 71.1 (71.1-71.1) |
| 50 | small | native | main | 113 (109-114) | 575 (299-665) | 114 (107-117) | 1,322 (1,152-1,340) | 71.1 (71.0-71.1) |
| 50 | small | native | this | 12 (11-18) | 41 (18-42) | 34 (32-37) | 0 (0-0) | 71.1 (71.1-71.2) |
| 50 | mid20 | quinn-proto | main | 1,406 (1,349-1,601) | 2,072 (1,473-4,513) | 203 (177-941) | 3,563 (2,968-3,745) | 58.4 (58.2-59.8) |
| 50 | mid20 | quinn-proto | this | 940 (927-945) | 944 (939-1,122) | 128 (114-141) | 0 (0-0) | 63.4 (63.4-63.4) |
| 50 | mid20 | native | main | 1,779 (1,428-2,417) | 4,617 (2,066-7,002) | 287 (173-768) | 2,906 (2,588-3,011) | 59.6 (59.2-60.2) |
| 50 | mid20 | native | this | 961 (941-970) | 999 (951-1,146) | 126 (117-134) | 0 (0-0) | 63.4 (63.4-63.4) |
| 50 | mid3 | quinn-proto | main | 884 (821-1,007) | 946 (920-1,215) | 110 (103-181) | 1,734 (1,650-2,295) | 50.5 (45.4-57.7) |
| 50 | mid3 | quinn-proto | this | 869 (798-1,223) | 1,040 (804-1,346) | 139 (107-200) | 0 (0-0) | 62.0 (62.0-62.0) |
| 50 | mid3 | native | main | 865 (831-917) | 910 (842-1,056) | 107 (103-407) | 1,785 (607-2,205) | 52.9 (47.2-57.2) |
| 50 | mid3 | native | this | 860 (795-910) | 904 (813-989) | 115 (107-126) | 0 (0-0) | 62.0 (62.0-62.0) |
| 200 | small | quinn-proto | main | 31 (30-31) | 252 (163-345) | 32 (31-5,058) | 1,868 (1,729-1,889) | 284.6 (284.5-284.9) |
| 200 | small | quinn-proto | this | 12 (6-17) | 28 (17-70) | 21 (19-31) | 0 (0-10) | 284.5 (284.2-284.8) |
| 200 | mid3 | quinn-proto | main | 781 (776-787) | 809 (798-878) | 109 (104-116) | 580 (212-636) | 236.2 (228.7-238.0) |
| 200 | mid3 | quinn-proto | this | 783 (778-826) | 846 (842-887) | 114 (110-119) | 16 (8-36) | 260.4 (259.5-260.7) |
| 10 | small | quinn-proto | main | 617 (597-1,798) | 2,272 (1,798-4,436) | 1,428 (578-6,192) | 1,308 (1,253-1,357) | 13.9 (13.8-14.0) |
| 10 | small | quinn-proto | this | 81 (66-85) | 120 (93-122) | 332 (101-591) | 0 (0-0) | 14.1 (14.1-14.1) |
| 10 | mid3 | quinn-proto | main | 4,218 (3,761-8,068) | 8,794 (6,089-11,034) | 455 (378-1,905) | 1,518 (1,351-1,731) | 7.8 (7.5-10.2) |
| 10 | mid3 | quinn-proto | this | 2,448 (1,870-3,481) | 3,252 (3,025-5,190) | 279 (234-300) | 0 (0-0) | 7.8 (7.8-8.0) |

One worker, 5 rounds at 50 Mbit/s and 4 at 200 and at 10:

| Mbit/s | | engine | | answer, median ms | answer, longest ms | longest connect, ms | packets declared lost | downloads, MB |
|---|---|---|---|---|---|---|---|---|
| 50 | small | quinn-proto | main | 263 (123-1,271) | 3,665 (1,855-5,429) | 33 (32-9,454) | 2,209 (1,749-2,213) | 70.9 (70.8-71.0) |
| 50 | small | quinn-proto | this | 4 (3-4) | 7 (7-12) | 32 (30-36) | 0 (0-0) | 71.0 (70.9-71.0) |
| 50 | small | native | main | 31 (31-31) | 530 (204-1,808) | 3,057 (1,032-3,060) | 2,478 (2,346-2,518) | 71.0 (71.0-71.0) |
| 50 | small | native | this | 3 (3-4) | 6 (5-12) | 33 (31-38) | 0 (0-0) | 71.1 (71.1-71.1) |
| 50 | mid20 | quinn-proto | main | 1,148 (984-2,579) | 3,149 (2,498-5,959) | 132 (131-144) | 1,648 (1,428-1,779) | 58.6 (58.2-59.9) |
| 50 | mid20 | quinn-proto | this | 793 (791-797) | 800 (795-809) | 107 (106-107) | 0 (0-0) | 63.4 (63.4-63.4) |
| 50 | mid20 | native | main | 2,622 (1,624-3,331) | 4,399 (2,081-6,614) | 131 (129-161) | 1,168 (1,071-1,531) | 61.9 (59.2-62.3) |
| 50 | mid20 | native | this | 811 (810-811) | 813 (811-850) | 107 (106-110) | 0 (0-0) | 63.4 (63.4-63.5) |
| 50 | mid3 | quinn-proto | main | 814 (797-821) | 883 (817-894) | 104 (104-104) | 1,276 (1,213-1,344) | 39.1 (34.9-40.3) |
| 50 | mid3 | quinn-proto | this | 797 (796-797) | 800 (799-801) | 106 (106-108) | 0 (0-0) | 62.0 (62.0-62.0) |
| 50 | mid3 | native | main | 787 (780-793) | 862 (850-883) | 104 (103-104) | 1,340 (1,256-1,370) | 38.9 (36.5-40.1) |
| 50 | mid3 | native | this | 810 (809-811) | 812 (811-814) | 106 (106-108) | 0 (0-0) | 62.0 (61.9-62.0) |
| 200 | small | quinn-proto | main | 50 (50-63) | 239 (219-252) | 3,080 (1,066-5,062) | 11,779 (10,995-12,402) | 283.5 (281.3-283.9) |
| 200 | small | quinn-proto | this | 4 (3-4) | 6 (6-9) | 24 (21-26) | 0 (0-0) | 284.6 (284.2-284.9) |
| 200 | mid3 | quinn-proto | main | 770 (768-772) | 814 (801-1,126) | 105 (104-107) | 630 (627-752) | 218.3 (206.5-226.6) |
| 200 | mid3 | quinn-proto | this | 776 (775-777) | 780 (779-783) | 107 (106-107) | 0 (0-0) | 260.6 (260.6-260.8) |
| 10 | small | quinn-proto | main | 2,444 (374-4,514) | 4,278 (3,965-4,591) | 4,716 (157-9,421) | 660 (646-675) | 14.1 (14.0-14.1) |
| 10 | small | quinn-proto | this | 32 (31-33) | 38 (37-39) | 102 (97-115) | 0 (0-0) | 14.1 (14.1-14.1) |
| 10 | mid3 | quinn-proto | main | 3,918 (3,502-4,391) | 8,108 (7,288-8,344) | 928 (255-1,477) | 950 (827-990) | 7.8 (7.4-7.9) |
| 10 | mid3 | quinn-proto | this | 2,222 (2,219-2,226) | 2,864 (2,829-2,902) | 132 (130-132) | 0 (0-0) | 7.8 (7.8-7.8) |

One worker that does something else for 3 ms of each pass (`BUSY=3000`), 5 rounds:

| Mbit/s | | engine | | answer, median ms | answer, longest ms | longest connect, ms | packets declared lost | downloads, MB |
|---|---|---|---|---|---|---|---|---|
| 50 | small | quinn-proto | main | 140 (54-143) | 356 (202-509) | 39 (33-1,096) | 5,639 (5,499-5,731) | 65.9 (63.7-70.6) |
| 50 | small | quinn-proto | this | 31 (30-37) | 53 (47-54) | 40 (36-42) | 0 (0-0) | 70.9 (70.9-70.9) |
| 50 | small | native | main | 54 (47-106) | 154 (147-190) | 35 (33-1,035) | 4,764 (4,525-4,910) | 65.6 (64.5-67.0) |
| 50 | small | native | this | 22 (18-37) | 52 (32-53) | 38 (34-47) | 0 (0-0) | 70.9 (70.8-71.0) |
| 50 | mid3 | quinn-proto | main | 872 (869-879) | 899 (881-953) | 109 (108-117) | 1,361 (1,250-1,455) | 41.4 (40.6-42.6) |
| 50 | mid3 | quinn-proto | this | 943 (939-1,046) | 1,002 (946-1,057) | 126 (121-138) | 0 (0-0) | 61.7 (61.7-61.7) |
| 50 | mid3 | native | main | 864 (848-891) | 918 (879-937) | 115 (110-123) | 1,343 (1,189-1,459) | 43.2 (39.3-45.0) |
| 50 | mid3 | native | this | 1,023 (922-1,029) | 1,039 (925-1,060) | 137 (121-147) | 0 (0-0) | 61.7 (61.7-61.8) |
| 200 | small | quinn-proto | main | 27 (26-28) | 31 (28-36) | 25 (23-30) | 18,545 (18,324-18,723) | 255.4 (252.3-256.3) |
| 200 | small | quinn-proto | this | 25 (23-30) | 37 (35-42) | 40 (34-49) | 0 (0-0) | 272.7 (262.5-281.0) |
| 200 | small | native | main | 27 (25-28) | 41 (38-43) | 28 (12-114) | 14,850 (14,227-15,346) | 214.6 (203.3-223.6) |
| 200 | small | native | this | 25 (24-28) | 34 (33-37) | 34 (15-36) | 0 (0-0) | 268.7 (264.6-272.3) |
| 200 | mid3 | quinn-proto | main | 1,000 (994-1,016) | 1,013 (1,002-1,020) | 126 (114-129) | 777 (607-1,235) | 162.1 (158.1-200.2) |
| 200 | mid3 | quinn-proto | this | 905 (898-917) | 921 (912-946) | 124 (123-133) | 0 (0-0) | 239.6 (235.1-245.1) |
| 200 | mid3 | native | main | 880 (871-885) | 903 (884-922) | 120 (119-124) | 307 (190-325) | 210.4 (209.8-217.2) |
| 200 | mid3 | native | this | 881 (876-887) | 893 (886-910) | 124 (122-127) | 0 (0-0) | 244.8 (243.3-245.7) |

What is slower: some of `mid3`, where an answer of 1 MB beside 3 downloads needs eight round trips.
On `main` the false losses keep those downloads at 63 to 85% of what they get now at 50 Mbit/s, so
that the interface's queue is often empty. They fill it now, and what the sockets hold is on each
round trip.
Without `BUSY` the medians are 2 and 6 ms of about 780 longer at 200 Mbit/s and 23 ms with one
worker of the native engine at 50; the other five pairs are faster than on `main`. With four workers
at 50 Mbit/s the longest answer on the default engine is 1.04 s here instead of 0.95 and the
longest connect 139 ms instead of 110; in 12 more rounds of that pair (at the end of `raw.txt`) they
were 0.91 instead of 0.97 s and 122 instead of 125 ms, so that is the spread of the rounds.

A worker that is away for 3 ms at a time needs more in its sockets: at 50 Mbit/s the answer takes
0.94 s instead of 0.87 on the default engine and 1.02 instead of 0.86 on the native one, and the
longest connect 126 and 137 ms instead of 109 and 115, while the downloads get 1.4 to 1.5 times as
much. At 200 Mbit/s that worker's longest small answer is 37 ms instead of 31 on the default engine,
and the longest connect 40 ms instead of 25, and 34 instead of 28 on the native one.

With four workers at 200 Mbit/s up to 36 packets a run are still declared lost. The veth hands what
different CPUs send to different queues, and they overtake each other there: with the server on one
CPU there were none in 8 runs (not in `raw.txt`).

### A rate that changes

`rates.py` gives the interface another rate every 20 s and starts another number of downloads with
it: 17 minutes on each engine and each driver, `main` and `this` beside each other with the same
phases ([`rates.txt`](full-socket/rates.txt)). `main` / `this`, over all phases of the same rate and
number of downloads; the longest is the longest of all of them.

| Mbit/s | downloads | phases | 100 bytes, median ms | longest ms | longest connect, ms | 1 MB, longest ms |
|---|---|---|---|---|---|---|
| 5 | 1 | 10 | 284 / 15 | 3,163 / 753 | 638 / 760 | 12,214 / 6,937 |
| 5 | 3 | 6 | 568 / 70 | 3,484 / 966 | 7,672 / 1,662 | - |
| 5 | 20 | 9 | 1,158 / 271 | 7,975 / 2,260 | 14,742 / 1,960 | - / 13,657 |
| 20 | 1 | 15 | 68 / 5 | 905 / 166 | 150 / 78 | 2,797 / 986 |
| 20 | 3 | 10 | 127 / 15 | 693 / 152 | 1,247 / 134 | 6,374 / 854 |
| 20 | 20 | 5 | 280 / 39 | 5,369 / 96 | 1,608 / 80 | 13,486 / 9,008 |
| 50 | 1 | 8 | 28 / 14 | 253 / 52 | 32 / 31 | 462 / 381 |
| 50 | 3 | 19 | 56 / 7 | 787 / 87 | 106 / 53 | 1,755 / 739 |
| 50 | 20 | 9 | 114 / 16 | 1,456 / 92 | 5,235 / 58 | 6,545 / 2,262 |
| 100 | 1 | 10 | 14 / 3 | 163 / 30 | 16 / 16 | 366 / 185 |
| 100 | 3 | 8 | 34 / 7 | 272 / 78 | 136 / 20 | 1,495 / 242 |
| 100 | 20 | 17 | 61 / 8 | 3,461 / 75 | 5,142 / 116 | 3,433 / 318 |
| 200 | 1 | 16 | 7 / 3 | 127 / 11 | 32 / 11 | 381 / 90 |
| 200 | 3 | 10 | 14 / 5 | 259 / 67 | 20 / 20 | 392 / 125 |
| 200 | 20 | 8 | 28 / 9 | 372 / 32 | 13,095 / 30 | 1,422 / 198 |

In the 156 phases with downloads in which both answered, the median small answer was faster in 151,
the same in one and 1 to 5 ms slower in 4; in 4 more, with 20 downloads, `main` answered none. Of
the medians in the table none is worse. The longest connect at 5 Mbit/s beside one download is: 760
ms instead of 638. 142,502 of 16.4 million packets were declared lost on `main`, and 16 of 16.2
million now. What failed, 5 answers of 1 MB on `main` and 6 now, did so at 5 Mbit/s beside 20
downloads, where the share of one is too little for 1 MB in the 20 s of a phase.

### Connections that take turns

With `FAIR=1` the interface keeps a queue for each connection and takes turns between them, as
fq_codel does, the default of most distributions (it needs `tc`; this kernel has no fq_codel, so it
is HTB with 64 classes). Four workers, 50 Mbit/s, 5 rounds ([`turns.txt`](full-socket/turns.txt)):

| | engine | | answer, median ms | answer, longest ms | longest connect, ms | packets declared lost | downloads, MB |
|---|---|---|---|---|---|---|---|
| small, 60 downloads | quinn-proto | main | 375 (165-7,940) | 6,542 (3,792-7,940) | 12,177 (5,599-12,347) | 2,303 (2,193-2,476) | 70.8 (70.7-70.8) |
| small, 60 downloads | quinn-proto | this | 12 (10-16) | 51 (29-56) | 258 (232-288) | 0 (0-0) | 71.0 (70.9-71.0) |
| small, 60 downloads | native | main | 82 (25-321) | 1,752 (564-5,945) | 12,108 (11,006-12,286) | 3,217 (2,903-3,404) | 70.9 (70.8-70.9) |
| small, 60 downloads | native | this | 11 (10-14) | 35 (25-84) | 257 (191-287) | 0 (0-0) | 71.2 (71.2-71.3) |
| small | quinn-proto | main | 112 (1-341) | 1,238 (246-3,761) | 133 (58-338) | 1,215 (1,181-1,485) | 71.1 (71.0-71.1) |
| small | quinn-proto | this | 7 (5-11) | 31 (16-42) | 52 (10-80) | 0 (0-0) | 71.1 (71.1-71.1) |
| small | native | main | 4 (0-7) | 514 (226-951) | 84 (54-1,011) | 1,521 (1,335-1,697) | 71.1 (71.0-71.1) |
| small | native | this | 5 (4-9) | 21 (11-40) | 78 (28-139) | 0 (0-0) | 71.1 (71.1-71.2) |
| mid3 | quinn-proto | main | 953 (866-964) | 979 (920-2,714) | 104 (104-105) | 1,782 (1,581-2,172) | 49.1 (43.8-55.4) |
| mid3 | quinn-proto | this | 842 (809-876) | 876 (862-935) | 106 (104-110) | 0 (0-0) | 62.0 (62.0-62.0) |
| mid3 | native | main | 967 (839-991) | 1,018 (849-1,146) | 104 (103-409) | 1,518 (914-1,813) | 50.8 (40.1-55.1) |
| mid3 | native | this | 934 (888-946) | 982 (974-1,200) | 106 (103-119) | 0 (0-0) | 62.0 (62.0-62.0) |

Such an interface does not make a small answer wait behind the downloads of others, but the server's
own socket did, on either engine. The native engine's median is 5 ms instead of 4 beside 20 downloads,
within the spread of its rounds, and its longest answer 21 ms instead of 514.

### Short answers past what waits

2026-12-29, `base` / `fix`: commit `b482779c` and the one after it, on which a short answer does not
wait behind the batch that waits for room and one socket that is empty now and then no longer has all
of them hold twice as much. The first run on [two machines](../two-machines-2026-12/README.md) had
shown both. `busy` is `BUSY=3000`; medians of 4 rounds, 14 where it says so, the lowest and highest in
brackets ([`short-answers.txt`](full-socket/short-answers.txt)).

| | Mbit/s | workers | engine | answer, median ms | answer, longest ms | longest connect, ms |
|---|---|---|---|---|---|---|
| small | 50 | 1 | quinn-proto | 4 (4-4) / 3 (3-3) | 7 (6-7) / 5 (5-6) | 40 (32-57) / 40 (34-46) |
| small | 50 | 1 | native | 3 (3-3) / 3 (3-3) | 6 (5-6) / 4 (4-4) | 40 (34-47) / 32 (31-40) |
| small | 50 | 4 | quinn-proto | 11 (7-16) / 4 (4-4) | 40 (17-48) / 12 (9-25) | 68 (50-89) / 56 (42-70) |
| small | 50 | 4 | native | 10 (8-11) / 4 (4-4) | 16 (15-22) / 12 (10-12) | 70 (64-75) / 52 (43-72) |
| small | 200 | 4 | quinn-proto | 9 (8-9) / 3 (2-4) | 17 (10-41) / 6 (5-7) | 56 (46-82) / 26 (19-30) |
| small | 200 | 4 | native | 17 (16-28) / 2 (2-3) | 51 (26-74) / 5 (3-6) | 66 (27-73) / 24 (15-43) |
| small | 200 | 1, busy | quinn-proto | 25 (25-26) / 20 (19-21) | 40 (36-44) / 29 (27-31) | 42 (22-42) / 40 (38-42) |
| small | 200 | 1, busy | native | 26 (24-28) / 20 (18-21) | 38 (35-41) / 31 (30-32) | 32 (26-39) / 36 (35-38) |
| small | 200 | 4, busy | quinn-proto | 67 (66-67) / 42 (42-42) | 98 (98-99) / 53 (49-59) | 52 (36-70) / 38 (34-41) |
| small | 200 | 4, busy | native | 66 (65-66) / 42 (36-43) | 101 (101-103) / 52 (48-70) | 56 (36-90) / 34 (27-37) |
| mid20 | 50 | 1 | quinn-proto | 798 (796-799) / 805 (804-806) | 808 (798-813) / 808 (806-809) | 106 (106-108) / 107 (107-110) |
| mid20 | 50 | 1 | native | 809 (809-812) / 796 (796-797) | 812 (812-814) / 798 (798-801) | 107 (106-107) / 106 (106-109) |
| mid20 | 50 | 4 | quinn-proto | 940 (933-960) / 934 (934-937) | 962 (940-1,188) / 943 (941-946) | 126 (122-159) / 111 (110-114) |
| mid20 | 50 | 4 | native | 962 (955-962) / 932 (931-971) | 978 (966-1,104) / 936 (935-1,207) | 132 (126-134) / 116 (114-136) |
| mid20 (14) | 200 | 4 | quinn-proto | 901 (846-1,014) / 852 (808-921) | 1,034 (880-2,511) / 884 (820-3,669) | 133 (122-150) / 118 (114-123) |
| mid20 | 200 | 4 | native | 856 (846-858) / 820 (793-848) | 863 (856-939) / 844 (801-870) | 123 (119-133) / 114 (113-120) |
| mid20 | 200 | 1, busy | quinn-proto | 910 (905-918) / 908 (892-926) | 954 (929-961) / 953 (901-1,014) | 136 (134-139) / 136 (135-140) |
| mid20 | 200 | 1, busy | native | 880 (878-891) / 882 (873-887) | 906 (891-917) / 895 (890-904) | 134 (132-137) / 135 (129-136) |
| mid20 | 200 | 4, busy | quinn-proto | 1,234 (1,227-1,246) / 1,190 (1,151-1,212) | 1,268 (1,261-1,328) / 1,237 (1,211-1,260) | 176 (163-195) / 161 (141-164) |
| mid20 | 200 | 4, busy | native | 1,188 (1,180-1,240) / 1,166 (1,159-1,190) | 1,248 (1,189-1,297) / 1,212 (1,196-1,246) | 174 (165-188) / 161 (152-163) |
| mid3 (14) | 50 | 4 | quinn-proto | 828 (804-1,078) / 840 (803-883) | 852 (808-1,408) / 863 (815-893) | 114 (110-194) / 110 (108-114) |
| mid3 | 50 | 4 | native | 838 (799-888) / 826 (821-829) | 853 (805-892) / 834 (825-836) | 110 (107-114) / 110 (106-110) |

The downloads got the same within the spread of the rounds, 1.1% at most. What is slower: `mid20` at
50 Mbit/s with one worker on quinn-proto by 7 ms, and `mid3` on it by 12 ms in the median, with less
spread. Of the 84 answers of 1 MB on quinn-proto at 200 Mbit/s with four workers four took more than
1.7 s, up to 3.7 s, and five did before, up to 2.5 s: on the veth packets overtake each other, and
quinn-proto takes them for lost.

With another rate every 20 s, 10 minutes on each engine
([`short-answers-rates.txt`](full-socket/short-answers-rates.txt)):

| Mbit/s | downloads | phases | 100 bytes, median ms | longest ms | longest connect, ms | 1 MB, longest ms |
|---|---|---|---|---|---|---|
| 5 | 1 | 4 | 44 / 42 | 318 / 139 | 231 / 121 | - |
| 5 | 3 | 4 | 36 / 34 | 507 / 603 | 462 / 461 | - |
| 5 | 20 | 6 | 146 / 134 | 1,783 / 670 | 1,561 / 696 | 13,818 / 13,710 |
| 20 | 1 | 2 | 48 / 3 | 162 / 89 | 59 / 50 | 1,007 / 790 |
| 20 | 3 | 2 | 14 / 5 | 30 / 6 | 18 / 15 | - |
| 50 | 3 | 4 | 25 / 3 | 216 / 5 | 155 / 6 | - |
| 50 | 20 | 6 | 30 / 4 | 106 / 21 | 82 / 45 | 3,086 / 2,547 |
| 100 | 3 | 2 | 26 / 3 | 50 / 6 | 43 / 4 | - |
| 100 | 20 | 6 | 16 / 3 | 59 / 14 | 72 / 37 | 368 / 299 |
| 200 | 1 | 8 | 6 / 3 | 48 / 6 | 16 / 6 | 143 / 74 |
| 200 | 20 | 2 | 10 / 3 | 19 / 7 | 28 / 20 | 164 / 128 |

The median small answer was faster in 41 of the 46 phases with downloads and the same in 3. Two were
slower, both at 5 Mbit/s beside three downloads: 44 ms instead of 24, and 275 instead of 39. There one
datagram takes 2.4 ms, and it matters most which of the four workers the connections get.

On an interface that takes turns by connection (`FAIR=1`, four workers, 50 Mbit/s, 3 rounds, at the
end of `short-answers.txt`) the median small answer beside 20 downloads takes 1 to 4 ms instead of 5
to 14 on quinn-proto, and 1 instead of 6 to 14 on the native engine; `mid3` is the same within the
spread of its rounds.

## Paths that reorder

`path --reorder` holds a share of the datagrams back, in both directions, until 1 to 20 later ones
have landed (`--reorder-pkts 20`) or for 1 to 10 ms (`--reorder-ms 10`). 16 MiB, 100 Mbit/s, 50 ms,
a queue of 50 ms, no random loss, to a quinn-proto receiver; goodput in Mbit/s, mean of 20 seeds
([`goodput.csv`](path/goodput.csv)):

| reordered | quinn-proto | native | native before |
|---|---|---|---|
| none | 81.6 ± 0.0 | 81.3 ± 0.0 | 81.7 ± 0.0 |
| 0.1%, 1 to 20 packets | 37.8 ± 5.5 | 81.1 ± 0.1 | 40.1 ± 5.5 |
| 0.1%, 1 to 10 ms | 35.1 ± 5.0 | 80.9 ± 0.2 | 37.9 ± 5.4 |
| 1%, 1 to 20 packets | 3.33 ± 0.07 | 81.0 ± 0.1 | 3.19 ± 0.08 |
| 1%, 1 to 10 ms | 3.70 ± 0.08 | 80.6 ± 0.1 | 3.56 ± 0.05 |
| 5%, 1 to 20 packets | 1.53 ± 0.01 | 80.3 ± 0.2 | 1.41 ± 0.01 |
| 5%, 1 to 10 ms | 1.90 ± 0.01 | 80.2 ± 0.2 | 1.79 ± 0.01 |

The rest of this section is from when this part was written.

Without reordering nothing changes: with a fixed random source, 216 runs on nine kinds of path (0 to
5% loss, bursts, a short queue, jitter, CE marks) gave the same goodput, losses and window as
before.

20 Mbit/s, 50 ms with a queue of 5 ms, and 0.02, 0.1 and 1% reordered by 1 to 20 packets: 16.9, 16.8
and 16.9 Mbit/s, of 17.1 without reordering; 16.3, 10.6 and 3.3 before (12 seeds).

Reordering by more than 192 packets or half a round trip still costs most of the rate. With 1% of
the packets late, 1 Gbit/s and 1 ms gives 948 Mbit/s if that is by 1 to 20 packets, 161 by 1 to 2 ms
and 153 by 1 to 10 ms; 1 Gbit/s and 10 ms gives 869 by 1 to 20 packets and 205 by 1 to 5 ms.

A receiver that acknowledges what was lost once its data came again gets 0.59 of a link of 20 Mbit/s
and 50 ms shared with quinn-proto with a queue of 50 ms, and 0.56 with one of 10 ms; an honest one
gets 0.52 and 0.51 (12 seeds, 96 MiB, errors 0.011 to 0.016).

Beside a quinn-proto flow on 20 Mbit/s and 50 ms, 0.1% of the packets late by 1 to 20 others, the
native one gets 0.75 of what both get with a queue of 50 ms and 0.63 with one of 5 ms (24 seeds,
both orders of starting, of the engine as it is now, [`share.txt`](heavy-loss/share.txt)), as a late
packet passes for a lost one on quinn-proto. Two quinn-proto flows share such a path evenly, but use
17.7 and 16.6 Mbit/s of it together, and with a native one in it 19.5 and 18.2.

It hardly makes the receiver send more: 3,061 datagrams for 8 MiB with 308 packets late, 3,059
with none.

## Setting up a connection

```sh
(cd bench/quic && cargo build --release --bin handshake)
bench/quic-handshake.py --server native --client native --kind full --pq 1   # instructions
bench/quic/target/release/handshake --server native --client native --kind full --pq 1 --n 50
```

Both ends in memory on virtual time, 10 ms each way
([`handshake.rs`](../../../quic/src/bin/handshake.rs)); instructions under callgrind, mean of 20
handshakes after 3 that are not counted, memory the mean of 50. `rustls alone` is the same handshake
with no packets around it, for the share neither engine can do anything about; it includes the keys
of the next key phase (73,000 instructions), which the native engine makes later: without them the
native engine adds 3% (client) and 7% (server) to a full handshake, 7 and 8% to a resumed one, 10
and 11% to one with early data. valgrind has no SHA instructions, so key derivation weighs more here
than on most processors, and it does not see the kernel. [`handshake.csv`](handshake/handshake.csv)
has every kind of handshake, with the post-quantum key exchange and without.

With X25519MLKEM768, the default, in thousand instructions; in brackets what the engine's own
code takes of it:

| | end | quinn-proto | native before | native | rustls alone |
|---|---|---|---|---|---|
| full | client | 4,053 (808) | 3,257 (63) | 3,170 (49) | 3,140 |
| | server | 2,896 (976) | 1,878 (80) | 1,785 (58) | 1,747 |
| resumed | client | 2,667 (859) | 1,823 (68) | 1,736 (51) | 1,697 |
| | server | 2,788 (964) | 1,773 (79) | 1,681 (58) | 1,636 |
| early data | client | 2,773 (860) | 1,972 (94) | 1,854 (60) | 1,764 |
| | server | 2,783 (947) | 1,823 (104) | 1,710 (68) | 1,617 |
| client falls silent | server | 1,933 (180) | 1,680 (32) | 1,595 (23) | |
| refused | server | 157 (7) | 179 (20) | 149 (3) | |
| full, then 48 kB each way | client | 4,749 (1,053) | 3,895 (283) | 3,819 (268) | |
| | server | 3,494 (1,119) | 2,516 (294) | 2,418 (262) | |

Most of quinn-proto's own part is the padding of the peer's datagrams, which it reads a byte
at a time.

Memory of a full handshake, in bytes, and allocations (`quiet`: nothing more is due within half
a second; `quiet after 48 kB`: with `--request 1 --bytes 48000`, a request and an answer of that
size):

| | end | quinn-proto | native before | native |
|---|---|---|---|---|
| after the first flight | client | 36,846 | 22,727 | 23,138 |
| | server | 37,910 | 20,942 | 20,113 |
| connected | client | 32,828 | 19,407 | 16,367 |
| | server | 29,956 | 17,915 | 14,462 |
| quiet | client | 29,338 | 17,248 | 14,097 |
| | server | 28,962 | 8,511 | 7,929 |
| quiet after 48 kB | client | 30,916 | 22,782 | 16,410 |
| | server | 30,538 | 13,563 | 9,754 |
| allocations | client | 209 | 171 | 145 |
| | server | 230 | 203 | 166 |

The keys of the next key phase, 73,000 instructions and 1.2 kB for each end, are put off, not
saved: from the peer's 1-RTT packet number 16 on they are there, and stay. So the 48 kB rows
gain less of the instructions over `before` than a connection of a few packets does: 2% (client)
and 4% (server). Their memory (28% less) is that of the change in the next section.

Round trips are the same on both: the client is connected after one, the server after one and
a half, a request in early data is at the server after half of one. Datagrams of a full
handshake with what follows it (connection IDs, tickets, path MTU search), and their bytes:

| | client | server |
|---|---|---|
| quinn-proto | 11 (9,351) | 10 (8,292) |
| native | 6 (5,224) | 5 (4,276) |
| quinn-proto, X25519 | 10 (8,151) | 9 (7,092) |
| native, X25519 | 5 (4,024) | 4 (3,076) |

The native engine tries the largest datagram the interface takes at once, quinn-proto goes up
to it in four steps. Where the native engine sends one more than it would have to: it puts
1-RTT frames in a datagram of their own instead of behind an Initial, so that packet traces
can be read, which quinn-proto does not. That is one datagram of the client (138 bytes) and,
with early data, one of the server.

On a path that loses 30% of the datagrams both ways (the interop runner's `handshakeloss`; 30 ms
round trip, X25519), 5,000 handshakes with a 1 KiB answer for each row, on virtual time
([`lossy.py`](handshake/lossy.py), [`lossy.txt`](handshake/lossy.txt)):

| lost | server | client | given up | p50 | p90 | p99 | mean |
|---|---|---|---|---|---|---|---|
| in threes | native | native | 5 | 157 ms | 3,062 ms | 7,212 ms | 707 ms |
| | native | quinn-proto | 25 | 65 ms | 3,062 ms | 9,019 ms | 861 ms |
| | quinn-proto | native | 25 | 160 ms | 5,090 ms | 21,079 ms | 1,413 ms |
| | quinn-proto | quinn-proto | 58 | 65 ms | 5,090 ms | 22,002 ms | 1,608 ms |
| one at a time | native | native | 0 | 1,063 ms | 1,735 ms | 5,303 ms | 902 ms |
| | native | quinn-proto | 24 | 1,063 ms | 2,168 ms | 13,683 ms | 1,250 ms |
| | quinn-proto | native | 6 | 1,064 ms | 2,289 ms | 10,054 ms | 1,229 ms |
| | quinn-proto | quinn-proto | 19 | 1,064 ms | 3,061 ms | 14,546 ms | 1,525 ms |

One figure is worse than with quinn-proto on both ends: the median with the native client and
losses in threes. A little under half of the handshakes lose nothing (65 ms), and the median falls
just beyond them. quinn-proto's client at the native server with single losses is level: 24 given
up against 19 here, and 95 against 109 over 25,000 seeds. Before the server asked for a lost
Finished it was 154 ([`interop/RESULTS.md`](../../../../giong-quic/interop/RESULTS.md) says how).

## After a transfer

Live bytes of the engine once the connection is quiet, client / server (`handshake --kind full
--pq 1 --n 10 --request 1 --bytes N`):

| N | native | native before | quinn-proto |
|---|---|---|---|
| 1 | 14,594 / 8,571 | 17,733 / 8,927 | 30,065 / 29,563 |
| 48,000 | 16,499 / 9,831 | 22,881 / 13,563 | 31,022 / 30,526 |
| 1,000,000 | 16,483 / 10,619 | 93,534 / 84,475 | 34,980 / 34,482 |
| 4,000,000 | 17,501 / 9,299 | 130,911 / 121,723 | 48,330 / 49,893 |

When this part was written: mean bytes held while a transfer is under way, beside the data itself,
sender / receiver, with a window of one bandwidth-delay product:

| path | native | quinn-proto |
|---|---|---|
| 10 Mbit/s, 50 ms | 3,519 / 2,270 | 8,696 / 4,534 |
| 100 Mbit/s, 50 ms | 64,460 / 2,332 | 79,947 / 41,081 |
| 100 Mbit/s, 100 ms | 136,318 / 2,330 | 161,401 / 79,278 |
| 1 Gbit/s, 50 ms | 734,756 / 2,428 | 796,864 / 186,986 |

Datagrams for 1 MB each way, client / server: 1,044 / 1,038 against 780 / 770 of quinn-proto with
exact timers, and 793 / 788 against 771 / 761 with timers that go off by the millisecond
(`--tick-us 1000`), as giong's do. The native pacer lets single datagrams go as soon as it may,
and every second one draws an ACK.
