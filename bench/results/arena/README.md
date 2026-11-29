# Rows in an arena: `query` against `query_in`

`python3 bench/arena.py` (Rust 1.100.1, valgrind 3.22, Linux 6.18, 4-vCPU cloud VM):
instructions and allocations of one query with `query`, and with `query_in` and a
`giong::arena::Arena` made for each query, for giong-postgres and giong-mysql against the
fake servers of `bench/instr` (`src/db.rs`), on both drivers, 3 rounds of 2,000 queries
after 500 of warm-up. Two allocators: `bench/instr`'s fixed-cost size classes (what the
`instr` gate counts with) and glibc's malloc (`GIONG_INSTR_GLIBC=1`, what a program gets by
default). [`summary.txt`](summary.txt) has the medians, [`raw.csv`](raw.csv) every round.

| allocator | driver | PostgreSQL | MySQL |
|---|---|---:|---:|
| glibc | io_uring | 11,237.6 → 10,959.2 (−2.48%) | 17,001.1 → 16,547.5 (−2.67%) |
| glibc | epoll | 11,791.8 → 11,585.8 (−1.75%) | 17,053.9 → 16,768.1 (−1.68%) |
| fixed | io_uring | 9,660.6 → 9,638.6 (−0.23%) | 13,252.6 → 13,231.6 (−0.16%) |
| fixed | epoll | 10,293.7 → 10,273.7 (−0.19%) | 13,884.7 → 13,863.7 (−0.15%) |

- **Three allocations fewer per query** (14 → 11, 23 → 20; the fake servers make 9 and 18
  of those): the rows' value table, their bytes and the list of rows go into the arena.
  The client's other two stay: its request slot (an `Rc` shared with the connection's
  reader) and the `Rc` the rows share, which stable Rust cannot place in an allocator yet
  (`Rc::new_in` is unstable).
- **The gain is what malloc and free cost.** With glibc they are dear and the arena saves
  2-3% of a query; with the gate's allocator, whose allocations cost the same few dozen
  instructions whatever came before, the arena's own work (taking and giving back its
  block, a count per clone) nearly cancels them. An allocator faster than glibc's
  (jemalloc, mimalloc) should land between the two; not measured.
- **Memory is not smaller.** An arena takes a 4 KiB block for each query in flight, more
  than the few hundred bytes a small result takes from malloc, and gives it back when the
  rows are dropped (to a per-thread list of up to 64 blocks). What it saves is calls into
  the allocator and the fragmentation of many small blocks with different lifetimes, not
  bytes. For one request that makes several queries, share one arena between them.
- Not measured: a real database server (the fake one answers from memory), large results,
  wall-clock time.
