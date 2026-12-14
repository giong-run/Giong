# giong-gateway

An OpenAI- and Anthropic-compatible gateway for local model engines, on the
[giong](https://github.com/giong-run/Giong) runtime. It sits in front of llama.cpp's
`llama-server`, Ollama, MLX (`mlx_lm.server`), vLLM, SGLang or any OpenAI-compatible
server, on this machine or on others; agents and SDKs change only their base URL.

The gateway does not run models: an engine does. Not published yet: the crate is being
built in steps, and its first release comes when it is complete.

## Use

```rust,no_run
use giong_gateway::{Backend, Engine, Gateway, Model};

fn main() -> std::io::Result<()> {
    let gateway = Gateway::builder()
        .model(
            Model::new("qwen3-8b")
                .alias("claude-haiku-4-5")
                .backend(Backend::url("http://127.0.0.1:8080").engine(Engine::LlamaCpp).slots(4))
                .backend(Backend::url("http://10.0.0.12:8080").engine(Engine::LlamaCpp).slots(8)),
        )
        .build()?;
    giong::Builder::new()
        .shutdown_on_signals(true)
        .build()?
        .run(move |_worker| {
            let gateway = gateway.clone();
            async move {
                if let Err(e) = gateway.serve("127.0.0.1:4000".parse().unwrap()).await {
                    eprintln!("{e}");
                }
            }
        })
}
```

Then point an agent at it: `ANTHROPIC_BASE_URL=http://127.0.0.1:4000` for an Anthropic
client, `OPENAI_BASE_URL=http://127.0.0.1:4000/v1` for an OpenAI one, with a model name
the gateway serves (or an alias for the name the agent sends by default).

`Gateway::from_config("gateway.json")` reads the same from a JSON file; unknown fields are
refused, so a misspelt one is not silently ignored.

## Routes

| Route | API |
|---|---|
| `POST /v1/chat/completions`, `/v1/completions`, `/v1/embeddings` (also without `/v1`) | OpenAI |
| `POST /v1/messages`, `/v1/messages/count_tokens` | Anthropic |
| `GET /v1/models`, `/v1/models/{name}` | both (Anthropic's form when the request has `anthropic-version`) |
| `GET /v1/gateway/status` | the slots and queue of every model, as JSON |
| `GET /health` | `ok` |

## What it does

- **Passthrough.** The request body is checked strictly (as giong-json reads JSON) in one
  pass that builds no document, and goes to the engine as it is; only the `model` may be
  rewritten (`Backend::engine_model`). A key repeated at the top level is refused, so the
  gateway and the engine cannot read two different models from one body. Streamed answers
  (SSE) reach the client piece by piece.
- **Slots and one queue per model.** An engine never gets more requests at once than its
  slots (`Backend::slots`: llama.cpp's `--parallel`, `OLLAMA_NUM_PARALLEL`). The rest wait,
  in order, and each goes to the first engine that frees a slot, on any machine. A full
  queue (`GIONG-E4403`) or a long wait (`GIONG-E4404`) is refused with `Retry-After`.
- **Translation for engines that speak only OpenAI's API.** MLX (`mlx_lm.server`) and
  plain OpenAI-compatible servers (`Engine::Mlx`, `Engine::OpenAiCompatible`) have no
  Messages API. An Anthropic request for them is translated to Chat Completions, and the
  answer back, whole or streamed: the system prompt, text, images, tools and tool choice,
  tool calls and their results, thinking (as `reasoning_content` and the chat template's
  `enable_thinking`), stop sequences, the stop reason and the usage. What Chat Completions
  has no form for is refused with `GIONG-E4409`, naming it (a server tool such as web
  search, a document block, citations, an image in a tool result, `count_tokens`); only
  `cache_control`, a hint that changes nothing in the answer, is left out. A tool result
  marked `is_error` reaches the model as text starting `Error: `, and a thinking budget
  has no form, so it is not passed. An engine's own error keeps its status, in
  Anthropic's form. Engines that speak both APIs get the request as it is.
- **Cancellation.** A client that goes away closes the connection to the engine, which
  stops generating and frees its slot.
- **Errors in the client's API.** OpenAI's `error` object or Anthropic's, with the
  `GIONG-E44xx` code in them and in a `giong-error` header. Each code has a page under
  [`docs/errors/`](../docs/errors/README.md#giong-gateway) with the cause and the fix.
- **Loopback only** until the gateway has API keys of its own (`GIONG-E4407`).

## Cost

`bench/gateway.sh` measures what the gateway adds on top of calling an engine directly,
against a mock engine that answers at once, so the numbers are the gateway's own. One
gateway worker, on a 4-vCPU cloud VM (Xeon 2.1 GHz, Linux 6.18), medians of 5 rounds;
raw data in [`bench/results/gateway/`](../bench/results/gateway/):

| | direct | through the gateway |
|---|---|---|
| 1,000 req/s, 84-byte request: p50 / p99 | 123 / 706 µs | 273 / 1,453 µs |
| 1,000 req/s, 31 KB agent request: p50 / p99 | 166 / 866 µs | 341 / 2,406 µs |
| as fast as it goes, 84-byte request | 89.5k req/s | 42.9k req/s (23 µs CPU each) |
| as fast as it goes, 31 KB agent request | 25.0k req/s | 17.4k req/s (53 µs CPU each) |
| 100 streams, first token p50 / p99 | 296 / 1,482 µs | 1,053 / 3,465 µs |
| 100 streams, gap between tokens p99 | 21.2 ms | 21.9 ms (tokens every 20 ms) |
| memory | | 4.0 MiB idle, 23.1 MiB peak with 1,000 streams |

A local model takes tens of milliseconds per token and hundreds for a long prompt, so
the fraction of a millisecond the gateway adds is small beside it. One worker does not
keep up with 1,000 streams that all start in the same moment: the first token comes
9.4 ms later at the median and 54 ms later at p99 there, with that worker about 85%
busy (about 17 µs of CPU per token forwarded). More workers share the load.

Translation (an Anthropic request for an engine that speaks only OpenAI's API) costs
more than passthrough, since the body is read whole and written again. Same setup,
medians of 5 rounds ([`2026-12-14-translation`](../bench/results/gateway/2026-12-14-translation/)):

| | passed through | translated |
|---|---|---|
| 1,000 req/s, small request: p50 / p99 | 264 / 604 µs | 264 / 739 µs |
| as fast as it goes, 34 KB agent request (tools, tool calls and results) | 17.6k req/s (54 µs CPU each) | 6.0k req/s (166 µs CPU each) |
| 100 streams of 50 tokens: first token p50 / p99 | 791 / 2,060 µs | 696 / 2,051 µs |
| 100 streams: CPU per stream | 830 µs | 1,130 µs (about 6 µs more per token) |

Translating the agent request alone takes about 100 µs, more than half of it giong-json
reading the 34 KB body; the rest is writing the new one. Beside a model reading a 34 KB
prompt (seconds on a local GPU), 0.1 ms does not show.

## Not yet

API keys, rate limits, health checks, routing that keeps a conversation on the engine
holding its cache, metrics, starting engines, and the `giong gateway` and `giong serve`
commands. An OpenAI request is never translated: every engine the gateway knows speaks
OpenAI's API.

## Fuzzing

`fuzz/` holds four targets: `scan` (the request scanner, held against giong-json on every
input), `config` (the configuration file), `translate_request` (Messages requests and
Chat Completions answers) and `translate_stream` (a Chat Completions stream, which must
give the same events whole and cut into pieces).

```bash
cd giong-gateway && cargo +nightly fuzz run scan fuzz/seeds/scan -- -max_total_time=60
```
