### Added

- **giong-postgres**: `Transaction::commit_after(sql, params)` runs one last statement and
  commits, sending both in one round trip, for a record that must commit with the rest of
  the transaction (an outbox row, a journal entry)
  ([#574](https://github.com/giong-run/Giong/pull/574)).
