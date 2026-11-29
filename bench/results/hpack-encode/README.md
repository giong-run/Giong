# HTTP/2 header names found when compiling

Change: `giong-http/src/h2/hpack/mod.rs` and its two callers, `giong-http/src/h2/server.rs`
and `giong-http/src/client/h2.rs` (`changelog.d/perf-hpack-encode.md`).

Every HTTP/2 request the client sends has `:method`, `:scheme`, `:authority` and `:path`,
and every response the server sends has `:status`, `date` and usually `content-length`.
Before, the encoder looked each of those names up in the static table for every field it
wrote (a `match` over the name's bytes), then walked the table with
`enumerate().take(end).skip(first)` to find a full match, and called `write_int` even when
the integer fits in the prefix byte, which is nearly always.

Now:

- `hpack::Known` holds a static-table name and the range of its entries, found by a
  `const fn` when giong-http is compiled; a name that is not in the table does not compile.
  `Encoder::known` takes one and skips the lookup. `Encoder::field`, which takes any name,
  still looks it up and shares the rest of the code;
- the table is walked as `STATIC[first..end]`;
- `write_int` is inlined with its one-byte case, and the longer encoding is a separate
  function that is not inlined.

The blocks are the same bytes as before. New tests: `a_known_name_encodes_as_the_same_name_looked_up`
encodes every `Known` with values that are and are not in the table, under every index
mode, twice (so the second one can come from the dynamic table), and compares the bytes
with `Encoder::field`'s; `integers_encode_as_rfc_7541_shows` checks the RFC 7541 C.1
examples and the edges of a prefix, and reads each one back.

## bench/instr

`scripts/instr.py measure --rounds 3` on main 408ed51 merged with #588 (heads scanned eight
bytes at a time), and on that with the change, the same 4-vCPU cloud VM (Intel Xeon
6975P-C, Linux 6.18, rustc 1.97.0, valgrind 3.22.0). Output: `instr-main.txt`,
`instr-change.txt`; every round: `instr-*-raw.csv`.

| case | io_uring, main | change | | epoll, main | change | |
|---|---:|---:|---:|---:|---:|---:|
| `h2` | 26,684.4 | 26,107.8 | −2.2% | 27,716.8 | 27,127.7 | −2.1% |
| `h2-streams` | 212,161.3 | 206,635.7 | −2.6% | 213,364.6 | 207,596.7 | −2.7% |

Every other row is within 0.1% on both drivers: no other case encodes HTTP/2 headers.
Allocations and the heap rows of the idle cases are unchanged.

## How to reproduce

```sh
scripts/instr.py measure --rounds 3            # on main, then on the change
```
