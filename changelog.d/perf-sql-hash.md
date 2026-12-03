### Changed

- **giong-postgres**, **giong-mysql**: the statement cache hashes SQL text with a hasher seeded
  once per process that reads eight bytes at a time, instead of SipHash. A query takes 217
  fewer instructions with PostgreSQL (2.3%) and 227 fewer with MySQL (1.7%), counting the
  client and the benchmark's server (`bench/results/sql-hash/`). The cache is bounded by
  `statement_cache_capacity`, so it needs no protection from chosen collisions beyond the
  random seed.
