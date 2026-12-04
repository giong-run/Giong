# What a post-quantum key exchange costs a new connection

Produced by `bench/tls-handshake.sh` (method in its header) on a cloud VM: 4 vCPU Intel
Xeon @ 2.10 GHz, Linux 6.18, Rust 1.100.0, valgrind 3.22.0, one thread pinned to CPU 2
(`machine.txt`). Client and server share that thread, so every number is for both ends
together: connect over loopback, TLS 1.3 handshake with an ECDSA P-256 certificate, one
byte each way, close.

giong-tls offers X25519MLKEM768 first, on *ring*'s X25519 and an ML-KEM-768 of its own
(`giong-tls/src/pq`), which runs code compiled for AVX2 where the processor has it. The
rows it is compared with: the same without that code ("no AVX2": a build with
`--cfg giong_pq_portable`, what a processor without AVX2 and another architecture run),
giong-tls with `GIONG_TLS_KX=classical` (X25519, what it offered before), tokio-rustls
0.26 with rustls' defaults (aws-lc-rs, which also prefers X25519MLKEM768) and
tokio-rustls on *ring* (X25519). rustls 0.23.47 does the handshake in all of them.

Files: `instructions.tsv`, `wall.tsv` (median and fastest of nine rounds),
`wall-rounds.tsv` (every round), `kem.tsv` and `kem-instructions.tsv` (ML-KEM-768
alone), `kem-before.txt` (the same for the code as it was), `sha256.txt` (SHA-256 in a
resumed handshake with either key exchange),
`zero-fill.txt` (what callgrind makes of zeroing a buffer).

## Instructions per connection (callgrind)

| stack | key exchange | full handshake | resumed handshake |
|---|---|---|---|
| giong-tls | X25519MLKEM768, own ML-KEM | 4,560,911 | 2,993,429 |
| giong-tls | the same, no AVX2 | 5,112,589 | 3,545,719 |
| giong-tls | X25519 | 3,836,677 | 2,184,004 |
| tokio-rustls, aws-lc-rs | X25519MLKEM768 | 4,348,920 | 2,885,267 |
| tokio-rustls, *ring* | X25519 | 3,882,813 | 2,289,304 |

(giong-tls on io_uring; on epoll its counts are within 0.1% of these.)

- The post-quantum exchange adds 0.72 M instructions to a full handshake (+18.9%) and
  0.81 M to a resumed one (+37.1%, of a smaller total: a resumed handshake skips the
  certificate, not the key exchange). Before the code for AVX2 it added 1.28 M and
  1.37 M (+33.4% and +62.5%): a post-quantum handshake runs 10.9% fewer instructions
  than it did (5,120,767) and a resumed one 15.7% fewer (3,550,328; this file's
  table as of a6e39cfd, same machine model).
- **Still a loss against aws-lc-rs, a smaller one:** tokio-rustls with aws-lc-rs runs
  4.6% fewer instructions than giong-tls for a full post-quantum handshake and 3.6%
  fewer for a resumed one (it was 15.1% and 18.7%). ML-KEM is no longer where: alone it
  runs as many instructions in giong as in aws-lc-rs (below). That row uses aws-lc-rs
  for the rest of the handshake too (signatures, X25519, hashing, records) where
  giong-tls uses *ring*; which of those the remaining 0.21 M and 0.11 M are is not
  measured here.
- Of giong's 0.81 M (callgrind, resumed), 0.55 M are ML-KEM and 0.24 M are SHA-256,
  which runs that much more with hellos 2.3 kB longer (`sha256.txt`; under callgrind
  *ring* runs its AVX code for SHA-256, and what the processor's own SHA instructions
  make of it is not measured).
- Without AVX2 the counts are those of before, within 0.2%.
- With X25519 giong-tls runs 1.2% fewer instructions than tokio-rustls on *ring* for a
  full handshake and 4.6% fewer for a resumed one.
- When the post-quantum exchange went in, every giong-tls row carried about 130,000
  instructions more: giong-tls zeroed room for a whole record, 18,437 bytes, each time
  rustls had handshake data to hand over, seven times per connection. That is gone
  (`changelog.d/perf-tls-handshake-room.md`), and it was worth less than the count:
  callgrind counts the one repeated instruction that zeroes a buffer (`rep stosb`) once
  per byte, 18,488 instructions for a fill that takes 0.13 µs (`zero-fill.txt`). The same
  holds for any count here that a large copy or fill is part of.

## ML-KEM-768 alone

One key exchange is a key pair (the client), an encapsulation to its public half (the
server) and a decapsulation (the client). `bench-tls-handshake kem` runs each alone:
giong's is the text of `giong-tls/src/pq` compiled into the benchmark, aws-lc-rs' is
called as rustls calls it. Microseconds, the median of 3,000 timings of 20 operations
(the fastest in brackets), and instructions for the three together.

| ML-KEM-768 | key pair | encapsulation | decapsulation | the three | instructions |
|---|---|---|---|---|---|
| giong | 14.60 (13.39) | 17.53 (14.87) | 11.94 (10.88) | 44.1 (39.1) | 554,852 |
| giong, no AVX2 | 23.69 (22.42) | 28.40 (25.45) | 16.88 (16.09) | 69.0 (64.0) | 1,106,033 |
| giong before | 23.66 (22.76) | 27.98 (26.75) | 19.14 (17.87) | 70.8 (67.4) | 1,111,900 |
| aws-lc-rs | 12.69 (12.05) | 13.28 (12.99) | 16.14 (15.31) | 42.1 (40.4) | 556,266 |

- With AVX2 giong's ML-KEM-768 is level with aws-lc-rs' for a key exchange: 44.1 µs
  against 42.1 by the medians, 39.1 against 40.4 by the fastest timings, 554,852
  instructions against 556,266. Its key pair and encapsulation are slower than
  aws-lc-rs' and its decapsulation faster.
- "giong before" is the code as it was (`kem-before.txt`: the middle of three runs,
  and the fastest timings of the three): a key exchange takes 38% less time now by the
  medians, 42% less by the fastest timings, and 50% fewer instructions.
- Without AVX2 it takes 3% to 5% less time than before, from wiping secrets eight
  bytes at a time; its instructions are 0.5% fewer.
- What the AVX2 code is: every kernel of ML-KEM (the transforms, products, sampling,
  compression, encoding) and Keccak compiled a second time for AVX2 and BMI from the
  same safe text, which makes them handle 16 coefficients at a time instead of 8 and
  takes a Keccak permutation from 0.35 µs to 0.27; and Keccak on four states at once
  with AVX2 intrinsics, 0.53 µs for four, for the eight of nine matrix entries and the
  noise that can be sampled side by side (`kem.tsv` has the permutations' rows, a
  hundred at a time). Of a key exchange's 104 permutations, 36 remain one at a time
  (the hashes of the key and of the ciphertext, one stream each, and the ninth entry of
  the matrix) and 68 are done as 18 of four.

## Time per connection

Median of nine rounds of 2,000 connections, in microseconds (fastest round in brackets).
The VM is shared: the slowest round of a row is 15% to 63% slower than its fastest, so
only large differences mean anything here, and the fastest rounds are the steadier
figure. Times compare within this table, not with tables published before: the machine
is not the same one from run to run.

| stack | key exchange | driver | full handshake | resumed handshake |
|---|---|---|---|---|
| giong-tls | X25519MLKEM768, own ML-KEM | io_uring | 482.8 (449.8) | 314.1 (295.0) |
| giong-tls | X25519MLKEM768, own ML-KEM | epoll | 512.8 (480.2) | 303.9 (286.5) |
| giong-tls | the same, no AVX2 | io_uring | 502.0 (480.9) | 340.4 (306.4) |
| giong-tls | X25519 | io_uring | 404.0 (373.3) | 235.7 (214.8) |
| giong-tls | X25519 | epoll | 401.1 (378.3) | 239.7 (222.8) |
| tokio-rustls, aws-lc-rs | X25519MLKEM768 | epoll | 535.5 (477.1) | 344.5 (312.0) |
| tokio-rustls, *ring* | X25519 | epoll | 439.4 (414.1) | 281.3 (258.5) |

- The post-quantum exchange costs giong-tls about 78 µs of CPU time per connection for
  both ends together (io_uring: 483 against 404 µs for a full handshake and 314 against
  236 for a resumed one by the medians, 450 against 373 and 295 against 215 in the
  fastest rounds). ML-KEM alone is 44 µs of that; the rest, hashing and moving hellos
  2.3 kB longer, is not timed apart here.
- Against tokio-rustls with aws-lc-rs giong-tls on io_uring is 6% ahead in the fastest
  rounds for a post-quantum handshake, full and resumed (450 and 477 µs, 295 and 312),
  and 10% and 9% by the medians (483 and 536, 314 and 345): at the edge of what this
  machine can tell, and its epoll row is level with tokio-rustls for a full handshake
  (480 and 477). With X25519 it is 10% and 17% ahead of tokio-rustls on *ring* (373 and
  414, 215 and 259).
- Without AVX2 a handshake takes 19 and 26 µs longer by the medians (502 and 340), 31
  and 11 in the fastest rounds (481 and 306); ML-KEM alone takes 25 µs longer.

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
bench/tls-handshake/target/release/bench-tls-handshake kem giong 3000
```
