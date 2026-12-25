### Fixed

- **giong-postgres**: tasks that wait for room on a pool's shared connections are served in
  the order they came. When one gave up (a timeout), others lost their place, and a wake-up
  could go to a task that was gone while another went on waiting for room that was there. This
  queue forms only once 1,024 statements are on every connection.
- **giong-web**: the page of `GIONG-E1209` and the documentation of `Timeout` no longer say
  that a query is cancelled when its handler is dropped. The statement still runs on the
  server, and its connection stays in use.
