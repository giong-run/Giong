# What a post-quantum key exchange costs a new connection

Produced by `bench/tls-handshake.sh` (method in its header) on a cloud VM: 4 vCPU Intel
Xeon @ 2.30 GHz, Linux 6.18, Rust 1.100.0, valgrind 3.22.0, one thread pinned to CPU 2
(`machine.txt`). Client and server share that thread, so every number is for both ends
together: connect over loopback, TLS 1.3 handshake with an ECDSA P-256 certificate, one
byte each way, close.

giong-tls offers X25519MLKEM768 first, on *ring*'s X25519 and an ML-KEM-768 of its own
(`giong-tls/src/pq`). The rows it is compared with: giong-tls with
`GIONG_TLS_KX=classical` (X25519, what it offered before), tokio-rustls 0.26 with rustls'
defaults (aws-lc-rs, which also prefers X25519MLKEM768) and tokio-rustls on *ring*
(X25519). rustls 0.23.46 does the handshake in all of them.

Files: `instructions.tsv`, `wall.tsv` (median and fastest of nine rounds),
`wall-rounds.tsv` (every round).

## Instructions per connection (callgrind)

| stack | key exchange | full handshake | resumed handshake |
|---|---|---|---|
| giong-tls | X25519MLKEM768, own ML-KEM | 5,253,547 | 3,677,355 |
| giong-tls | X25519 | 3,971,745 | 2,314,936 |
| tokio-rustls, aws-lc-rs | X25519MLKEM768 | 4,345,144 | 2,885,410 |
| tokio-rustls, *ring* | X25519 | 3,885,747 | 2,289,668 |

(giong-tls on io_uring; on epoll its counts are within 0.2% of these.)

- The post-quantum exchange adds 1.28 M instructions to a full handshake (+32.3%) and
  1.36 M to a resumed one (+58.9%, of a smaller total: a resumed handshake skips the
  certificate, not the key exchange).
- **A loss against aws-lc-rs:** tokio-rustls with aws-lc-rs runs 17.3% fewer instructions
  than giong-tls for a full post-quantum handshake and 21.5% fewer for a resumed one. It
  runs 0.46 M and 0.60 M more than tokio-rustls on *ring* with X25519, where giong's
  exchange adds 1.28 M and 1.36 M. giong's ML-KEM is portable Rust that the compiler
  vectorises with what every x86-64 processor has (SSE2); code for AVX2, chosen at run
  time, is the next step and not in this change.
- Where giong's 1.36 M go (callgrind, resumed): Keccak-f\[1600\], 104 permutations per
  connection, is 48%; sampling the matrix from SHAKE128 is 8% beyond its Keccak; the
  transforms, products, compression and encoding share the rest.
- With X25519 giong-tls runs 2.2% more instructions than tokio-rustls on *ring* for a
  full handshake and 1.1% more for a resumed one. This change does not touch that path.

## Time per connection

Median of nine rounds of 2,000 connections, in microseconds (fastest round in brackets).
The VM is shared: the slowest round of a row is 18% to 56% slower than its fastest, so
only large differences mean anything here, and the fastest rounds are the steadier
figure.

| stack | key exchange | driver | full handshake | resumed handshake |
|---|---|---|---|---|
| giong-tls | X25519MLKEM768, own ML-KEM | io_uring | 415.1 (384.7) | 290.8 (252.5) |
| giong-tls | X25519MLKEM768, own ML-KEM | epoll | 423.9 (383.3) | 281.7 (252.2) |
| giong-tls | X25519 | io_uring | 341.2 (307.0) | 211.3 (171.7) |
| giong-tls | X25519 | epoll | 342.8 (309.8) | 194.6 (174.8) |
| tokio-rustls, aws-lc-rs | X25519MLKEM768 | epoll | 426.0 (381.3) | 281.9 (249.9) |
| tokio-rustls, *ring* | X25519 | epoll | 344.1 (324.0) | 226.0 (201.1) |

- The post-quantum exchange costs giong-tls about 75 to 80 µs of CPU time per connection
  for both ends together: 415 against 341 µs for a full handshake, 291 against 211 µs for
  a resumed one (fastest rounds: 385 against 307, 253 against 172).
- In time giong-tls and tokio-rustls with aws-lc-rs are level for post-quantum handshakes
  (415 and 426 µs full, 291 and 282 µs resumed; fastest rounds 385 and 381, 253 and 250),
  although giong runs more instructions. Why is not measured here.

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
