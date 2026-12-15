### Added

- **giong-gateway** (in the workspace, not published yet): routing policies
  (`Model::policy`, `"policy"` in the configuration file). `Policy::PrefixAffinity`, the
  default, sends each turn of a conversation to the engine that read the longest start of
  its prompt, which still holds it in its cache, and places a new conversation by
  consistent hashing of its first 512 bytes with bounded loads (no engine above 1.25
  times its share). Agents on four engines with a prompt cache
  (`bench/gateway-routing.sh`) got their first token after 31.8 ms at the median instead
  of 77.1 ms with `Policy::LeastLoaded`, for 3-5 µs more gateway CPU per 34 KB request; `Policy::LeastLoaded` and `Policy::RoundRobin`
  are there too.
- **giong-gateway**: an engine that cannot be reached, answers `502`, `503` or `504`, or
  breaks a stream off is set aside for 1 to 30 seconds and tried again one request at a
  time; a request it failed before anything reached the client is sent to another
  engine. With every engine of a model set aside, requests are refused at once with
  `GIONG-E4402` (`ErrorKind::NoHealthyEngine`). `Status` and `GET /v1/gateway/status`
  show each engine's `healthy` and `failures`.
