### Added

- **giong-json** (new crate, not on crates.io yet): JSON parsing, writing and a `json!` macro
  in safe Rust with no dependencies, to replace serde_json in giong-mcp and giong-cli. Strict
  RFC 8259 and I-JSON: repeated keys, lone surrogates and nesting past 128 levels (by
  default) are refused, with coded errors `GIONG-E4301` to `GIONG-E4308` that give the
  line, column and byte. Numbers that are not 64-bit integers keep the text they were read
  from. Against serde_json with `preserve_order`, it parses 1.41 to 1.89 times faster,
  writes 1.12 to 1.43 times faster and the parsed value holds 1.9 to 4.1 times less heap
  (canada, citm_catalog, twitter). Passes JSONTestSuite, checked against serde_json both
  ways and by a fuzz target; raw data and losses in `bench/results/json`.
