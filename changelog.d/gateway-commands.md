### Added

- **giong-gateway** (in the workspace, not published yet) and **giong-cli**: the
  `giong-gateway` command, run by `giong serve <model> [--engine ...] [--port N]` and
  `giong gateway [--config FILE] [--listen ADDR]`. `serve` runs one model on
  127.0.0.1:4000 behind OpenAI's and Anthropic's APIs, starting its engine on the first
  request: a `.gguf` file with llama.cpp's `llama-server`, a Hugging Face id with MLX on
  macOS, else llama.cpp (`-hf`), else vLLM, and an Ollama name with the Ollama server
  already running or `ollama serve`. An engine that is not installed is `GIONG-E4414`,
  with the command that installs it. `gateway` serves a configuration file. giong-cli
  stays free of the runtime: it runs `giong-gateway` from next to itself or `PATH`, and
  says how to install it when it is missing (new code `GIONG-E5099`). Neither command is
  a `giong mcp` tool.
  B9 (`bench/gateway-cold-start.sh`, a mock engine loading for 0, 500 and 2,000 ms):
  the first request waits 58.6, 511.5 and 2,020.6 ms through the gateway against 10.3,
  508.1 and 2,007.5 ms for the engine alone, and 267.3, 1,265.8 and 2,268.2 ms through
  llama-swap; the gateway uses 5.1 MiB idle against llama-swap's 33.1 MiB (medians).
  With an engine ready at once the gateway still adds 48 ms: it asks every 50 ms and the
  first ask comes too early.
