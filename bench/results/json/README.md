# giong-json against serde_json

`bench/json.sh` on the machine in machine.txt: one thread pinned to a CPU, release
builds with LTO, serde_json 1.0.154 with `preserve_order` (as giong-cli uses it) and
`float_roundtrip`. Documents from serde-rs/json-benchmark at a fixed commit, checked by
SHA-256.

- raw.tsv: every round (3), each row the fastest of 60 runs per library, alternated.
- best.tsv: each library's best round per row; ratio is how many times better giong-json
  is (above 1, giong-json wins).

| Document | Parse | Write | Heap held | Allocations |
|---|---|---|---|---|
| canada | 375 vs 208 MB/s, 1.80x | 1282 vs 777 MB/s, 1.65x | 5,349,978 vs 21,942,538 B, 4.10x less | 56,080 vs 57,687 |
| citm_catalog | 863 vs 404 MB/s, 2.14x | 3581 vs 2447 MB/s, 1.46x | 2,121,133 vs 5,954,623 B, 2.81x less | 40,063 vs 53,652 |
| twitter | 498 vs 330 MB/s, 1.51x | 2382 vs 1738 MB/s, 1.37x | 1,394,098 vs 2,622,845 B, 1.88x less | 21,235 vs 23,904 |
| JSON-RPC call, parse and reply | 1353 vs 1733 ns, 1.28x | | | |

Typed rows (`parse-struct`, `write-struct`): the document read into and written from the
structs of serde-rs/json-benchmark, `giong_json::serde::{from_str, to_vec}` against
`serde_json::{from_str, to_vec}`, both checked to write the same text first.

| Document | Read a struct | Write a struct |
|---|---|---|
| canada | 791 vs 479 MB/s, 1.65x | 1500 vs 1440 MB/s, 1.04x |
| citm_catalog | 1840 vs 1222 MB/s, 1.51x | 7605 vs 6739 MB/s, 1.13x |
| twitter | 1226 vs 1237 MB/s, 0.99x | 2954 vs 2024 MB/s, 1.46x |

Parse time includes dropping the value, as a server does after each request.

## Losses and caveats

- This is a shared 4-core cloud VM. Write speeds varied more than parse speeds between
  runs: citm_catalog writes measured from 0.98x (one unpinned run) to 1.45x while the
  crate was tuned; the table is the run committed here.
- Allocation counts are nearly equal on canada and within 1.13-1.34x elsewhere: every
  string and every array still needs its own allocation. The heap difference comes from a
  32-byte `Value` (serde_json's is 72 with `preserve_order`), arrays and objects allocated
  at their exact size, and no hash index for objects of up to eight keys.
- Instructions, from callgrind on 20 parses of twitter (`json/src/bin/prof.rs`, dropping
  included): 409.5 M for giong-json against 460.0 M for serde_json, 11% fewer; more of
  the gain on this machine is from fewer bytes touched than from fewer instructions.
- Reading twitter into its structs is a tie (0.99x here, 1.01x to 1.03x in earlier runs).
  Branch simulation (cachegrind, 50 reads) shows 441 M instructions against 432 M and
  5.4 M mispredicted branches against 4.2 M, most of the difference in indirect jumps.
- Writing canada's structs was 0.91x until the trailing-zero count of an `f32`'s digits
  was made branchless (1.73 M of 2.0 M mispredictions were that one branch); now 1.04x.
