# Request and response heads, eight bytes at a time

Change: `giong-http/src/parse.rs`, and a new `bench/instr` case, `http1-browser`
(`changelog.d/perf-header-scan.md`).

A browser's request is not the `bench/instr` `http1` request. Chrome sends about 15 header
fields, 767 bytes, with a long `user-agent`, `accept`, `sec-ch-ua` and `cookie`. Serving
one on main b123975 cost 21,097 instructions on io_uring against 6,494 for `http1`, three
times as much, and nearly all of the difference was looking at the head byte by byte.
That happened three times over: once for the `\n` that ends the head, once for the colon
after each name, and once for each value's check for control bytes.

Now:

- `find_byte` looks for one byte eight at a time (one 64-bit word: XOR with the byte
  repeated, then the "has a zero byte" test; the lowest flag is the first match in a
  little-endian load, since a borrow only flags bytes above a real zero). It finds the
  `\n` that ends a head and the colon of each field line;
- `has_control` tells whether a word has a control byte (below 0x20, so CR, LF and tab
  among them) or DEL. That is the "has a byte less than n" test, which is exact for
  n <= 128, plus a zero test for DEL. A field value is skipped eight bytes at a time until
  a word has one, and only that word is looked at byte by byte. The same check runs over
  every HTTP/2 and HTTP/3 field value (`is_field_value`);
- trailing spaces and tabs are cut from a value once its CR is found, instead of being
  tracked on every byte.

Every head gets the same verdict as before. The differential test that compares the
quick parser with the careful one now also runs long fields, and new tests check
`has_control` and `find_byte` at every position of a word for every control byte and
DEL, and check that `is_field_value` refuses every control byte but tab at any position.

## bench/instr

`scripts/instr.py measure --rounds 3` on main b123975 (which has #573) and on the change,
the same 4-vCPU cloud VM (Intel Xeon 6975P-C, Linux 6.18, rustc 1.97.0, valgrind 3.22.0).
Main has no `http1-browser` case, so its row comes from main's parser with only the new
case added (`instr-main-browser.txt`). Output: `instr-main.txt`, `instr-change.txt`;
every round: `instr-*-raw.csv`.

| case | io_uring, main | change | | epoll, main | change | |
|---|---:|---:|---:|---:|---:|---:|
| `http1-browser` | 21,096.8 | 13,958.0 | −33.8% | 21,873.1 | 14,737.3 | −32.6% |
| `http1-client` | 18,033.9 | 16,984.8 | −5.8% | 19,038.0 | 17,987.9 | −5.5% |
| `https` | 28,918.2 | 27,863.7 | −3.6% | 29,911.5 | 28,848.2 | −3.6% |
| `h2-streams` | 216,506.0 | 212,276.1 | −2.0% | 217,670.4 | 213,343.6 | −2.0% |
| `h2` | 27,122.3 | 26,685.4 | −1.6% | 28,147.2 | 27,716.3 | −1.5% |
| `web` | 9,026.0 | 8,917.2 | −1.2% | 9,844.8 | 9,740.0 | −1.1% |
| `http1` | 6,494.3 | 6,418.6 | −1.2% | 7,316.5 | 7,238.4 | −1.1% |

Every other instruction row is the same count within 0.05% on both drivers. Allocations are
unchanged everywhere, and so are the heap rows of the idle cases. Their resident-set rows
move by page noise (io_uring `idle-h2` +1.1%, within the 10% tolerance).

The client cases gain more than `http1` because the client parses the server's response
head too: `http1-client` scans two heads per request.

## How to reproduce

```sh
scripts/instr.py measure --rounds 3            # on main, then on the change
```

For the browser row on main, copy the change's `bench/instr/src/cases.rs` onto main and
run `scripts/instr.py measure --rounds 3 --cases http1-browser`.
