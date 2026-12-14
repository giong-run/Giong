### Added

- **giong-gateway** (in the workspace, not published yet): an Anthropic Messages request
  for an engine that speaks only OpenAI's Chat Completions API (MLX, plain
  OpenAI-compatible servers) is translated, and so is its answer, whole or streamed:
  system prompt, text, images, tools, tool calls and results, thinking, stop reasons and
  usage. What Chat Completions has no form for is refused with `GIONG-E4409`, naming it.
  An engine's error keeps its status, in Anthropic's form.
