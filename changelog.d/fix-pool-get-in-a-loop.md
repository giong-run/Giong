### Fixed

- **giong-postgres**, **giong-mysql**, **giong-redis**: a statement that waits for one of the
  pool's connections no longer fails with `GIONG-E3009`, `GIONG-E3109` or `GIONG-E3209`
  although connections come back all the time. A task that called `Pool::get`
  (`Pool::take` in giong-redis) again as soon as it gave its connection back took the same
  one before the statement had its turn, over and over; now what waited goes first. With a
  `max_size` of 1, or as many such tasks as connections, the statement waited until its
  timeout
  ([#1253](https://github.com/giong-run/Giong/issues/1253)).
