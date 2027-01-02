# `Transaction::commit_with`: the last statements of a transaction in the trip of its COMMIT

`commit_with` (giong-postgres 1.6.46) sends the last statements of a transaction together with
its `COMMIT` and returns their rows. Two questions: how many round trips that saves in real
handlers, and what a saved trip is worth.

## Round trips, counted

22 transactions in five small services (tasks, shop, SaaS, clinic, wallet), from `BEGIN` to
`COMMIT`, counted by reading the handlers. No SQL was changed, and statements are prepared
already. A statement whose answer decides whether to commit is never sent with the `COMMIT`.
Every row, with the reason where nothing is gained, is in `trips.csv`.

| | round trips |
|---|---|
| as written, one `await` after the other | 138 |
| the API before: `join!` and `commit_after` | 73 |
| `commit_with` | **61** |

It saves one trip in 12 of the 22. In the other ten the last answer decides the commit, or
`commit_after` was enough.

## What a trip is worth, measured

`txb.rs` on one core of a 4-vCPU VM (Xeon 2.1 GHz, Linux 6.18), PostgreSQL 16 on two others,
`fsync` on. **The network and the disk are simulated**: `delayproxy.c` delays every packet
each way, and `slowsync.c` makes each WAL flush last 1 ms. It was not measured over a real
network. The build is the branch of the pull request that added it (#1397), on 2027-01-02.
Medians of 3 rounds, the order reversed in every other round; every run is in
`raw.csv`, with the ranges in `summary.txt`. "Before" is the best the API allowed until
1.6.45 (`join!` and `commit_after`), not one `await` after the other.

- `status`: lock a row, update it, insert into a log.
- `invite`: two inserts, one returning its id.
- `hold`: lock a row and read two others, then insert, returning the id.

One task, p50 of a transaction:

| | 0.5 ms round trip: before | `commit_with` | 1 ms round trip: before | `commit_with` |
|---|---|---|---|---|
| status | 3.58 ms | **2.76 ms** (-23%) | 5.20 ms | **3.90 ms** (-25%) |
| invite | 2.76 ms | **1.97 ms** (-29%) | 3.85 ms | **2.50 ms** (-35%) |
| hold | 3.53 ms | **2.80 ms** (-21%) | 5.14 ms | **3.87 ms** (-25%) |

16 tasks that all lock the same row, transactions per second. The lock is held for one trip
less, so the others wait less:

| | 0.5 ms round trip: before | `commit_with` | 1 ms round trip: before | `commit_with` |
|---|---|---|---|---|
| status | 357 | **492** (+38%) | 253 | **388** (+53%) |
| hold | 362 | **501** (+38%) | 258 | **387** (+50%) |

## Where it does not help

- **Database on the same machine: no gain to speak of.** Without the delay the differences are
  within or near the noise (0 to 6%). These runs are of the prototype, in `prototype.csv`
  (`prototype-summary.txt`); it also has the numbers for one `await` after the other (`now`).
- **One SQL statement is faster where it can be written** (`sql` in `prototype.csv`: the whole
  transaction in one `WITH`), since it needs no round trip of its own for the lock.
- **The delay is the one asked of the proxy.** With the proxy's own wake-ups, one trip at
  0.5 ms took about 0.75 ms.

## Files

`setup.sh` starts the server and the proxies, `run.sh` runs every shape and variant (build
`txb.rs` with `giong`, `giong-postgres` and `futures` by path; both scripts name the
directories of the machine they ran on).
