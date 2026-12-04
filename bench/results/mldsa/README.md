# ML-DSA certificate chains in TLS 1.3

What an ML-DSA-65 certificate chain costs a TLS 1.3 client compared with
an ECDSA P-256 one, with giong-tls' own ML-DSA verification (on *ring*)
and with aws-lc-rs' (rustls' other provider). Made by `bench/mldsa.sh`
(method at its top) on the machine in `machine.txt`: a shared 4-vCPU cloud
VM, so times are only good for comparing rows of one run.

Each chain is root, intermediate, leaf, made by OpenSSL 3.5
(`bench/mldsa/certs`); the server sends leaf and intermediate, so the
client checks three signatures. The server is rustls on aws-lc-rs (giong
does not sign with ML-DSA yet), X25519, full handshakes in memory.

## Bytes of one handshake (`bytes.tsv`)

| Chain | Client → server | Server → client |
|---|---:|---:|
| ECDSA P-256 | 298 | 1,366 |
| ML-DSA-65 | 298 | 14,862 |

ML-DSA-65 adds 13.5 KB to the server's first flight: each certificate
carries a 1,952-byte key and a 3,309-byte signature, and CertificateVerify
another 3,309 bytes. Over TCP with an initial window of 10 segments
(14,600 bytes) the flight just exceeds one window: one more round trip on
a cold connection with a 1,460-byte MSS.

## The client's work (`instructions.tsv`, `wall.tsv`)

| Chain | Client | Instructions | µs, client (median) | µs, both ends |
|---|---|---:|---:|---:|
| ECDSA P-256 | giong (*ring*) | 3,090,335 | 241.9 | 355.2 |
| ECDSA P-256 | aws-lc-rs | 3,043,050 | 250.3 | 338.6 |
| ML-DSA-65 | giong (*ring* + own ML-DSA) | 3,820,238 | 281.6 | 537.8 |
| ML-DSA-65 | aws-lc-rs | 3,102,618 | 253.0 | 491.1 |

With giong, an ML-DSA-65 chain costs the client 16% more time than a
P-256 one (24% more instructions). The same chain costs rustls on
aws-lc-rs 11% less time than it costs giong: a loss, from the verification
below. "Both ends" includes the server's ML-DSA-65 signing (aws-lc-rs),
which is most of the difference between the chains there.

## One verification (`verify.tsv`)

| Set | giong | giong, no AVX2 | aws-lc-rs |
|---|---:|---:|---:|
| ML-DSA-44 | 34.5 µs, 502 k instr | 57.3 µs, 1.18 M | 23.8 µs, 343 k |
| ML-DSA-65 | 54.5 µs, 810 k instr | 94.2 µs, 1.94 M | 39.8 µs, 566 k |
| ML-DSA-87 | 86.0 µs, 1.24 M instr | 157.8 µs, 3.27 M | 62.1 µs, 890 k |

giong's verification is 37-45% slower than aws-lc-rs' (median times). Its
cost is Keccak (the matrix on four states at once with AVX2, then the
scalar hash of the public key), then the NTTs, which run on 32-bit
coefficients with 64-bit products and do not vectorise as aws-lc's
hand-written AVX2 does. An AVX2 NTT and rejection sampling are the next
steps if the gap matters; a handshake verifies three signatures, so the
gap is about 30 µs of a client's 280.

Earlier runs of the same build on the same VM gave 49 µs for giong's
ML-DSA-65 (aws-lc-rs 40 µs): the VM's speed changes between runs.
