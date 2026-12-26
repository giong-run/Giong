### Fixed

- **giong-postgres**: a statement of a transaction that is given up (its future dropped, by a
  timeout say) while it is still being prepared stops the commit too, as the documentation of
  `Transaction` says. Until now the transaction could be committed without it, but only where the
  connection had not run that statement before. The same goes for one that waits for the answer to
  `BEGIN`, and for a `query_stream`, `copy_in` or `copy_out` given up before it began.
