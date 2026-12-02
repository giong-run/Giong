# giong-tls encrypts TLS 1.3 records itself

Change: `giong-tls/src/records.rs` (new), `giong-tls/src/user.rs`, `giong-tls/src/lib.rs`,
and the idle path of `giong-http/src/server.rs` (`changelog.d/perf-tls-records.md`).

rustls still does every handshake and checks every certificate. Once a TLS 1.3 handshake
is over, giong-tls takes the traffic secrets from rustls (`dangerous_into_kernel_connection`,
the hand-over kernel TLS uses) and seals and opens records with *ring*'s `LessSafeKey`, the
AEAD code rustls calls. rustls' `KernelConnection` stays for what still needs rustls: new
secrets on a key update and session tickets for the client's cache. A record then costs a
header check, one in-place AEAD call and the content type, instead of a trip through
rustls' unbuffered state machine (`process_tls_records`, its message deframer and the
`ConnectionState` it returns, which allocated per call).

An idle HTTPS/1.1 connection also gives its expanded AEAD keys back (two boxed
`LessSafeKey`s, about 1.1 KiB with AES-GCM) once it has been idle for
`Server::park_idle_after` (1 s by default); the 32-byte secrets and IVs stay, and the keys
are built again, once, when the next record comes or goes.

What stays with rustls: TLS 1.2 (its records are not what this layer reads), configurations
from `from_rustls` without `enable_secret_extraction`, connections kernel TLS takes, and every
connection when `GIONG_TLS_RECORDS=rustls`.

## bench/instr

`scripts/instr.py measure --rounds 3` on main 84bfa7d and on the change, a 4-vCPU cloud VM
(Intel Xeon @ 2.10GHz, Linux 6.18, rustc 1.97.0, valgrind 3.22.0), median of the rounds.
Instruction counts under callgrind repeat within 0.01%. Raw rounds: `instr-main-84bfa7d.csv`,
`instr-records.csv`.

| case | main | change | |
|---|---:|---:|---:|
| `https` instructions (io_uring) | 27,225.9 | 23,608.3 | **−13.3%** |
| `https` instructions (epoll) | 28,145.7 | 24,532.6 | **−12.8%** |
| `https` allocations (both) | 12 | 8 | −4 |
| `idle-h2-tls` heap bytes (io_uring / epoll) | 6,211.0 / 6,171.7 | 5,058.4 / 5,019.2 | −18.6% / −18.7% |
| `idle-h2-tls` resident bytes (io_uring / epoll) | 6,778.9 / 6,545.4 | 5,576.7 / 5,392.4 | −17.7% / −17.6% |
| `idle-h2-tls` allocations per connection | 140.1 / 139.0 | 143.1 / 142.0 | +3 |
| `http1`, `http1-client`, `h2`, `idle-http1` | | | within 0.04% |

`https` is one keep-alive HTTPS/1.1 request through giong-http's client to giong-http's
server in the same process, so both ends use the new records.

### Idle HTTPS, before and after the rest

The `idle-https` case counted after 200 ms catches some connections before their first
second of idleness and some after (2,000 handshakes take longer than a second here), so on
the change it read 3,240 to 3,788 heap bytes per connection from round to round
(`instr-records.csv`). The case now counts 1.5 s after the last connection opened, when every
connection has rested; main counts the same at 1.5 s as at 200 ms, since nothing changes
for it after the handshake. `BENCH_IDLE_SETTLE_MS=1500 scripts/instr.py measure --rounds 1
--cases idle-https,idle-h2-tls` on both: `instr-idle-1500ms-*.csv`.

| `idle-https` (io_uring / epoll) | main | change, at once | change, after the rest |
|---|---:|---:|---:|
| heap bytes per connection | 5,003.9 / 4,964.6 | ~3,580 / ~3,650 | **2,763.4 / 2,724.1** (−44.8% / −45.1%) |
| resident bytes per connection | 5,419.0 / 5,236.7 | ~4,140 / ~4,020 | 4,151.3 / 3,852.3 |
| allocations per connection | 121.1 / 120.0 | 125.3 / 124.1 | 125.6 / 124.6 |

In this case the resident set does not fall with the rest: the freed key blocks sit between
allocations that stay live, and the allocator keeps those pages. With a real server it does
fall (below).

## A real server: 8,000 idle HTTPS connections

`bench/tls-idle.sh 3 8000` with `BINS="main=... records=..."` (bench/giong-http built on main
84bfa7d and on the change): one worker pinned to a CPU, the client (Python's `ssl`, OpenSSL) on
the other three opening 8,000 connections one after the other, each with a full TLS 1.3
handshake and one keep-alive `GET /json`, then the growth of the server's resident memory per
connection. Raw: `tls-idle-raw.csv`, `tls-idle-summary.txt`.

| | anonymous KiB per connection | resident KiB per connection | resident MiB afterwards |
|---|---:|---:|---:|
| main | 5.13 | 5.15 | 44.7 |
| change | **2.96** | **2.99** | **27.7** (−38%) |

The three rounds of each agree within 0.03 KiB per connection.

## What is not measured here

Requests per second: `bench/tls.sh` needs wrk, which this VM does not have, and fewer
instructions do not always mean the same share of throughput (the AEAD work itself is
unchanged, and on loopback the kernel's share is large). The handshake costs the same:
rustls still does it; the hand-over adds about 4 allocations per connection.

## Reproduce

```sh
scripts/instr.py measure --rounds 3 --cases https,http1-client,http1,h2,idle-http1,idle-https,idle-h2-tls
BENCH_IDLE_SETTLE_MS=1500 scripts/instr.py measure --rounds 1 --cases idle-https,idle-h2-tls
(cd bench/giong-http && cargo build --release)
BINS="main=/path/to/main/bench-giong-http records=bench/giong-http/target/release/bench-giong-http" bench/tls-idle.sh 3 8000
GIONG_TLS_RECORDS=rustls scripts/instr.py measure --cases https   # the rustls path, for comparison
```
