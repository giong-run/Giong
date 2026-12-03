# giong-json

JSON for [giong](https://github.com/giong-run/Giong): parsing, writing and a `json!` macro,
in safe Rust (`#![forbid(unsafe_code)]`) with no dependencies.

> **Not on crates.io yet.** It is written to replace serde_json in giong-mcp and giong-cli,
> which use JSON values only; they move to it in later pull requests, after its first publish.

## Use

```rust
use giong_json::json;

let v = giong_json::parse(r#"{"name": "Gióng", "tags": ["fast"], "stars": 5}"#)?;
assert_eq!(v["name"], "Gióng");
assert_eq!(v["stars"].as_u64(), Some(5));
assert!(v["missing"]["deeper"].is_null()); // indexing never panics on reads

let reply = json!({ "ok": true, "items": [1, 2, 3], "who": v["name"] });
assert_eq!(reply.to_string(), r#"{"ok":true,"items":[1,2,3],"who":"Gióng"}"#);
```

| Item | What it is |
|---|---|
| `parse`, `parse_bytes` | text or UTF-8 bytes (a request body) to a `Value`, with the default limits |
| `Options` | the limits: `max_depth` (128 by default, up to `MAX_DEPTH`, 4096), `max_bytes` (none by default), `allow_duplicate_keys` (off) |
| `to_string`, `to_string_pretty`, `to_vec`, `write_to`, `Display` | a value to compact or indented text, written as serde_json writes it |
| `json!` | a value written as JSON in Rust code; Rust expressions in it are taken by reference (`ToJson`), so they are not moved |
| `Value`, `Map`, `Number` | the document; `Value::pointer` reads RFC 6901 paths |

## Strict by design

giong-json reads JSON as [RFC 8259](https://www.rfc-editor.org/rfc/rfc8259) defines it and
refuses what [I-JSON (RFC 7493)](https://www.rfc-editor.org/rfc/rfc7493) refuses, because
what one parser accepts loosely another reads differently, and that gap is where request
smuggling lives:

- **Repeated keys are refused** (`GIONG-E4306`), compared after escapes are decoded. serde_json
  keeps the last value; turn the check off with `Options::allow_duplicate_keys` to do the same.
- **Lone UTF-16 surrogates** (`"\ud800"`) are refused. So are comments, trailing commas, single
  quotes, `NaN`, a byte order mark and anything after the value.
- **Nesting is limited** (128 levels by default) and the parser does not recurse, so no input
  can overflow the stack.

It passes every case of [JSONTestSuite](https://github.com/nst/JSONTestSuite) (`y_` accepted,
`n_` refused; tests/jsontestsuite.rs) and is checked against serde_json both ways
(tests/differential.rs: what one writes the other reads as the same document, and 20,000
damaged documents are accepted or refused alike) and by a fuzz target that does the same.

## Numbers

Integers that fit `u64` or `i64` are kept as integers. Every other number read from text is
kept exactly as written (inline when it is up to 22 bytes, as almost every float is), so
`1.50`, `1e400` or a 30-digit id are written back digit for digit; `Number::as_f64` rounds
when asked and `Number::as_str` gives the text. Floats made in code are written in the
fewest digits that read back the same, as serde_json writes them.

## Errors

Every error has a code, what exactly is wrong, and where, with a page under
[docs/errors](../docs/errors/README.md#giong-json):

```text
GIONG-E4301: the text is not valid JSON: a comma is followed by no item (line 2, column 11,
byte 13). Fix: send JSON as RFC 8259 defines it: double-quoted strings and keys, commas
between items and none after the last, no comments. See .../docs/errors/E4301.md
```

`ErrorKind` is the stable part to match on: `Syntax`, `Truncated`, `String`, `Number`,
`TooDeep`, `DuplicateKey`, `TooLarge`, `TrailingData` (`GIONG-E4301` to `E4308`).

## Speed and memory

Against serde_json 1.0.154 with `preserve_order` (as giong-cli uses it) and
`float_roundtrip`, one thread, on the usual documents from serde-rs/json-benchmark
(`bench/json.sh`, raw data and machine in [bench/results/json](../bench/results/json)):

| Document | Parse | Write | Heap held by the parsed value |
|---|---|---|---|
| canada (2.2 MB, floats) | 390 vs 206 MB/s, **1.89x** | 1074 vs 845 MB/s, 1.27x | 5.3 vs 21.9 MB, **4.1x less** |
| citm_catalog (1.7 MB, objects) | 714 vs 456 MB/s, **1.57x** | 3695 vs 3307 MB/s, 1.12x | 2.1 vs 6.0 MB, 2.8x less |
| twitter (0.6 MB, text) | 473 vs 336 MB/s, **1.41x** | 2711 vs 1902 MB/s, 1.43x | 1.4 vs 2.6 MB, 1.9x less |
| a JSON-RPC call parsed and answered | 1443 vs 1848 ns, 1.28x | | |

Where it comes from: a `Value` is 32 bytes (serde_json's is 72 with `preserve_order`);
arrays and objects are collected on shared stacks and moved out in one allocation of their
exact size when they close; objects of up to eight keys have no hash index at all, larger
ones a compact one (SipHash with a random key, so crafted keys cannot slow lookups) built
once; strings are scanned eight bytes at a time and UTF-8 is checked once for the whole
input.

Losses and limits, stated:

- **No typed serialization.** There is no `derive`, only `Value`: giong-mcp and giong-cli need
  nothing more. A serde backend is planned separately.
- `Number::as_f64` on a number kept as text parses that text on each call.
- Write speeds vary run to run on this machine more than parse speeds do; citm_catalog writes
  ranged from 0.98x (one unpinned run) to 1.45x across runs while this was written.
- A float exactly halfway between two shortest forms (3645055083840.65625) can be written
  with the other last digit than serde_json chooses; both read back as the same float.
- Numbers past `f64`'s range (`1e400`) are accepted and kept, where serde_json refuses them.

## License

MIT or Apache-2.0, as giong. tests/suite holds files from JSONTestSuite under its own MIT
license (tests/suite/LICENSE).
