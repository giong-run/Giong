# Windows against Tokio

`bench/windows.sh` on GitHub's `windows-2022` and `windows-2025` runners (virtual machines
with four CPUs), 24 December 2026. The load generator has the last two CPUs, the server the
first one or two. `giong-base` and `giong-http-base` are 1.6.36, built and run in turns with
this change on the same machine; `cycles` are the server's CPU cycles per operation, which move
less on a shared machine than operations per second do. The machines differ, so compare
within a file, not between files.

- `windows-*.csv`: every workload, five runs of each. The CPUs: EPYC 7763 (2022, one CPU),
  Xeon 6973P-C (2022, two CPUs), EPYC 9V45 (2025, two CPUs). In the file of 2025 with one CPU
  the `local` lines come from an EPYC 9V45 and the HTTP lines from an EPYC 9V74: the first
  job reached its time limit before the HTTP part.
- `machines-2022-1core.csv`: JSON with 16 and 256 connections on eight machines, nine runs of
  each. `giong+lent-at-most-N` lets at most N receives of a worker wait with a buffer.
- `awake-load-2022-1core.csv`: eight more machines, nine runs of each. `json-256-spin` is
  `json-256` with load threads that ask for an answer again and again instead of sleeping until
  it comes. `giong+asks-every-1` asks the completion port after every turn, as 1.6.36 does.
- `down-1m-*.csv`: answers of 1 MiB, 25 runs of each.
- `memory-*.csv`: working set and committed bytes per connection of idle connections that
  each sent `bytes` once: `after` a moment, and once `idle`.
- `spin-*.csv`: one connection, with `Builder::spin_when_busy` at 20 us
  (`VARIANTS=GIONG_SPIN_WHEN_BUSY_US:20`).
