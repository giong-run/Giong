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
| canada | 390 vs 206 MB/s, 1.89x | 1074 vs 845 MB/s, 1.27x | 5,349,978 vs 21,942,538 B, 4.10x less | 56,080 vs 57,687 |
| citm_catalog | 714 vs 456 MB/s, 1.57x | 3695 vs 3307 MB/s, 1.12x | 2,121,133 vs 5,954,623 B, 2.81x less | 40,063 vs 53,652 |
| twitter | 473 vs 336 MB/s, 1.41x | 2711 vs 1902 MB/s, 1.43x | 1,394,098 vs 2,622,845 B, 1.88x less | 21,235 vs 23,904 |
| JSON-RPC call, parse and reply | 1443 vs 1848 ns, 1.28x | | | |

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
- serde_json also deserializes typed structs, which giong-json does not do.
