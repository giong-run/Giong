### Fixed

- **giong-mysql**: a statement of a transaction that is given up (its future dropped, by a
  timeout say) before it was sent stops the commit too: while it is being prepared, while it
  waits for its turn at the server's `max_prepared_stmt_count`, or while the client asks the
  server whether an error ended the transaction. Until now the transaction could be committed
  without it, but only where the connection had not run that statement before.
