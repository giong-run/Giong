# The constant-time check on older compilers

`scripts/ct.sh` checks giong's own cryptography (`giong-tls/src/pq`, and its copy in
giong-quic) two ways: the tests run under Valgrind with every secret marked undefined, so a
branch or an index that depends on one is reported; and the compiled module is scanned for
division instructions, which take a time that depends on their operands. Both are
properties of the machine code, so of the compiler. Until 2026-12-12 the check ran with one
compiler, the stable one CI pins.

This folder is the first run with others (4-vCPU virtual machine, Linux 6.18, Valgrind
3.22, `main` at 1.6.19, `1d5bbea`).

## What can run where

| Compiler | Why this one | What runs |
|---|---|---|
| Rust 1.100.1 | CI's stable | the whole check |
| Rust 1.88.0 | the oldest that builds the tests (a development dependency's `time 0.3.55` needs it), and the last before the AVX-512 code is compiled in (1.89) | the whole check (`scripts/ct.sh old`) |
| Rust 1.80.0 (giong-tls) and 1.85.0 (giong-quic) | each crate's minimum compiler | the division scan on the library alone, built with cargo's default release profile, as a service on that compiler links it (`scripts/ct.sh libs`) |

## What it found

[libs-before.txt](libs-before.txt): three division instructions, in ML-DSA's AVX2
transform, with Rust 1.80 and with 1.85, none with 1.100:

| Function | Rust 1.80 (giong-tls) | Rust 1.85 (giong-quic) | Rust 1.100 |
|---|---|---|---|
| `pq::mldsa::avx2::ntt` | 1 | 1 | 0 |
| `pq::mldsa::avx2::inverse_ntt` | 2 | 2 | 0 |

The loops stepped through a polynomial of 256 coefficients one block of `2 * len` at a
time, and the older LLVM worked out how many blocks that is with a `div`; the newer one
uses a shift. The operands are public (256 and the layer's length), so no secret was
exposed. The rule is still that the module holds no division, because a scan cannot tell a
public operand from a secret one. The loops now count their blocks
([libs-after.txt](libs-after.txt): none on any of the three compilers), and the whole check
passes on 1.100.1 and on 1.88.0.

## What it cost

Instructions of one ML-DSA verification with the AVX2 code, counted by callgrind as
`bench/mldsa.sh` counts them (250 verifications minus 50, over 200), three runs each
([verify-instructions.tsv](verify-instructions.tsv)). The inputs are random, so runs
differ by up to 4%; the medians differ by less:

| Set | Before | After | Difference of the medians |
|---|---|---|---|
| ML-DSA-44 | 344,050 | 342,532 | -0.4% |
| ML-DSA-65 | 553,579 | 545,551 | -1.5% |
| ML-DSA-87 | 840,183 | 840,898 | +0.1% |

No change that this measurement can see.

## What it does not cover

Compilers between the ones named; other optimisation levels than the release profile's;
arm64 with an older compiler (the arm64 job runs the stable one); and the Valgrind half of
the check below Rust 1.88, where the tests do not build.
