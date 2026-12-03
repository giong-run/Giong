### Added

- **giong-durable** (unpublished): `file::FileJournal`, giong's own journal and the new
  default in the docs. One append-only log file per worker, written through giong's file
  I/O (io_uring on Linux) with no database and no blocking threads: the appends of one
  worker turn are one write and one `fdatasync`, records carry a CRC-32C, a batch torn by
  a crash is cut off on open, and the log is rewritten with its live records once most of
  it is dead. Against the SQLite journal, 5-step workflows run 1.09x, 1.19x and 1.39x as
  fast at conc 1, 8 and 64 with 10-36% less CPU (`bench/results/durable-journal`).
  Checked by cutting the log at every byte, flipping bits in the last batch, and
  `kill -9` at random moments. The `sqlite` feature stays.
