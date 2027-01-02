### Fixed

- **giong-postgres**: statements of a transaction awaited at once (with `join!`, say) run in
  the order they are written, also when the connection has to prepare one of them first.
  Until now those behind it that were prepared already went ahead of it, so a
  `SELECT ... FOR UPDATE` could take its lock after the next statement had read.
