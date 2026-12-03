# What a post-quantum key exchange costs a new connection

Produced by `bench/tls-handshake.sh` (method in its header) on a cloud VM: 4 vCPU Intel
Xeon @ 2.10 GHz, Linux 6.18, Rust 1.100.0, valgrind 3.22.0, one thread pinned to CPU 2
(`machine.txt`). Client and server share that thread, so every number is for both ends
together: connect over loopback, TLS 1.3 handshake with an ECDSA P-256 certificate, one
byte each way, close.

giong-tls offers X25519MLKEM768 first, on *ring*'s X25519 and an ML-KEM-768 of its own
(`giong-tls/src/pq`). The rows it is compared with: giong-tls with
`GIONG_TLS_KX=classical` (X25519, what it offered before), tokio-rustls 0.26 with rustls'
defaults (aws-lc-rs, which also prefers X25519MLKEM768) and tokio-rustls on *ring*
(X25519). rustls 0.23.46 does the handshake in all of them.

Files: `instructions.tsv`, `wall.tsv` (median and fastest of nine rounds),
`wall-rounds.tsv` (every round), `zero-fill.txt` (what callgrind makes of zeroing a buffer).

## Instructions per connection (callgrind)

| stack | key exchange | full handshake | resumed handshake |
|---|---|---|---|
| giong-tls | X25519MLKEM768, own ML-KEM | 5,120,767 | 3,550,328 |
| giong-tls | X25519 | 3,839,734 | 2,184,263 |
| tokio-rustls, aws-lc-rs | X25519MLKEM768 | 4,345,493 | 2,885,438 |
| tokio-rustls, *ring* | X25519 | 3,883,904 | 2,289,260 |

(giong-tls on io_uring; on epoll its counts are within 0.2% of these.)

- The post-quantum exchange adds 1.28 M instructions to a full handshake (+33.4%) and
  1.37 M to a resumed one (+62.5%, of a smaller total: a resumed handshake skips the
  certificate, not the key exchange).
- **A loss against aws-lc-rs:** tokio-rustls with aws-lc-rs runs 15.1% fewer instructions
  than giong-tls for a full post-quantum handshake and 18.7% fewer for a resumed one. It
  runs 0.46 M and 0.60 M more than tokio-rustls on *ring* with X25519, where giong's
  exchange adds 1.28 M and 1.37 M. giong's ML-KEM is portable Rust that the compiler
  vectorises with what every x86-64 processor has (SSE2); code for AVX2, chosen at run
  time, is the next step and not in this change.
- Where giong's 1.37 M go (callgrind, resumed): Keccak-f\[1600\], 104 permutations per
  connection, is 48%; sampling the matrix from SHAKE128 is 8% beyond its Keccak; the
  transforms, products, compression and encoding share the rest.
- With X25519 giong-tls runs 1.1% fewer instructions than tokio-rustls on *ring* for a
  full handshake and 4.6% fewer for a resumed one.
- Every giong-tls row is about 130,000 instructions lighter than when the post-quantum
  exchange went in (5,253,547 and 3,677,355 with it, 3,971,745 and 2,314,936 without):
  giong-tls made and zeroed room for a whole record, 18,437 bytes, each time rustls had
  handshake data to hand over, seven times per connection for both ends, and now makes
  the room rustls asks for (`changelog.d/perf-tls-handshake-room.md`). **The count
  overstates what that is worth.** The processor zeroes such a buffer with one repeated
  instruction (`rep stosb`), which callgrind counts once per byte: 18,488 instructions
  for a fill that takes 0.13 µs on this machine with the buffer in the processor's cache
  (`zero-fill.txt` has the program and its output). Seven of them are about 1 µs of a
  connection's 270 to 600 µs, 0.2 to 0.3%; a connection's own fills hit colder memory
  and may cost more than that, but nothing the time table below can show. The counts
  above no longer carry that artifact. Measured on this machine with and without the
  change, same script, giong rows on io_uring:

  | key exchange | handshake | before | after | |
  |---|---|---|---|---|
  | X25519MLKEM768 | full | 5,250,172 | 5,120,617 | −2.5% |
  | X25519MLKEM768 | resumed | 3,679,157 | 3,551,275 | −3.5% |
  | X25519 | full | 3,971,441 | 3,839,394 | −3.3% |
  | X25519 | resumed | 2,313,655 | 2,184,438 | −5.6% |

## Time per connection

Median of nine rounds of 2,000 connections, in microseconds (fastest round in brackets).
The VM is shared: the slowest round of a row is 21% to 62% slower than its fastest, so
only large differences mean anything here, and the fastest rounds are the steadier
figure. These times are from a slower machine than the table this one replaces (2.10 GHz
against 2.30 GHz; tokio-rustls with aws-lc-rs, whose code did not change, took 426 µs
there and 635 µs here), so they compare with each other and not with times published
before.

| stack | key exchange | driver | full handshake | resumed handshake |
|---|---|---|---|---|
| giong-tls | X25519MLKEM768, own ML-KEM | io_uring | 598.9 (538.2) | 391.2 (357.3) |
| giong-tls | X25519MLKEM768, own ML-KEM | epoll | 617.4 (560.2) | 405.1 (359.6) |
| giong-tls | X25519 | io_uring | 475.1 (444.3) | 269.1 (251.9) |
| giong-tls | X25519 | epoll | 504.1 (467.6) | 290.7 (256.8) |
| tokio-rustls, aws-lc-rs | X25519MLKEM768 | epoll | 634.5 (548.7) | 427.7 (354.2) |
| tokio-rustls, *ring* | X25519 | epoll | 519.3 (469.7) | 323.8 (303.3) |

- The post-quantum exchange costs giong-tls about 95 to 125 µs of CPU time per connection
  for both ends together on this machine: 599 against 475 µs for a full handshake, 391
  against 269 µs for a resumed one (fastest rounds: 538 against 444, 357 against 252).
- In time giong-tls and tokio-rustls with aws-lc-rs are level for post-quantum handshakes
  within this noise (599 and 635 µs full, 391 and 428 µs resumed; fastest rounds 538 and
  549, 357 and 354), although giong runs more instructions. Why is not measured here.

## On the wire

The client's key share is 1,216 bytes (an ML-KEM-768 encapsulation key and an X25519
public key) and it still sends the 32-byte X25519 share next to it, so the ClientHello
grows by 1,222 bytes; the server's share is 1,120 bytes instead of 32, so the ServerHello
grows by 1,088. Nothing after the handshake changes: the record layer, its keys and every
request cost what they did.

## To reproduce

```sh
bench/tls-handshake.sh                 # writes bench/results/tls-handshake/
GIONG_TLS_KX=classical bench/tls-handshake/target/release/bench-tls-handshake giong full 2000
```
