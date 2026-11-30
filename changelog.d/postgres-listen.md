### Added

- **giong-postgres**: `LISTEN`/`NOTIFY`, with the new `listen` feature (off by default; without
  it nothing of it is compiled). `Pool::listen(channel)` opens a connection of its own,
  outside the pool's connections, and returns a `Listener`: `recv()` returns the next
  `Notification` (`channel()`, `payload()`, `process_id()`), `listen()` and `unlisten()`
  change its channels. When the connection closes, `recv` opens a new one, listens to the
  same channels and returns the new `ErrorKind::NotificationsMissed` (`GIONG-E3012`) so the
  caller reads its state again; the same error reports notifications thrown away when more
  than `Config::max_result_size` bytes of them waited. Channel names that PostgreSQL would
  change are refused before sending (`GIONG-E3011`).
- **giong**: `error::Code::PostgresNotificationsMissed` (`GIONG-E3012`).
