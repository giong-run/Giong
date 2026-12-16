### Fixed

- **giong-cli**: `giong db migrate` on PostgreSQL and MySQL takes the migration lock the
  services from `giong new` hold while they apply `migrations/` at start (the advisory lock
  `lock_key("giong_migrations")`, or `GET_LOCK` on `giong_migrations.<database>`), waits
  for it at most 60 seconds as they do, and skips a file a service recorded while it
  waited. Before, a `giong db migrate` that ran while a service started could apply a file
  a second time: on MySQL, or for a `-- giong:no-transaction` file, its statements ran
  twice; in a PostgreSQL transaction it failed with the file's own error
  ([#868](https://github.com/giong-run/Giong/issues/868)).
