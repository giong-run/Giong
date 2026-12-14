### Fixed

- **giong-http**: at `max_connections`, a new connection whose first request had not
  arrived after `park_idle_after` (1 second by default) parked and was then counted as idle,
  so the next client to arrive had it closed to make room, and a slow client lost its first
  request. A connection that has received nothing is no longer marked idle when it parks,
  as `Server::max_connections` documents
  ([#936](https://github.com/giong-run/Giong/issues/936)).
