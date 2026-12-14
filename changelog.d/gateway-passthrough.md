### Added

- **giong-gateway** (new crate, in the workspace, not published yet): an OpenAI- and
  Anthropic-compatible gateway in front of local model engines (llama.cpp, Ollama, MLX,
  vLLM, SGLang). This first part passes both APIs through as bytes, streamed answers (SSE)
  piece by piece, checks each body strictly in one pass without building a document, gives
  each engine at most its slots and queues the rest per model (a waiting request goes to
  the first engine that frees a slot), stops the engine's work when the client goes away,
  and writes its errors in the client's API with codes `GIONG-E4400`-`E4415`. Translation
  between the APIs, API keys, rate limits, cache-aware routing, metrics and starting
  engines come next.
