### Fixed

- **Benchmarks**: published comparisons that were not fair to the other side are measured again,
  and every line that names another project was checked against its program, script and raw data
  ([docs/BENCHMARKS.md](docs/BENCHMARKS.md)).
  - *MySQL*: "5.1 times SQLx on one row by key, 3.7 times on 100 rows" was wrong. The benchmark gave
    mysql_async a pool that kept closing and reopening its connections, and left SQLx's ping before
    each statement on without saying so. giong-mysql does 1.6 and 1.8 times the statements of
    mysql_async, the faster of the two, and 4.0 and 2.8 times those of SQLx
    ([bench/results/mysql](bench/results/mysql/README.md)).
  - *PostgreSQL*, measured again with all pool sizes in one run: 3.1 and 2.0 times
    tokio-postgres with deadpool (were 3.3 and 2.5).
  - *Build time and size* (1.3.0: a clean debug build in 7.4 s against 18.8 s, a stripped binary of
    1.45 MB against 3.60 MB): axum's side also compiled brotli, zstd and all of Tokio. With the same
    work on both sides and giong-web 1.6.37 it is 9.0 s against 12.3 s, a release build takes about
    as long on both, and giong's binary is 5% larger.
  - *File reads* given as `tokio::fs` were `read_at` in `spawn_blocking`, Tokio's fastest way: 158k a
    second against giong's 1.21M; a `tokio::fs::File` reads 80k.
  - *Monoio on one core* was called tuned where it ran its default ring. Measured again with each
    of its three rings, it is level over 64 connections, and over 16 giong serves up to 10% fewer
    requests, more than the 4 to 6% stated ([bench/results/monoio-rings](bench/results/monoio-rings/README.md)).
  - *Pipelined requests to axum* measured a 40 ms delayed ACK, since axum leaves `TCP_NODELAY` off. With `TCP_NODELAY` set
    it answers 133.8k a second, not 18k (giong-http 1.80M).
  - `bench/mysql.sh` and `bench/postgres.sh` take `name:N`, so that pools of different sizes take turns
    in one run; `bench/run.sh` has `axum-nodelay`.
- **giong-http**: the design of handing live connections to the next process said that no other
  server does it. MOSN has passed established connections, TLS included, since 2020.
