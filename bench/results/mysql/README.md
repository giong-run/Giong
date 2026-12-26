# MySQL clients: raw data

`2026-12-25/` is the run the documents quote: `raw.csv`, `summary.txt`, from

```sh
CLIENTS="giong:3 sqlx:16 sqlx:32 sqlx:64 sqlx-default:64 async:4 async:16 async:64 async-default:4 giong-client" \
  OUT=results/mysql/2026-12-25 bench/mysql.sh 5
```

`raw.csv`, `summary.txt` and `pool-size/` beside it are from November 2026, before 1.0. **Their
`async` and `sqlx` rows are not fair to mysql_async and SQLx and are no longer quoted.** The
benchmark gave mysql_async `PoolConstraints::new(1, size)`: its pool closes connections above the
minimum as they become idle, so it kept connecting again. With 64 connections it did 13.7k
lookups by key that way and does 117.0k with the minimum equal to the size. `sqlx` there is SQLx with
its default ping before each statement, today's `sqlx-default`. The `giong` rows of
`pool-size/` still show how the number of connections changes the p99.
