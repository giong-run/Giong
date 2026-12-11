### Changed

- **giong-cli**: the PostgreSQL and MySQL services `giong new` writes (`web` and `worker`)
  apply every file of `migrations/` when they start, in order, each once, as the SQLite
  service does, recording each in `giong_migrations` exactly as `giong db migrate` does
  (version, name, SHA-256), so the command and the service each skip what the other
  applied. Before, they ran only `0001_init.sql`, every time, and a migration added with
  `giong db new` waited for `giong db migrate`. Copies that start at once, replicas of a
  deployment, take turns through a lock in the database for the whole step (a PostgreSQL
  advisory lock on a connection of its own, MySQL's `GET_LOCK`), waiting at most 60 s
  with an error that says who holds it, so each file runs once. On PostgreSQL each file
  runs in a transaction with its record (a `-- giong:no-transaction` file statement by
  statement, as psql runs it); on MySQL, which commits DDL as it runs, a file is recorded
  after its last statement succeeded. An applied file that changed stops the start with
  `GIONG-E5043`, and a failing file with `GIONG-E5044` (the SQLite service's messages now
  carry the same codes). The step costs about 3.6 ms more than the statements it replaces
  on PostgreSQL (10.7 ms against 7.2 ms, median of 11, a new connection included) and
  0.4 ms more on MySQL (3.9 ms against 3.5 ms) when nothing is pending. Without `psql` or
  `mysql` installed, `giong db migrate` and `giong db status` now say that such a
  project's service applies the migrations itself.
