### Fixed

- **giong-postgres**: when the reset of a session that came back to a pool failed (it ran into
  the statement timeout with hundreds of temporary tables to drop, or somebody cancelled it),
  the statements sent right behind it failed with `ErrorKind::Closed`, but had run all the same,
  and in the session of the task before: with its `SET ROLE`, its settings and its temporary
  tables. The server now ends the session at such an error and runs nothing after it, and the
  reset has 30 s, whatever `Config::statement_timeout` is. Only what stops the reset in its
  first microseconds does not end the session: the error then says that those statements may
  have run. After a task that used `SET`, `set_config`, `DO` or `CALL`, its role and settings are
  reset by a request of their own first, so that it takes two such errors in a row for them to
  run under those.
- **giong-postgres**: when the server ends a session with an error while statements are in
  flight, those sent after the one that got the error fail with the server's reason too
  (`Error::server_code()` and `Error::db()`), as they did when nothing was in flight, and not
  only with "the server closed the connection". So do those that could not be sent any more,
  which failed with "writing to the server failed" when the client had not yet read the reason.
- **giong-postgres**: a `Transaction` on a connection of a pool that is dropped without a
  `commit` is rolled back once. The pool sent a second `ROLLBACK` when the connection came
  back at once, and the server logged "there is no transaction in progress" for it.
- **giong-postgres**: a statement no longer fails with the error of a preparation of the same
  statement that the task before gave up, in a session or a transaction that is over (a relation
  not found with that task's `search_path`, say). In a new transaction, `commit` could succeed
  after such an error, because the server knew of none.
