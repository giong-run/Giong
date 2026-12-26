### Added

- **giong-postgres**: `Pool::max_pipeline` limits how many statements the pool's statement
  methods keep on one connection (1,024 by default, as before). A statement that was sent runs
  on the server although its caller has given up, so a server that slows down can collect
  seconds of such work, and a service whose clients try again may not come back when it
  recovers. What prevents that is limit × time of one statement + `wait_timeout` below the time
  clients wait: with clients that wait a second, a limit of 16 and 300 ms, a service whose
  statements had taken 30 ms instead of 10 for a while answered all 530 requests/s again in the
  first second, and none for the minute measured with the defaults.
