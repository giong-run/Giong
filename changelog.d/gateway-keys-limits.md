### Added

- **giong-gateway** (in the workspace, not published yet): API keys of its own
  (`Builder::api_key_sha256`, `"api_keys_sha256"` in the configuration file), given as
  the SHA-256 of each key and compared in constant time. With keys, every route but
  `GET /health` needs `Authorization: Bearer KEY` or `x-api-key: KEY` (`GIONG-E4407`,
  `401`), and `Gateway::serve` listens on addresses other machines can reach; without
  keys it still serves loopback only. The client's key never reaches an engine.
- **giong-gateway**: rate limits per model and API key (`Model::rate_limit`,
  `"rate_limit"` in the configuration file): requests a minute (`GIONG-E4405`) and tokens
  a minute (`GIONG-E4406`), both `429` with `Retry-After`. A request is charged its
  prompt's estimate (a token per 4 bytes) and set right from the engine's `usage` when
  the answer ends, streamed or whole.

### Fixed

- **giong-gateway**: an OpenAI answer translated for an Anthropic client now gives
  `input_tokens` without the tokens read from the prompt cache, which it gives apart in
  `cache_read_input_tokens`, as Anthropic's API does; it counted them twice before.
