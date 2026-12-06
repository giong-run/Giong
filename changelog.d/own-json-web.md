### Changed

- **giong-web**: `Req::json` and `json()` read and write with giong-json, Gióng's own JSON,
  instead of serde_json, which is no longer a dependency of giong-web. Reading is stricter:
  - A body whose object repeats a key gets `400` (`GIONG-E1207`, detail `GIONG-E4306`), so
    that two programs that read the same body cannot see different values.
  - Nesting deeper than 128 gets `400` (`GIONG-E4305`).
  - A struct sent as an array of its fields gets `422` (`GIONG-E4309`).
  - A number too large for an `f64` is refused.
  - Floats are read correctly rounded. Before, a float could be one unit in the last place
    off unless the application turned on serde_json's `float_roundtrip`.
  - The detail of a `400` or `422` now quotes giong-json's error, with its code, line and
    column, in place of serde_json's text.
  - `json()` answers `500` for a NaN or infinite float, which serde_json wrote as `null`.
  - On giong-web's own bodies, writing is 1.43 to 1.73 times as fast and reading a small
    body 1.35 times (`bench/results/web-json`).
