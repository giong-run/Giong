# giong-json

JSON for [giong](https://github.com/giong-run/Giong): parsing, writing and a `json!` macro,
in safe Rust (`#![forbid(unsafe_code)]`), with no dependencies by default and serde only
with the `serde` feature.

It is written to replace serde_json in giong-mcp, giong-cli and giong-web.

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

## Typed values with serde

With the `serde` feature, `giong_json::serde` reads any `Deserialize` type from JSON text
and writes any `Serialize` type as JSON text, with no serde_json and no `Value` in between:

```rust
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
struct User<'a> {
    name: &'a str,
    stars: u32,
}

let user: User = giong_json::serde::from_str(r#"{"name": "Gióng", "stars": 5}"#)?;
assert_eq!(giong_json::serde::to_string(&user)?, r#"{"name":"Gióng","stars":5}"#);
```

| Item | What it is |
|---|---|
| `from_str`, `from_slice`, `from_slice_with` | text or UTF-8 bytes to a `T`, with the default `Options` or yours |
| `to_string`, `to_string_pretty`, `to_vec`, `to_vec_pretty`, `write_to` | a `T` to compact or indented JSON, written as serde_json writes it |

Reading is as strict as `parse`: the same errors at the same places for text that is not
JSON, repeated keys refused, nesting limited. JSON that does not fit the type gets
`GIONG-E4309` at the start of the value that does not fit; a NaN or infinite float is
refused when writing (`GIONG-E4310`) where serde_json writes `null`. Strings without
escapes are borrowed, so `&str` fields work. Floats are read correctly rounded in the same
pass that checks the number (serde_json needs `float_roundtrip` for that). `Value`, `Map`
and `Number` implement `Serialize` and `Deserialize`.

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
fewest digits that read back the same, byte for byte as serde_json writes them, by our own
printer (src/shortest.rs): Schubfach as Żmij refines it, one 128-bit multiply by a power of
ten for an `f64` and one 64-bit multiply for an `f32`, no loops, and the digits turned into
text eight at a time in registers. It is checked against serde_json on every `f32` and a
billion random `f64`s. With the `serde` feature, floats are read by our own code too (an
exact fast path, then the Eisel-Lemire algorithm, src/read_float.rs), checked against the
standard library on random and edge cases.

## Errors

Every error has a code, what exactly is wrong, and where, with a page under
[docs/errors](../docs/errors/README.md#giong-json):

```text
GIONG-E4301: the text is not valid JSON: a comma is followed by no item (line 2, column 11,
byte 13). Fix: send JSON as RFC 8259 defines it: double-quoted strings and keys, commas
between items and none after the last, no comments. See .../docs/errors/E4301.md
```

`ErrorKind` is the stable part to match on: `Syntax`, `Truncated`, `String`, `Number`,
`TooDeep`, `DuplicateKey`, `TooLarge`, `TrailingData` (`GIONG-E4301` to `E4308`), and with
the `serde` feature `Mismatch` and `Unwritable` (`E4309`, `E4310`).

## Speed and memory

Against serde_json 1.0.154 with `preserve_order` (as giong-cli uses it) and
`float_roundtrip`, one thread, on the usual documents from serde-rs/json-benchmark
(`bench/json.sh`, raw data and machine in [bench/results/json](../bench/results/json)):

| Document | Parse | Write | Heap held by the parsed value |
|---|---|---|---|
| canada (2.2 MB, floats) | 375 vs 208 MB/s, **1.80x** | 1282 vs 777 MB/s, **1.65x** | 5.3 vs 21.9 MB, **4.1x less** |
| citm_catalog (1.7 MB, objects) | 863 vs 404 MB/s, **2.14x** | 3581 vs 2447 MB/s, 1.46x | 2.1 vs 6.0 MB, 2.8x less |
| twitter (0.6 MB, text) | 498 vs 330 MB/s, **1.51x** | 2382 vs 1738 MB/s, 1.37x | 1.4 vs 2.6 MB, 1.9x less |
| a JSON-RPC call parsed and answered | 1353 vs 1733 ns, 1.28x | | |

canada is almost all floats: giong-json keeps them as text in a `Value` and copies them
back, serde_json parses and formats each one. The typed table below, where both convert, is
the fair comparison for floats. Both tables are timed with an allocator that counts, which
adds atomic operations to each allocation and free; serde_json makes 3% to 34% more
allocations when it parses these documents into a value, so it pays a little more for that.

Typed, through serde, into the structs serde-rs/json-benchmark defines (`giong_json::serde`
against `serde_json::from_str` and `to_vec`):

| Document | Read a struct | Write a struct |
|---|---|---|
| canada (`f32` pairs) | 791 vs 479 MB/s, **1.65x** | 1500 vs 1440 MB/s, 1.04x |
| citm_catalog | 1840 vs 1222 MB/s, **1.51x** | 7605 vs 6739 MB/s, 1.13x |
| twitter (`String` fields) | 1226 vs 1237 MB/s, 0.99x | 2954 vs 2024 MB/s, **1.46x** |

Where it comes from: a `Value` is 32 bytes (serde_json's is 72 with `preserve_order`);
arrays and objects are collected on shared stacks and moved out in one allocation of their
exact size when they close; objects of up to eight keys have no hash index at all, larger
ones a compact one (SipHash with a random key, so crafted keys cannot slow lookups) built
once; strings are scanned eight bytes at a time and UTF-8 is checked once for the whole
input.

Losses and limits, stated:

- **Reading twitter into its structs is a tie**: 0.99x in the committed run, 1.01x to 1.03x
  in earlier runs. Its strings are copied into `String`s by both; the time goes to that copy,
  to the allocator and to matching keys, where giong-json has no edge yet.
- **Writing canada's structs wins by 4%** only: its 111,000 `f32`s are printed by both with
  the same method (Żmij), so the gap is in the writing around them.
- `Number::as_f64` on a number kept as text parses that text on each call.
- Write speeds vary run to run on this machine more than parse speeds do; citm_catalog writes
  ranged from 0.98x (one unpinned run) to 1.45x across runs while this was written.
- Numbers past `f64`'s range (`1e400`) are accepted and kept, where serde_json refuses them.

## License

MIT or Apache-2.0, as giong. tests/suite holds files from JSONTestSuite under its own MIT
license (tests/suite/LICENSE).
