### Added

- **giong-gateway**: `Engine::OpenAi` and `Engine::Anthropic` (`"engine": "openai"`,
  `"anthropic"`): the providers' own APIs as backends of a model, beside local engines
  or alone. Each gets the backend's key in the header it reads (`Authorization: Bearer`
  for OpenAI; `x-api-key` for Anthropic's Messages API, with `anthropic-version:
  2023-06-01` when the client sent none). A provider that refuses the key is the new
  `GIONG-E4419` (`502`), not the provider's own answer; the backend is set aside, another
  backend of the model answers, and a key file written anew in place is read again.
- **giong-gateway**: `Backend::cache_hints` (`"cache_hints": true`), off by default, for
  those two engines: a request the client did not mark for the provider's prompt cache
  gets Anthropic's `cache_control` where the gateway has seen the prompt repeat (on the
  system prompt or the last tool from the second request that has them, and at the top
  level when a request goes on from one sent before) or OpenAI's `prompt_cache_key` (from
  the tools and the leading system messages). It is the one case where the gateway
  changes a request's body beyond its `model`. At Anthropic a prompt sent only once
  costs the same with it, one sent exactly twice costs more. Measured at the providers
  on 2026-12-20: with `claude-opus-5-5`, requests sharing a system prompt cost 0.21
  times and conversations 0.31 times what they cost without it, in tokens at the input
  price; with `gpt-5.5` and `gpt-6.1-terra` it changed nothing, since OpenAI caches by
  itself (`bench/results/gateway/2026-12-20-cloud-cache*`).

### Changed

- **giong-gateway**: a `401` from an engine makes the gateway read the backend's key
  file again for the next request (`Backend::api_key_file`); the `401` of a local engine
  still goes to the client as it is.
