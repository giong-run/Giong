### Added

- **giong-postgres**: several hosts with failover. A URL may list hosts as libpq does
  (`postgres://app@db-a:5432,db-b:5432/shop`, or `host=a,b&port=5432,5433`), and
  `Config::fallback_host(host, port)` adds one in code; each connection tries them in
  order, each within the connect timeout. `target_session_attrs` (URL) and
  `Config::target_session_attrs` with the new `TargetSessionAttrs` (`Any`, `ReadWrite`,
  `ReadOnly`, `Primary`, `Standby`, `PreferStandby`) choose which kind of server a
  connection must reach, read from what PostgreSQL 14 and later report when a connection
  opens, or asked with one query of an older server. When no host fits, the error names
  every host and why it was passed over; cancel requests go to the host reached. A URL
  with several hosts was refused before; one host connects as it always did.
