### Changed

- **giong-postgres**: statements that a transaction sends at the same moment as its first one
  (with a `join!`, say) travel with it and `BEGIN` in one request, if they were prepared before.
  When one of them fails, those after it fail with `Error::server_code()` `25P02`, as before, but
  `Error::db()` is `None` for them: the server skips them and sends no error of their own.
