# giong-durable: the file journal against the SQLite journal

`bench/durable-journal.sh` on the machine in machine.txt: 5-step workflows with plain
steps (`v + 1`, so the journal is the whole cost), `conc` tasks on one giong worker, each
journal on a fresh file on the same disk, 5 s measured after 1 s of warm-up, 3 rounds
alternating the journals. raw.tsv has every run; medians.tsv the median of the rounds.

| conc | workflows/s, file / SQLite | p99 µs, file / SQLite | CPU µs per workflow, file / SQLite |
|---|---|---|---|
| 1 | **541** / 497 (1.09x) | **3790** / 4017 | **625** / 697 (-10%) |
| 8 | **4337** / 3638 (1.19x) | **3533** / 4385 | **83** / 104 (-20%) |
| 64 | **28492** / 20569 (1.39x) | **4410** / 6890 | **14** / 22 (-36%) |

Both make the same number of commits (fsyncs) per workflow: 7 at conc 1 (start, five
steps, finish), and fewer as more workflows share a worker turn. The difference is what
a commit costs: the file journal encodes the batch into one buffer and writes it with one
io_uring write and one `fdatasync` on the worker; SQLite runs its transaction (B-tree
pages, WAL frames) on giong's blocking threads and hands the result back.

## Caveats

- One cloud VM with a virtual disk: an `fdatasync` costs 1-2 ms here, which dominates
  the latency of both. On local NVMe both are faster and the CPU difference weighs more.
- The first version of the file journal let each batch extend the file, and was 30%
  slower than SQLite at conc 1 and 8: `fdatasync` then also journals the new file size.
  The file is now grown with zeros 4 MiB ahead of the log, so a commit flushes data only.
- Plain steps only. With PostgreSQL steps the step itself dominates (see
  `bench/durable/README.md`), and the PostgreSQL journal with `tx_step` remains the way
  to make a step's writes and its record atomic.
