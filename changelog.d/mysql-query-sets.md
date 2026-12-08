### Added

- **giong-mysql**: `Client::query_sets` returns every result set of a statement, in order,
  as `Vec<Vec<Row>>`: the `SELECT`s of a stored procedure, which `query` reduces to the
  first. A set with no rows is an empty list, so the sets keep their positions; statements
  that return no rows give no set. `max_result_size` bounds all the sets together. From a
  pool, run it on a connection of the task's own (`pool.get().await?.query_sets(..)`),
  since the pool's shared connections refuse `CALL`.
