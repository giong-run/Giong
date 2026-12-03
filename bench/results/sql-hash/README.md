# The statement caches hash SQL text without SipHash

Change: `giong-postgres/src/sql_hash.rs` and `giong-mysql/src/sql_hash.rs`, used by each
client's statement cache (`changelog.d/perf-sql-hash.md`).

Every query looks its SQL text up in the connection's statement cache, a `HashMap<Rc<str>, _>`.
With the standard library's SipHash, hashing a typical query's text took about 220
instructions. The cache now uses a multiply-rotate hasher over 8-byte words with a final mix,
seeded once per process from `RandomState`. It does not resist chosen collisions as SipHash
does, which the cache does not need: it holds at most `statement_cache_capacity` statements
(256 for PostgreSQL, 64 for MySQL by default), so texts made to collide can only make a lookup
compare against those few, and the random seed keeps collisions from being worked out ahead.

## bench/instr

`scripts/instr.py measure --rounds 3 --cases postgres-query,mysql-query` on main 189fd66 and
on the change, a 4-vCPU cloud VM (Intel Xeon @ 2.10GHz, Linux 6.18, rustc 1.97.0, valgrind
3.22.0). Raw rounds: `instr-main-189fd66.csv`, `instr-change.csv`. The cases count both the
client and the bench's fake server, so the client's own share fell by more than shown.

| case | main | change | |
|---|---:|---:|---:|
| `postgres-query` instructions (io_uring / epoll) | 9,510.5 / 10,261.6 | 9,293.5 / 10,044.6 | **−2.3% / −2.1%** |
| `mysql-query` instructions (io_uring / epoll) | 13,013.6 / 13,765.6 | 12,786.6 / 13,538.6 | **−1.7% / −1.6%** |
| allocations | 14 / 23 | 14 / 23 | unchanged |
