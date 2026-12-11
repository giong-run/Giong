### 3.2 Allocations per spawn (counting GlobalAlloc, probe in /home/user/tgt-A/scratch)

`n` tasks at once, each yields once and ends; `keep`: each also leaves a waker clone behind until
all have ended. Per spawn, steady state (rounds after 2 warm-up rounds; the round's Vec of handles
is 1 allocation per round):

```
                         before   after
burst n=2000              0.488   0.037   (after: blocks grew 32 B, 74 of 2,000 miss the 256 KiB cache)
burst n=100               0.010   0.010
keep  n=2000              1.000   0.037
keep  n=100               1.010   0.010
```

### 3.3 Cache misses per wake-up + poll (callgrind --cache-sim=yes, deterministic)

Probe = bench/prefetch's `tasks` workload (n tasks, woken in a new random order each round, each
touching 2 lines of its state); `wake` = 4 KiB state per task, `wake-small` = 48 B.
`--D1=65536,4,64 --LL=1048576,8,64` (a Neoverse N2 core's L1D and L2). Difference of a 4-round
and a 12-round run, divided by 8*n. Script: /home/user/tgt-A/notes/cachesim.sh. Note: callgrind
does not simulate prefetch instructions, and the MANY_TASKS prefetch threshold on aarch64 is 2,048,
so n <= 2,000 matches the N2 case that lost to Tokio.

```
mode        n     build   Ir      Dr      Dw     D1mr   D1mw   LLmr
wake        1000  before  370.2   113.1   76.1   7.461  0.141  0.002
wake        1000  after   353.2   107.1   72.1   6.865  0.134  0.001
wake        2000  before  370.1   113.0   76.0   8.186  0.133  0.077
wake        2000  after   353.1   107.0   72.0   7.617  0.132  0.122
wake        4000  before  370.0   113.0   76.0   8.913  0.129  3.245
wake        4000  after   353.0   107.0   72.0   8.083  0.129  3.515
wake-small  1000  before  370.2   113.1   76.1   7.293  0.141  0.000
wake-small  1000  after   353.2   107.1   72.1   6.616  0.139  0.000
wake-small  2000  before  370.1   113.0   76.0   7.979  0.133  0.000
wake-small  2000  after   353.1   107.0   72.0   7.353  0.132  0.000
wake-small  4000  before  370.0   113.0   76.0   8.407  0.129  2.671
wake-small  4000  after   353.0   107.0   72.0   7.834  0.128  1.719
chain       1000  before  730.9   217.3  189.2   7.066  5.920  0.000   (bench/core.sh chain, per step)
chain       1000  after   725.9   205.3  185.2   7.971  4.845  0.000
spawn       1000  before  505.8   156.3  124.2   5.788  3.468  0.000   (bench/core.sh spawn, per spawn)
spawn       1000  after   499.8   144.3  121.2   6.026  2.591  0.000
```
Per wake-up + poll: -17 instructions (-4.6%), -6 loads, -4 stores, -0.6 to -0.8 L1D read
misses (-7 to -9%). At 4,000 small tasks, -0.95 LL misses (-36%): the 64 B waker state per task
is what pushed the working set past 1 MiB. The 4 KiB-state run at 4,000 shows +0.27 LL misses
(set conflicts: each block grew by 32 B against a 4 KiB stride; layout luck, not a trend).
Chain: total L1D misses 12.99 -> 12.82 per step, instructions -0.7%. Spawn: 9.26 -> 8.62.
Per-function breakdown (2,000 tasks): before, the slot (0.99), the waker state (1.58: start_poll's
count read), the block's RefCell flag (1.08) and the waker state again on wake (0.95) were
separate misses; after, the head miss on poll (1.33) covers the RefCell flag (0.27 left), and
the wake's miss is on the head (0.99). What remains of the runtime's misses per poll: head on
wake, head on poll, slab slot (0.94), run queue.

## 4. Correctness checks run
