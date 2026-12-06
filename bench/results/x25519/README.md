# giong's own X25519, alone and in a TLS handshake

Produced by `bench/x25519.sh` (method in its header) with `BEFORE` set to a checkout of
main at 748c635, the commit this change starts from, on a cloud VM: 4 vCPU Intel Xeon
with ADX and AVX-512, Linux 6.18, Rust 1.97.0, valgrind 3.22.0, one thread pinned to CPU 2
(`machine.txt`). The VM is shared: a row's rounds spread by up to 10%
(`handshake-wall-rounds.tsv`), so only the larger differences below mean anything.

giong-tls and giong-quic now compute X25519 with their own code (`src/pq/x25519.rs`) in
place of *ring*'s, for the classical half of X25519MLKEM768 and for the plain X25519
group. On x86-64 processors with BMI2, ADX and AVX2 (Intel from Broadwell, AMD from Zen)
it runs the ladder as one block of assembly with `mulx`, `adcx` and `adox`; elsewhere,
the Rust code of the rows marked "portable" (measured here with `--cfg
giong_pq_portable`). `GIONG_TLS_KX=classical` keeps *ring*'s.

Files: `x25519.tsv` (microseconds, median and fastest of 3,000 timings of 20 operations),
`x25519-instructions.tsv` (callgrind), `handshake-instructions.tsv`, `handshake-wall.tsv`
(median and fastest of nine rounds of 2,000 connections) and `handshake-wall-rounds.tsv`
(every round).

## X25519 alone

`public` makes a public key (the fixed-base multiplication), `agree` the shared secret
with a peer's key (the variable-base one), `both` is a server's side of a key exchange.
giong's `both` is `public_key_and_agree`, which shares one inversion between the two; a
client makes its public key first and agrees once the server answers, so its side is
`public` plus `agree`. aws-lc-rs computes the public key whenever it makes a private key,
so its `agree` row holds a `public` too: compare it on `both`.

| X25519, µs | public | agree | both (a server) | public + agree (a client) |
|---|---|---|---|---|
| giong | 7.45 (7.07) | 20.79 (19.84) | 26.44 (24.89) | 28.2 |
| giong, portable | 10.28 (9.71) | 32.53 (30.45) | 40.08 (37.46) | 42.8 |
| *ring* | 19.14 (18.13) | 29.97 (28.46) | 48.62 (46.44) | 49.1 |
| aws-lc-rs | 6.68 (6.46) | 25.74 (24.29), with a public | 26.30 (24.90) | 25.7 |

| X25519, instructions | public | agree | both |
|---|---|---|---|
| giong | 76,903 | 250,310 | 299,532 |
| giong, portable | 180,386 | 460,897 | 613,755 |
| *ring* (without ADX: see below) | 199,726 | 475,930 | 675,481 |
| aws-lc-rs | 94,641 | 425,471, with a public | 425,631 |

- **Against *ring*, which it replaces:** a server's side takes 26.4 µs instead of 48.6
  (46% less), a client's 28.2 instead of 49.1 (43% less). The public key takes 7.5 µs
  instead of 19.1, the shared secret 20.8 instead of 30.0.
- **Against aws-lc-rs:** level on a server's side (26.4 against 26.3 µs) with 30% fewer
  instructions; **a loss of about 10% on a client's side** (28.2 against 25.7 µs): the
  public key takes 7.5 µs against 6.7, and the shared secret alone, which aws-lc-rs does
  not time apart, about 20.8 against 19.1 (its `both` minus its `public`).
- **The portable code loses to *ring* on the shared secret alone** (32.5 against 30.0
  µs here, 8% more, with 3% fewer instructions than *ring* counts without ADX) and wins on
  the public key (10.3 against 19.1), so a key exchange still takes less: 40.1 against
  48.6 µs for a server, 42.8 against 49.1 for a client. It is what a processor without
  ADX and other architectures (arm64) run; it was not measured on arm64.
- The public keys read a table of 39 KiB, built once per process: the first public key
  of a process took 0.35 to 0.45 ms here (five runs), the next ones 7.5 µs.
- Valgrind hides ADX from `cpuid`. giong's counted rows are of a build with `--cfg
  giong_bench_adx`, which takes the assembly whatever `cpuid` says (benchmarks only).
  aws-lc-rs runs its `mulx`/`adx` code under Valgrind anyway; *ring* asks `cpuid` and
  counts its code without ADX, which is why its counts are higher than its timings
  suggest.

## TLS 1.3 handshakes

Client and server on one thread over loopback (bench/tls-handshake): connect, handshake
with an ECDSA P-256 certificate, one byte each way, close. Both ends together, io_uring.

| stack | key exchange | full, µs | resumed, µs | full, instructions | resumed, instructions |
|---|---|---|---|---|---|
| giong-tls | X25519MLKEM768, own X25519 | 301.0 (287.6) | 167.7 (154.9) | 3,749,609 | 2,172,591 |
| giong-tls before (main) | X25519MLKEM768, *ring*'s X25519 | 333.9 (320.4) | 198.9 (193.4) | 4,473,181 | 2,897,183 |
| giong-tls, `GIONG_TLS_KX=classical` | X25519, *ring*'s | 304.1 (291.3) | 169.5 (161.1) | 3,855,668 | 2,204,153 |
| tokio-rustls, aws-lc-rs | X25519MLKEM768 | 369.8 (354.4) | 243.8 (236.7) | 4,340,211 | 2,890,131 |
| tokio-rustls, *ring* | X25519 | 316.2 (307.7) | 198.7 (189.7) | 3,885,332 | 2,290,089 |

- **The post-quantum handshake is 10% faster than before for a full handshake** (301.0
  against 333.9 µs) **and 16% for a resumed one** (167.7 against 198.9).
- **Against tokio-rustls with aws-lc-rs, the loss in instructions is gone:** giong-tls
  now runs 13.6% fewer for a full post-quantum handshake (3.75 M against 4.34 M; it ran
  2.7% more before) and 24.8% fewer for a resumed one. In time it is 19% faster full
  (301.0 against 369.8 µs) and 31% faster resumed (167.7 against 243.8).
- A post-quantum handshake on giong-tls now takes what its classical one on *ring*'s
  X25519 takes (301.0 against 304.1 µs, 167.7 against 169.5: within the spread), and
  less than tokio-rustls' classical one on *ring* (316.2 and 198.7).
- The instruction counts of the rows on *ring*'s X25519 are of its code without ADX
  (above), so the drop from "before" is larger in instructions (16%) than in time (10%).
