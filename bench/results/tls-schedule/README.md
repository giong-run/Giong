# A TLS server keeps its own TLS 1.3 key schedule

Change: `giong-tls/src/records.rs` (`Schedule`, `capture`), `user.rs`, `lib.rs`
(`changelog.d/perf-tls-own-key-schedule.md`). Measured against main 3d6d786 on a 4-vCPU
cloud VM (Intel Xeon, Linux 6.18).

Since 1.6.9 giong-tls encrypts and decrypts TLS 1.3 records itself after rustls' handshake,
and kept rustls' `KernelConnection` only to make new keys after a `KeyUpdate`. That object is
560 bytes, most of it QUIC state (handshake and traffic secrets, a queue, transport
parameters) a TCP connection never uses, and it holds rustls' key schedule in a box of 224
more. A server now catches its two application traffic secrets as rustls makes them (rustls
gives them to the configuration's `KeyLog`, which giong-tls wraps; only an armed thread
keeps them, and their IV is checked against the key rustls hands over) and derives the
next keys itself with *ring*'s HKDF (RFC 8446, 7.2 and 7.3). rustls' connection is dropped
when the handshake ends. Records per server connection: 1,016 bytes to 352. A client keeps
rustls' state, which also takes the server's session tickets.

## bench/instr

`scripts/instr.py measure --rounds 3 --cases idle-https,idle-h2-tls,https` on each tree
(`instr-main.csv`, `instr-change.csv`). Medians:

| (io_uring / epoll) | main | change | |
|---|---:|---:|---:|
| `idle-https` heap bytes per connection | 1,591.6 / 1,648.3 | **927.6 / 984.3** | **−41.7% / −40.3%** |
| `idle-https` resident bytes per connection | 4,384.8 / 4,044.8 | **3,739.6 / 3,477.5** | **−14.7% / −14.0%** |
| `idle-h2-tls` heap bytes per connection | 3,970.2 / 3,931.0 | **3,306.2 / 3,267.0** | **−16.7% / −16.9%** |
| `idle-h2-tls` resident bytes per connection | 5,421.1 / 5,242.9 | **4,773.9 / 4,544.5** | **−11.9% / −13.3%** |
| allocations per idle connection (both cases) | | unchanged | |
| `https` instructions per request | 23,622.7 / 24,551.9 | 23,618.0 / 24,549.8 | 0.0% |

## A real server: 8,000 idle HTTPS connections

`BINS="main=… schedule=…" OUT=results/tls-schedule bench/tls-idle.sh 3 8000`, and the same
with `PROTOCOL=h2`; one worker, the binaries in interleaved rounds. Raw:
`tls-idle-raw.csv`, `tls-idle-h2-raw.csv`; summaries next to them.

| | resident KiB per connection | resident MiB afterwards |
|---|---:|---:|
| HTTP/1.1, main 3d6d786 | 1.88 | 19.3 |
| HTTP/1.1, change | **1.23** | **14.1** |
| HTTP/2, main 3d6d786 | 4.26 | 37.8 |
| HTTP/2, change | **3.58** | **32.5** |

−35% per idle HTTPS/1.1 connection (−59% against 1.6.9's 2.98 KiB, with parking from
`bench/results/tls-park/`), −16% per idle HTTP/2-over-TLS connection. The three rounds of
each binary are within 0.04 KiB of each other.

## The cost: a new connection

`bench/tls-handshake` instructions (both ends of a connection, post-quantum key exchange,
io_uring), `handshake-instructions.txt`: full handshake +7,317 instructions (+0.14%),
resumed +8,384 (+0.23%). That is the IV check (one HKDF expansion on the server), the
`KeyLog` calls, and on the client one more allocation (rustls' `KernelConnection` is now
boxed so that a server's records do not carry its size). No new allocation on the server.
