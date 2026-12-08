### Added

- **giong-postgres**: `Client::query_stream` and `Transaction::query_stream`, with the new
  `stream` feature (off by default): a statement's rows one at a time as they arrive, as a
  `RowStream` (`next`, `columns`, `rows_affected`), instead of all of them at the end. The
  client keeps at most about 256 KiB of rows not yet taken and stops reading until they
  are, so a result of any size streams in bounded memory and a slow consumer holds the
  server back; `max_result_size` limits each row of a stream. Errors while the statement
  runs come after the rows before them, and a stream dropped early leaves the connection
  usable. The `session` fuzz target streams too.
