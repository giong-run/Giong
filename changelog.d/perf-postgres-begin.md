### Changed

- **giong-postgres**: `Client::transaction()` no longer waits for the answer to `BEGIN`. It sends
  `BEGIN` at once (`now()` is still the time of the call) and the first statement travels right
  behind it: a transaction that starts with `query`, `execute` or `query_stream` takes one round
  trip less, and one that is a single `Transaction::commit_after` takes one in all. What moves for
  you: an error from `BEGIN`, such as a connection that was lost, now comes from the transaction's
  first statement (or from `commit`) instead of from `transaction()`. That statement has not run
  then, and everything sent in the transaction after it fails with the same error;
  `Error::server_code()` is the server's, as before. A transaction that starts with
  `batch_execute`, `copy_in` or `copy_out` still waits for `BEGIN`, there.
