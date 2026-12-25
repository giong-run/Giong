# giong-durable: the file journal against the SQLite journal

Measured with the prototype of giong-durable (2026-11-29 to 12-02), before its engine and
its file format were written anew. That is what made the file journal the one to keep: the
SQLite journal is gone, and `bench/durable-journal.sh` with it (commit `2930195` has both).
[`bench/durable`](../../durable/README.md) measures the present one.

`bench/durable-journal.sh` on the machine in machine.txt: 5-step workflows with plain
steps (`v + 1`, so the journal is the whole cost), `conc` tasks on one giong worker, each
journal on a fresh file on the same disk, 5 s measured after 1 s of warm-up, 5 rounds
alternating the journals. raw.tsv has every run; medians.tsv the median of the rounds.

| conc | workflows/s, file / SQLite | p99 µs, file / SQLite | CPU µs per workflow, file / SQLite |
|---|---|---|---|
| 1 | **519** / 510 (1.02x, within noise) | **3863** / 4231 | **621** / 671 (-7%) |
| 8 | **4329** / 3640 (1.19x) | **3226** / 4212 | **83** / 100 (-17%) |
| 64 | **29567** / 19699 (1.50x) | **4143** / 6772 | **14** / 23 (-39%) |

Both make the same number of commits (fsyncs) per workflow: 7 at conc 1 (start, five
steps, finish), and fewer as more workflows share a worker turn. The difference is what
a commit costs: the file journal encodes the batch into one buffer and writes it with one
io_uring write and one `fdatasync` on the worker; SQLite runs its transaction (B-tree
pages, WAL frames) on giong's blocking threads and hands the result back.

## Caveats

- One cloud VM with a virtual disk: an `fdatasync` costs 1-2 ms here, which dominates
  the latency of both. At conc 1 the two are within this disk's noise: single runs of
  either range from about 460 to 570 workflows/s. On local NVMe both are faster and the CPU difference weighs more.
- The first version of the file journal let each batch extend the file, and was 30%
  slower than SQLite at conc 1 and 8: `fdatasync` then also journals the new file size.
  The file is now grown with zeros 4 MiB ahead of the log, so a commit flushes data only.
- Plain steps only. With PostgreSQL steps the step itself dominates (see
  `bench/durable/README.md`), and the PostgreSQL journal with `tx_step` remains the way
  to make a step's writes and its record atomic.
