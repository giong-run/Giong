### Changed

- **giong-http**: idle HTTP/1.1 connections of `Server::serve_tls` now park after
  `Server::park_idle_after` (1 s by default), as those of `Server::serve` do: the connection's
  task ends and its TLS stream, its record keys given back, waits with its receive armed until
  the client sends again. 8,000 idle HTTPS connections take 19.3 MiB of resident memory
  instead of 27.5 MiB (1.90 KiB each instead of 2.98, −36%); heap per idle HTTPS connection in
  `bench/instr` −42% (io_uring) and −40% (epoll), though resident memory there, at 2,000
  connections, goes up 7 to 8%. A request on a busy connection costs 0.1% more instructions
  over HTTPS (+19 to +24 per request), 0.07% fewer over plain HTTP/1.1. Parked connections'
  tasks now also give their memory back when fewer than 64 park and parking then pauses for
  a second, instead of keeping it until the next burst.
  `bench/results/tls-park/`.
- **giong-http, giong-postgres, giong-mysql, giong-redis**: a pooled TLS connection that has
  sat free for a sweep gives back its record keys (1,085 to 1,088 bytes of heap per idle
  connection, measured for the HTTP client, PostgreSQL and Redis pools); they are built again
  with its next record, about a microsecond. The database pools do it in their reaper task,
  the HTTP client in its sweep (at most once a second, on a request), never on the request
  path. `bench/results/tls-park/`.
