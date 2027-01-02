### Added

- **giong-postgres**: `Transaction::commit_with([(sql, params), ..])` runs the last statements
  of a transaction in order and commits, all in one round trip, and returns an `Answer` with
  the rows and the row count of each. If one fails, nothing of the transaction stays.
