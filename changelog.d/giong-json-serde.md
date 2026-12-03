### Added

- **giong-json** `serde` feature (off by default): `giong_json::serde::{from_str, from_slice,
  from_slice_with, to_string, to_string_pretty, to_vec, to_vec_pretty, write_to}` read any
  `Deserialize` type from JSON and write any `Serialize` type, with no serde_json, as strict
  as `parse` (new codes `GIONG-E4309` for JSON that does not fit the type, `GIONG-E4310` for
  a NaN or infinite float). Floats are printed by giong-json's own Schubfach/Żmij printer
  (byte for byte serde_json's text, checked on every `f32` and a billion `f64`s) and read
  correctly rounded by its own Eisel-Lemire reader. Against serde_json on the
  json-benchmark structs: reads 1.51x to 1.65x faster on canada and citm_catalog and ties
  on twitter (0.99x); writes 1.04x to 1.46x faster. Untyped writes got faster too (canada
  1.65x, was 1.27x). Raw data in `bench/results/json`.
