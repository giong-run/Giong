# rest-api

A complete REST API on giong: users kept in PostgreSQL, read through a Redis cache, served over HTTPS. It is what `giong new rest-api --db postgres,redis --tls` writes (giong-cli's tests keep the two the same), with a test of its own that needs no database set up. Every piece is a giong crate ([`giong-web`](../../giong-web/README.md), [`giong-postgres`](../../giong-postgres/README.md), [`giong-redis`](../../giong-redis/README.md), [`giong-tls`](../../giong-tls/README.md)); nothing comes from the Tokio ecosystem.

```sh
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -keyout key.pem -out cert.pem -days 30 -subj "/CN=localhost" \
  -addext "subjectAltName=DNS:localhost" -addext "basicConstraints=critical,CA:FALSE"
DATABASE_URL=postgres://app:secret@localhost/app REDIS_URL=redis://127.0.0.1:6379 \
  TLS_CERT=cert.pem TLS_KEY=key.pem cargo run --release -p rest-api

curl -k https://localhost:8443/users -H 'Content-Type: application/json' \
  -d '{"name":"Ada Lovelace","email":"ada@example.com"}'
# {"id":1,"name":"Ada Lovelace","email":"ada@example.com","created_at":"2026-11-13T11:02:41.318402Z"}
curl -k https://localhost:8443/users/1 -i    # X-Cache: miss, then hit
```

| Route | What it does |
|---|---|
| `GET /health` | `ok` while the process runs |
| `GET /ready` | `ready` when PostgreSQL and Redis answer, `503` otherwise |
| `GET /users?limit=50&after=0` | a page of users by id (`limit` 1 to 1000), and the `after` of the next page |
| `POST /users` | creates a user: `201` with `Location`; `409` `email_taken`; `422` `invalid_name` or `invalid_email` |
| `GET /users/{id}` | one user, from Redis when it is there (`X-Cache: hit`), from PostgreSQL otherwise (`miss`, then cached) |
| `PUT /users/{id}` | replaces the name and email, and drops the cached copy |
| `DELETE /users/{id}` | `204`, and drops the cached copy |
| `GET /users/export` | every user as NDJSON, read 1,000 rows at a time and streamed |

Errors are problem+json bodies with a code (`{"status":404,"code":"user_not_found","title":"Not Found","detail":"no user has the id 9","request_id":"..."}`). A database or cache that cannot be reached gives `503` with `Retry-After`, its cause in the log only.

## Configuration

| Variable | Default | |
|---|---|---|
| `DATABASE_URL` | (required) | `postgres://user:password@host/db`; TLS to a remote host is on and verified by default |
| `REDIS_URL` | `redis://127.0.0.1:6379` | `rediss://` for TLS, `redis+unix:///path` for a socket |
| `LISTEN` | `127.0.0.1:8443` | this machine only; `0.0.0.0:8443` to take connections from the network |
| `TLS_CERT`, `TLS_KEY` | (none) | PEM files; without both, plain HTTP (behind a proxy that does TLS) |
| `WORKERS` | every core | |
| `DB_POOL`, `CACHE_POOL` | `2`, `1` | connections per worker: statements and commands pipeline over them, so a few go a long way for reads; writes need more (see [Performance](#performance)) |
| `CACHE_TTL_SECS` | `60` | |
| `ACCESS_LOG` | `stdout` | one JSON line per request, or `off` |
| `GIONG_MCP`, `GIONG_MCP_TOKEN` | (off) | [giong-mcp](../../giong-mcp/README.md), so an agent can look inside the running service |

At startup the service applies the files of `migrations/` it has not applied yet, recorded in `giong_migrations` as `giong db migrate` records them (`src/migrations.rs`; `build.rs` puts the files in the binary); copies starting at once take turns through an advisory lock. SIGTERM and SIGINT stop accepting, answer the requests in progress (for up to 10 s) and exit.

## How it is built

- `src/lib.rs` is the app: `app(state, log)` with the middleware, `/health` and `/ready`, which the test builds too; `src/users.rs` holds the `/users` handlers. `src/main.rs` reads the environment, applies the migrations, then starts one worker per core. These files, `build.rs` and `migrations/` come from giong-cli's `web` template: change the template (`giong-cli/templates/web/`), then `GIONG_CLI_REGENERATE=1 cargo test -p giong-cli rest_api` rewrites them here.
- Each worker has its own pools, app and listener: nothing is shared between threads and nothing is locked. The kernel spreads connections over the workers' listeners.
- Reads are cache-aside: Redis first, then PostgreSQL, then the row is cached for `CACHE_TTL_SECS`. A Redis that is down slows reads down but does not fail them. Writes delete the cached copy after the database has changed, so a read in between caches at most the old row until it expires.
- Middleware: request ids, the JSON-line access log, gzip from 1 KiB, and a 10 s timeout. Request bodies are refused past 64 KiB.
- `GET /users/export` writes its body with `Body::channel`: one page in memory at a time, whatever the table's size, and a client that reads slowly slows the reading down.

## Tests

`cargo test -p rest-api` starts a throwaway PostgreSQL cluster and Redis server (both on Unix sockets in a temporary directory), serves the API over HTTPS on a free port, and goes through every route with giong-http's client: create, conflict, validation, cache miss then hit, update and the cache dropped, pages, the export, delete, and reads that still work with the cache unreachable while `/ready` says `503`. Without PostgreSQL or Redis installed the test is skipped, unless `GIONG_PG_REQUIRED=1` or `GIONG_REDIS_REQUIRED=1`.

`cargo test -p rest-api --doc` compiles the Rust samples in the repository's READMEs, `docs/DEPLOYMENT.md` and `docs/errors/README.md` against the crates as they are, and runs the ones that need no server, database or certificate, so that no sample drifts from the API.

## Against axum

[`bench/rest-api-axum`](../../bench/rest-api-axum) is the same API on axum 0.8, tokio-postgres with deadpool-postgres, redis-rs and rustls: the same routes except the export, and the same SQL, validation, cache and middleware. `bench/rest-api.sh` measures both; see [Performance](#performance).

## Performance

Measured with `bench/rest-api.sh`: this example against the same API on axum 0.8.9 (Tokio 1.54, tokio-postgres 0.7.18 with deadpool-postgres 0.14.2, redis-rs 1.8.1, rustls 0.23.46 through axum-server 0.7.3, tower-http 0.6.11), on a 4-vCPU virtual machine (Xeon 2.1 GHz, Linux 6.18). Each server runs one worker on its own core and serves HTTPS (TLS 1.3, a P-256 certificate); `wrk` 4.1 runs on a second core with 50 connections; PostgreSQL 16.15 (with `fsync` off, so writes measure the servers and not the disk) and Redis 7.0.15 share the last two, with 10,000 users. `get` reads one of the first 1,000 users, from the cache; `list` reads a page of 20 from PostgreSQL; `create` inserts a user. Neither writes an access log; both add request ids, gzip and the 10 s timeout. giong keeps 2 PostgreSQL connections, axum 32, its best in a quick sweep (one 3 s round each) of 4, 8, 16, 32 and 64. Requests per second, median of 5 interleaved rounds of 5 s, with the range; p99 is the median of the rounds' p99s. Every response was a 2xx.

| | `get` (cache) | p99 | `list` (PostgreSQL) | p99 | `create`, `fsync` off | p99 |
|---|---|---|---|---|---|---|
| **giong** | **65.7k** (60.0–71.6k) | **2.22 ms** | **28.2k** (25.8–36.1k) | **4.11 ms** | **47.7k** (46.9–48.5k) | **3.78 ms** |
| axum | 43.6k (41.8–44.6k) | 3.39 ms | 18.1k (16.9–18.8k) | 7.74 ms | 23.6k (21.2–26.6k) | 5.91 ms |

- **1.5 times axum on cached reads, 1.6 times on pages from PostgreSQL, 2.0 times on inserts with `fsync` off.**
- **Inserts are slower than axum's when a commit waits for the disk and `DB_POOL` stays at 2, and far slower when the disk is slow.** On the test machine's disk (0.06 ms a flush) giong does 12.9k inserts a second and axum, with its 32 connections, 17.7k. With commits that take 1 ms, giong does 820 and axum 13.9k: the inserts of all requests stand in line on two connections, and each commits before the next starts. With `DB_POOL=32` giong does 12.8k. Raise `DB_POOL` for a service that writes ([the measurement](../../bench/results/rest-api/commit-latency/README.md)).
- The server's core was what limited every run: 94 to 97% busy for both. On `list`, giong kept the two database cores 179% busy out of 200, axum 171%.
- Resident memory, read after each measurement: 8.1 to 8.4 MiB for giong, 9.2 to 9.5 MiB for axum. Of giong's 8.4 MiB, about 3.1 MiB are the pages of its own code, 2.2 MiB those of libc and the other shared libraries, and 2.9 MiB its data; heaptrack puts the peak of the heap under this load at 2.2 MiB, of which about 0.5 MiB are buffers and future blocks kept for reuse.

Not measured yet: several workers, `PUT`, `DELETE` and the export, and the access log on. Results are in `bench/results/rest-api/`.
