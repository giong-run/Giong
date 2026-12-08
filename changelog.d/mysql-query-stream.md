### Added

- **giong-mysql**: with the new `stream` feature (off by default), `Client::query_stream`
  and `Transaction::query_stream` return a `RowStream` that hands out a statement's rows
  as they arrive, instead of collecting them all up to `max_result_size`. The client keeps
  at most about 256 KiB of rows not yet taken and stops reading from the server until they
  are, so memory stays bounded and a slow consumer holds the server back. Errors while the
  statement runs come after the rows before them; a stream dropped early leaves the
  connection usable, and inside a transaction stops the commit. The session fuzz harness
  streams too.
