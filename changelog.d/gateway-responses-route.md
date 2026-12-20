### Added

- **giong-gateway**: `POST /v1/responses` (also `/responses`), OpenAI's Responses API,
  passed to the model's engine as it is, with the queue, limits, receipts and failover
  of the other routes. Its usage is read for the token limits and metrics, also from a
  stream's last event when that is longer than 64 KiB. Not translated: an
  `Engine::Anthropic` backend answers `GIONG-E4409`; the stored-response routes
  (`/v1/responses/{id}`) are not served. OpenAI's models that take function tools on
  this API alone (`gpt-6.2-sol`, `gpt-6.2-astra`, `gpt-6.3-astra` in December 2026) can
  now be used with tools through the gateway.
