### Changed

- **giong-gateway** (in the workspace, not published yet): an engine that is loading its
  model is waited for instead of being set aside as failing. A `503` that says "loading"
  (llama.cpp's `Loading model`) or carries `Retry-After` keeps requests off that engine for
  its `Retry-After` (1 second without one, 10 at most), and the request waits in the
  queue, within its `max_wait`, for that engine or another: a model whose only engine is
  still loading gives `GIONG-E4404` after `max_wait`, no longer `GIONG-E4402` or the
  engine's `503` at once. giong-mcp's `sources` shows each engine's `loading`.

### Added

- **giong-gateway**: health checks. While an engine is set aside or loading, the gateway
  asks its health URL once a second (`/health` for llama.cpp, vLLM and SGLang,
  `/api/version` for Ollama, `/v1/models` for the others), and an engine that answers
  comes back at once, with the requests waiting in the queue, instead of after its 1 to
  30 seconds; one that had failed is still tried by one request at a time first.
