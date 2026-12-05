# What a post-quantum key exchange costs a new connection

Produced by `bench/tls-handshake.sh` (method in its header) on a cloud VM: 4 vCPU Intel
Xeon with AVX-512, Linux 6.18, Rust 1.97.0, valgrind 3.22.0, one thread pinned to CPU 2
(`machine.txt`). Client and server share that thread, so every number is for both ends
together: connect over loopback, TLS 1.3 handshake with an ECDSA P-256 certificate, one
byte each way, close.

giong-tls offers X25519MLKEM768 first, on *ring*'s X25519 and an ML-KEM-768 of its own
(`giong-tls/src/pq`). On x86-64 it runs AVX2 code where the processor has it (the NTTs and
the sampling of the matrix with intrinsics, Keccak on four states at once with
intrinsics, the other kernels compiled a second time for AVX2 and BMI), and where it also
has AVX-512VL, a copy of the four-state Keccak compiled for it (built by Rust 1.89 and
later; `giong-tls/build.rs`). The rows it is compared with: the same without the AVX-512
copy ("AVX2, no AVX-512": a build with `BENCH_NO_AVX512=1`, what a processor with AVX2
alone runs), without any of that code ("no AVX2": a build with `--cfg
giong_pq_portable`, what a processor without AVX2 and another architecture run),
giong-tls with `GIONG_TLS_KX=classical` (X25519), tokio-rustls 0.26 with rustls' defaults
(aws-lc-rs, which also prefers X25519MLKEM768) and tokio-rustls on *ring* (X25519).
rustls 0.23 does the handshake in all of them.

The same script run on main just before this code (f19e4d9), in the same hour on the same
VM, is in [`../pq-avx/before/tls-handshake`](../pq-avx/before/tls-handshake): the "before"
figures below come from there.

Files: `instructions.tsv`, `wall.tsv` (median and fastest of nine rounds),
`wall-rounds.tsv` (every round), `kem.tsv` and `kem-instructions.tsv` (ML-KEM-768
alone), `kem-before.txt` (ML-KEM before its first AVX2 code, 2026-12-03), `sha256.txt`
(SHA-256 in a resumed handshake with either key exchange), `zero-fill.txt` (what
callgrind makes of zeroing a buffer).

## ML-KEM-768 alone

One key exchange is a key pair (the client), an encapsulation to its public half (the
server) and a decapsulation (the client). `bench-tls-handshake kem` runs each alone:
giong's is the text of `giong-tls/src/pq` compiled into the benchmark, aws-lc-rs' is
called as rustls calls it. Microseconds, the median of 3,000 timings of 20 operations
(the fastest in brackets), and instructions for the three together.

| ML-KEM-768 | key pair | encapsulation | decapsulation | the three | instructions |
|---|---|---|---|---|---|
| giong | 7.67 (7.53) | 8.76 (8.63) | 6.41 (6.31) | 22.8 (22.5) | 450,251 |
| giong, AVX2, no AVX-512 | 9.20 (9.02) | 10.43 (10.32) | 6.82 (6.73) | 26.5 (26.1) | 450,378 |
| giong, no AVX2 | 19.82 (18.81) | 22.43 (21.26) | 14.01 (13.46) | 56.3 (53.5) | 1,116,031 |
| giong before (main) | 12.29 (12.04) | 14.13 (13.90) | 9.55 (9.45) | 36.0 (35.4) | 554,775 |
| aws-lc-rs | 10.70 (10.51) | 11.47 (11.35) | 13.60 (13.41) | 35.8 (35.3) | 554,945 |

- **The losses are closed.** Before, giong's key pair took 15% longer than aws-lc-rs'
  and its encapsulation 23% longer (a server encapsulates: that side lost), though the
  key exchange as a whole was level. Now every operation is faster than aws-lc-rs':
  the key pair by 28%, the encapsulation by 24%, the decapsulation by 53%, the three by
  36% (22.8 against 35.8 µs). On a processor with AVX2 alone, 14%, 9%, 50% and 26%
  (26.5 µs). Instructions: 19% fewer than aws-lc-rs for the three.
- What did it, measured one step at a time on this VM: sampling the matrix with AVX2
  (sixteen candidates from 24 bytes, those below q moved together by a shuffle looked up
  from which they are): key pair 12.1 to 11.0 µs, encapsulation 13.6 to 12.4. The NTT
  and its inverse with AVX2 intrinsics (layers 128 to 16 on whole registers, 8 to 2 on
  32 coefficients in two registers shuffled so that each pair of a layer lies in one
  lane): 11.0 to 9.3 and 12.4 to 10.5, decapsulation 9.5 to 6.8. Keccak on four states
  compiled for AVX-512VL: the hundred permutations of four states 42.8 to 22.9 µs (the
  compiler joins Keccak's operations into three-input logic and turns, and keeps the
  25 lanes in 32 registers instead of spilling 16), key pair 9.3 to 7.7, encapsulation
  10.5 to 8.8.
- Every new kernel gives the same numbers, bit for bit, as the plain code it stands
  for: unit tests compare them on random inputs (`wide_ntts_match_plain`,
  `wide_sampling_matches_plain`, `four_states_at_once_are_each_permuted_as_alone`), and
  the ACVP vectors, Go's accumulated digests and the fuzz target against libcrux run
  through both codes as before.
- callgrind (valgrind 3.22) has no AVX-512: its counts are of the AVX2 code on every
  row.
- One Keccak permutation of one state takes 0.24 µs, as aws-lc's own SHA3-256 does
  here (24.6 and 24.9 µs for 100 blocks): 36 of a key exchange's permutations still run
  one at a time (the hashes of the key and of the ciphertext are one stream each).

## Instructions per connection (callgrind)

| stack | key exchange | full handshake | resumed handshake |
|---|---|---|---|
| giong-tls | X25519MLKEM768, own ML-KEM | 4,472,451 | 2,895,203 |
| giong-tls | the same, before (main) | 4,577,827 | 3,000,607 |
| giong-tls | the same, no AVX2 | 5,136,406 | 3,561,769 |
| giong-tls | X25519 | 3,851,291 | 2,202,678 |
| tokio-rustls, aws-lc-rs | X25519MLKEM768 | 4,352,154 | 2,886,449 |
| tokio-rustls, *ring* | X25519 | 3,883,312 | 2,289,340 |

(giong-tls on io_uring; on epoll its counts are within 0.2% of these.)

- The post-quantum exchange now adds 0.62 M instructions to a full handshake (+16.1%)
  and 0.69 M to a resumed one (+31.4%); before this code 0.73 M and 0.80 M.
- **Still a small loss in instructions against aws-lc-rs, not in time:** tokio-rustls
  with aws-lc-rs runs 2.7% fewer instructions than giong-tls for a full post-quantum
  handshake and 0.3% fewer for a resumed one (4.6% and 3.6% before). ML-KEM is not
  where: alone it runs 19% fewer instructions in giong. That row uses aws-lc-rs for the
  rest of the handshake too (the P-256 signature and its check, X25519, hashing, records)
  where giong-tls uses *ring*. In time giong-tls is ahead (below).
- With X25519 giong-tls runs 0.8% fewer instructions than tokio-rustls on *ring* for a
  full handshake and 3.8% fewer for a resumed one.
- callgrind counts the one repeated instruction that zeroes a buffer (`rep stosb`) once
  per byte, 18,488 instructions for an 18 KiB fill that takes 0.13 µs
  (`zero-fill.txt`): the same holds for any count here that a large copy or fill is part
  of.

## Time per connection

Median of nine rounds of 2,000 connections, in microseconds (fastest round in brackets).
The VM is shared, so only differences larger than the spread of a row's rounds mean
anything (`wall-rounds.tsv`), and times compare within this table and with the "before"
run of the same hour, not with tables published before.

| stack | key exchange | driver | full handshake | resumed handshake |
|---|---|---|---|---|
| giong-tls | X25519MLKEM768, own ML-KEM | io_uring | 337.4 (335.1) | 205.5 (203.5) |
| giong-tls | X25519MLKEM768, own ML-KEM | epoll | 339.0 (336.6) | 207.0 (205.8) |
| giong-tls | the same, AVX2, no AVX-512 | io_uring | 337.6 (335.7) | 208.2 (204.0) |
| giong-tls | the same, no AVX2 | io_uring | 373.6 (369.2) | 240.1 (239.0) |
| giong-tls | the same, before (main) | io_uring | 358.8 (348.8) | 219.4 (217.4) |
| giong-tls | X25519 | io_uring | 302.7 (301.2) | 171.3 (170.4) |
| giong-tls | X25519 | epoll | 304.9 (303.8) | 173.6 (172.5) |
| tokio-rustls, aws-lc-rs | X25519MLKEM768 | epoll | 373.4 (371.8) | 251.5 (250.3) |
| tokio-rustls, *ring* | X25519 | epoll | 325.2 (323.5) | 203.2 (200.8) |

- The post-quantum exchange costs giong-tls 35 µs per connection for both ends
  together (io_uring: 337 against 303 µs for a full handshake, 206 against 171 for a
  resumed one); before this code 54 and 49 µs.
- Against tokio-rustls with aws-lc-rs giong-tls is 10% faster for a full post-quantum
  handshake (337 against 373 µs) and 18% faster for a resumed one (206 against 252);
  before this code 4% and 13%.
- A post-quantum handshake on giong-tls now takes about what an X25519 one takes on
  tokio-rustls with *ring* (337 against 325 µs full, 206 against 203 resumed).
- Without AVX2 a handshake takes 36 and 35 µs longer than with it.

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
