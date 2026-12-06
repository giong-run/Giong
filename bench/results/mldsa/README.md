# ML-DSA certificate chains in TLS 1.3

What an ML-DSA-65 certificate chain costs a TLS 1.3 client compared with
an ECDSA P-256 one, with giong-tls' own ML-DSA verification (on *ring*)
and with aws-lc-rs'. Made by `bench/mldsa.sh` (method at its top) on the
machine in `machine.txt`: a shared 4-vCPU cloud VM with AVX-512, so times
are only good for comparing rows of one run. The same script run on main
just before the AVX2 and AVX-512 code (f19e4d9), in the same hour, is in
[`../pq-avx/before/mldsa`](../pq-avx/before/mldsa): the "before" figures
come from there.

Each chain is root, intermediate, leaf, made by OpenSSL 3.5
(`bench/mldsa/certs`); the server sends leaf and intermediate, so the
client checks three signatures. In the rows `mldsa65-elided` the server
sends the leaf alone and the client trusts the intermediate as its anchor
(below), so it checks two. The server is rustls on aws-lc-rs (giong's own
signing came later: [`../mldsa-sign`](../mldsa-sign/README.md)), X25519, full
handshakes in memory.

## One verification (`verify.tsv`)

Microseconds, median of 2,000 timings of 20 verifications of a 64-byte
message, and instructions per verification.

| Set | giong | giong, AVX2, no AVX-512 | giong, no AVX2 | giong before (main) | aws-lc-rs |
|---|---:|---:|---:|---:|---:|
| ML-DSA-44 | 17.2 µs, 327 k | 22.2 µs, 333 k | 55.4 µs, 1.11 M | 35.1 µs, 494 k | 23.6 µs, 339 k |
| ML-DSA-65 | 27.2 µs, 536 k | 35.6 µs, 537 k | 91.4 µs, 1.84 M | 54.4 µs, 815 k | 39.9 µs, 577 k |
| ML-DSA-87 | 41.5 µs, 825 k | 56.7 µs, 812 k | 153.6 µs, 3.12 M | 83.9 µs, 1.22 M | 62.0 µs, 904 k |

- **The loss is closed.** Before, giong's verification was 36% to 47%
  slower than aws-lc-rs'. Now it is 27% to 33% faster (ML-DSA-65: 27.2
  against 39.9 µs), and on a processor with AVX2 alone 6% to 11% faster
  (35.6 µs). It takes half the time it took before.
- What did it, one step at a time on this VM (ML-DSA-65): the NTT, its
  inverse and the products in the NTT domain with AVX2 intrinsics (eight
  coefficients a register; a Montgomery product takes the even and odd
  lanes through `vpmuldq` apart), sampling the matrix eight candidates at
  a time, and unpacking z, t1 and w1 with fixed widths: 54.4 to 35.1 µs.
  Keccak on four states compiled for AVX-512VL (where Rust 1.89 or later
  builds it): to 28.5. The last two entries of ML-DSA-65's 30-entry matrix
  on four states too instead of one at a time: to 27.0.
- Every new kernel gives the same numbers, bit for bit, as the plain code
  it stands for: `wide_matches_plain` compares the NTTs, products and
  sampling on random inputs, and the ACVP vectors, the OpenSSL 3.5 chain
  and the fuzz target against libcrux go through both codes as before.
- callgrind (valgrind 3.22) has no AVX-512: its counts are of the AVX2
  code on every row. What is left is mostly Keccak: one permutation of one
  state takes as long as four with AVX-512, and the hash of the public key
  (15 blocks), μ and the final check of c̃ are one stream each.

## The client's work (`instructions.tsv`, `wall.tsv`)

| Chain | Client | Instructions | µs, client (median) | µs, both ends |
|---|---|---:|---:|---:|
| ECDSA P-256 | giong (*ring*) | 3,090,385 | 242.4 | 354.6 |
| ECDSA P-256 | aws-lc-rs | 3,043,100 | 247.7 | 335.2 |
| ML-DSA-65 | giong (*ring* + own ML-DSA) | 2,981,279 | 194.2 | 446.8 |
| ML-DSA-65 | giong before (main) | 3,820,264 | 301.5 | 582.1 |
| ML-DSA-65 | aws-lc-rs | 3,102,371 | 240.4 | 469.9 |
| ML-DSA-65, intermediate elided | giong | 2,208,903 | 153.6 | 399.0 |
| ML-DSA-65, intermediate elided | aws-lc-rs | 2,286,009 | 188.2 | 411.5 |

- **An ML-DSA-65 chain now costs a giong client less than an ECDSA P-256
  one:** 194.2 against 242.4 µs (20% less), and 19% less than rustls on
  aws-lc-rs with the same chain (240.4 µs). Before, it cost giong 25% more
  than aws-lc-rs (301.5 against 241.3 µs in the same hour).
- "Both ends" includes the server's ML-DSA-65 signing (aws-lc-rs), which
  is most of the difference between the chains there.

## Bytes of one handshake (`bytes.tsv`, `compression.tsv`)

| Chain | Client → server | Server → client |
|---|---:|---:|
| ECDSA P-256 | 298 | 1,364 |
| ML-DSA-65 | 298 | 14,862 |
| ML-DSA-65, intermediate elided | 298 | 9,312 |

ML-DSA-65 adds 13.5 KB to the server's first flight: each certificate
carries a 1,952-byte key and a 3,309-byte signature, and CertificateVerify
another 3,309 bytes. Over TCP with an initial window of 10 segments
(14,480 bytes of payload with a 1,448-byte MSS) the flight just exceeds
one window: one more round trip on a cold connection. This is still a loss
for a full chain, and the fixes are about which certificates are sent:

- **Certificate compression (RFC 8879) does not fix it.** On this chain's
  Certificate message (11,140 bytes) zlib saves 186 bytes, brotli 232 and
  zstd 235 (`compression.tsv`, `bench/cert-compression.py`): keys and
  signatures are random-looking bytes, and only the names and extensions
  around them compress. The flight stays above one window (about 14,630
  bytes). With P-256 the same compressors save 24% to 26%.
- **Intermediate elision does, today.** When the client trusts the
  intermediate itself (`TlsConnector::with_root_pem` with the
  intermediate's PEM) and the server sends its leaf alone (a PEM with the
  leaf only), the flight is 9,312 bytes, well inside one window, and the
  client checks two signatures instead of three: 153.6 µs. That is what a
  private PKI (a service mesh, internal mTLS) can do without any change to
  TLS; the cost is distributing a new intermediate to clients before it
  is used. draft-ietf-tls-trust-anchor-ids (draft 06, September 2026)
  makes the same choice negotiable on the public web: the client lists the
  anchors it has, the server picks the shortest path they allow, with one
  retry when the list was wrong. rustls does not implement it.
- **Merkle Tree Certificates** (draft-ietf-plants-merkle-tree-certs, draft
  06, September 2026) remove the CA signatures altogether: one key, one
  signature (CertificateVerify) and an inclusion proof under 1 KB, about
  6 KB of certificate and signatures for ML-DSA-65. Chrome accepts post-quantum certificates on the web
  only as MTCs; Cloudflare and Let's Encrypt plan to issue them from 2027.
  Neither rustls nor any CA issues them yet.
