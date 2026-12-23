# Serve local models to agents

giong-gateway puts OpenAI's and Anthropic's APIs in front of the model engines on your machines: llama.cpp's `llama-server`, Ollama, MLX (`mlx_lm.server`), vLLM, SGLang or any OpenAI-compatible server. An agent or SDK changes only its base URL. The gateway does not run models; it queues requests, picks the engine, starts and stops engines, checks keys and limits, and reports what happens. This page goes from one model in one command to several engines on several machines. Every option is in [giong-gateway's README](../../giong-gateway/README.md).

## One model, one command

```sh
cargo install giong-gateway             # the giong-gateway command; giong-cli runs it as `giong serve`
giong serve ~/models/qwen3-8b-q4_k_m.gguf
```

`giong serve` listens on `127.0.0.1:4000` (`--port` to change it) and starts the engine when the first request comes. It picks the engine from what you name:

| You name | Engine it starts |
|---|---|
| a `.gguf` file | `llama-server -m FILE` |
| a Hugging Face id (`Qwen/Qwen3-8B-GGUF`) | MLX on macOS, else `llama-server -hf`, else vLLM; an id that says GGUF goes to llama.cpp, one that says MLX to MLX |
| an Ollama name (`qwen3:8b`) | the Ollama server already running on 11434, else `ollama serve` |

`--engine llama.cpp|ollama|mlx|vllm|sglang` chooses one yourself. An engine that is not installed is `GIONG-E4414`, with the command that installs it. Ctrl+C stops the gateway and its engine.

Point the agent at it:

```sh
ANTHROPIC_BASE_URL=http://127.0.0.1:4000 ANTHROPIC_MODEL=qwen3-8b-q4_k_m claude   # Claude Code
export OPENAI_BASE_URL=http://127.0.0.1:4000/v1                                    # OpenAI's SDKs
```

The model's name is the file's stem or the id you gave. `GET /v1/models` lists it.

## Several engines, one name

A configuration file serves models by name, each from one or more engines, on this machine or on others:

```json
{
  "queue": { "max_waiting": 256, "max_wait_ms": 60000 },
  "models": [
    { "name": "qwen3-8b", "aliases": ["claude-haiku-4-5", "gpt-4o-mini"],
      "backends": [
        { "url": "http://127.0.0.1:8080", "engine": "llama_cpp", "slots": 4 },
        { "url": "http://10.0.0.12:8000", "engine": "vllm", "slots": 32,
          "engine_model": "Qwen/Qwen3-8B" } ] }
  ]
}
```

```sh
giong gateway --config gateway.json --listen 127.0.0.1:4000
```

- **Aliases** answer the names agents send by default, so an agent that asks for `claude-haiku-4-5` gets `qwen3-8b` without a setting changed. `engine_model` is the name the engine itself knows the model by.
- **Slots** are how many requests an engine takes at once: llama.cpp's `--parallel`, `OLLAMA_NUM_PARALLEL`, what vLLM batches well. The gateway never sends an engine more. The rest wait in one queue per model and go to the first engine that frees a slot. A full queue is `GIONG-E4403`, a wait longer than `max_wait_ms` is `GIONG-E4404`, both with `Retry-After`.
- **Routing** keeps an agent's conversation on the engine that read its last turn, whose prompt cache still holds most of the next one (`"policy": "prefix_affinity"`, the default). `least_loaded` and `round_robin` ignore the prompt.
- **Signed receipts** (`"receipts": {"key": "receipt-key.pem", "log": "receipts/"}`, off by default): every answer carries a `giong-receipt` number; once a second the gateway signs a Merkle root of that second's answers with ML-DSA-65, and `GET /v1/receipts/{n}` gives a receipt that `giong-gateway verify-receipt --public-key receipts/public-key.pem receipt.json` checks offline. Make the key with `openssl genpkey -algorithm ML-DSA-65 -out receipt-key.pem` (OpenSSL 3.5 or newer). Numbers go on after a restart. Any caller the gateway lets in can read any receipt by its number: hashes, tokens, model and engine, never the text.
- **Fair queue** between API keys (`"queue_order": "fair_by_key"`, off by default): a free slot goes to the waiting key that has been served the fewest tokens (answer tokens count twice), so one busy key cannot keep the others waiting behind its backlog; when the queue is full, the newest waiting request of the key with the most waiting gives way (`GIONG-E4403`) to a key with fewer. Needs `api_keys_sha256`.
- **Engines' keys** can come from a file (`"api_key_file"`): each worker reads it into its thread's key vault, so the key is neither in the configuration nor on the heap. A request to the engine still carries it, in buffers that are not wiped when freed.
- **OpenAI's and Anthropic's own APIs** can be backends too (`"engine": "openai"` or `"anthropic"`, the provider's `https://` URL, the key in `"api_key_file"`, the provider's model name in `"engine_model"`, and `"slots"` for how many requests the gateway may have there at once). Each gets the key in the header it reads. A provider that refuses the key is `GIONG-E4419`, never its own answer, and the request goes to another backend of the model; a key written anew into the same file is read after a refusal. `"cache_hints": true` (off by default) marks requests for the provider's prompt cache when the client did not: the one case where the gateway changes a body. For Anthropic it marks what it has seen repeat (a system prompt from its second request, a conversation from its second turn), since a cache write costs 1.25 times the input price: a prompt sent only once costs the same, one sent exactly twice costs more. Not together with `"seal"`.
- **Sealing** (`"seal": true`, Linux, off by default): once it serves, the gateway cannot run a program or open a file by its path; engines it starts go through a small launch helper made before the seal, and receipts and key files keep working through the files it has open. It can still open connections. Give engine URLs by address over `http://`. `GIONG-E4418` when it cannot seal.
- **Failing engines** are set aside (1 s, doubling up to 30 s) and a request they failed before answering goes to another engine. An engine loading its model (`503 Loading model`) is waited for, not set aside.
- **Translation.** MLX and plain OpenAI-compatible servers have no Messages API: an Anthropic request for them is translated, tools and streaming included. What Chat Completions cannot express is refused with `GIONG-E4409`, naming it.

Unknown fields in the file are refused (`GIONG-E4400`), so a misspelt one does not pass unnoticed.

## Engines the gateway starts

A backend with `launch` is started on the first request for its model and stopped after `idle_ttl_s` without requests, so a model holds memory only while it is used:

```json
{ "name": "qwen3-32b",
  "backends": [
    { "url": "http://127.0.0.1:{port}", "engine": "llama_cpp", "slots": 2,
      "launch": { "command": "llama-server",
                  "args": ["-m", "/models/qwen3-32b-q4_k_m.gguf", "--port", "{port}", "--parallel", "2"],
                  "idle_ttl_s": 600, "exclusive_group": "gpu" } } ] }
```

- `{port}` is a free loopback port the gateway picks below the ephemeral range. Before each start it checks that no other program listens there (`GIONG-E4412` otherwise), so no other program can answer in the engine's place.
- The first requests wait for the engine's health URL (asked every 50 ms) up to `start_timeout_s` (300 by default, `GIONG-E4413`).
- Models in one `exclusive_group` never run at once: a request for one stops the other first. Use it for models that do not fit in memory together.
- An engine that exits is `GIONG-E4412` and is started again by a later request, after a pause of 1 s doubling up to 30.

## Keys, limits and other machines

Without API keys the gateway listens on loopback only. To serve other machines, give it the SHA-256 of each key, so the file holds no key:

```sh
printf %s "$KEY" | sha256sum
```

```json
{ "api_keys_sha256": ["<the digest>"],
  "models": [ { "name": "qwen3-8b",
                "rate_limit": { "requests_per_min": 120, "tokens_per_min": 200000 },
                "backends": [ ... ] } ] }
```

Clients send `Authorization: Bearer KEY` or `x-api-key: KEY` (`GIONG-E4407` without one). Each key has its own minute of requests and tokens (`GIONG-E4405`, `GIONG-E4406`, with `Retry-After`). Tokens are counted from the engine's `usage`, prompt tokens read from the cache excluded. The client's key never reaches an engine; a backend's `api_key` is the engine's own.

## A pile of work

To classify ten thousand records or grade a test set, a Rust program can embed the gateway
and use its `Jobs` (cargo feature `jobs` of giong-gateway, off by default): a run in a folder
of its own that sends only what is left when it is started again, asks again for an answer
your check turns down, and reports the cost of each accepted answer. Jobs that may wait and
be stored at the provider can go through Anthropic's or OpenAI's batch API at half the price
(`"batch": true` on the backend). See
[giong-gateway's README](../../giong-gateway/README.md#jobs-in-bulk). A folder it cannot use is
[E4423](../errors/E4423.md), an ID used for other content [E4424](../errors/E4424.md), a
batch the provider refuses [E4425](../errors/E4425.md).

## In Kubernetes

Where a gateway of the Gateway API Inference Extension routes to an `InferencePool`
(Envoy Gateway, Istio, kgateway, GKE), the proxy is the cluster's: run only the routing,
as the pool's endpoint picker.

```sh
giong-gateway epp --pool-name qwen     # in a pod of the pool's namespace
```

It tells the proxy which pod gets each request: the one holding the conversation's prompt
cache, else by the prompt's start, never a pod with more than its share. Its service
account needs `get` and `watch` on `inferencepools` and `list` and `watch` on `pods`.
Flags, what it does when pods and the pool change, and what it was tested against:
[giong-gateway's README](../../giong-gateway/README.md#in-kubernetes-an-endpoint-picker).
A pool it cannot read is [E4420](../errors/E4420.md), an API server it cannot use
[E4421](../errors/E4421.md), a proxy that sends what the protocol does not allow
[E4422](../errors/E4422.md).

## Watch it

| Where | What |
|---|---|
| `GET /v1/gateway/status` | each model's engines: slots in use, queue, health, failures, as JSON |
| `GET /metrics` | requests, errors by code, queue wait, time to first token, gaps between tokens, tokens by kind, each engine's state (Prometheus or OpenMetrics) |
| giong-mcp `sources` | the same models and engines, for an agent (`running` and `loading` for each engine) |

Prompts and answers are never recorded.

## When something fails

Every error the gateway raises comes in the client's API (OpenAI's `error` object or Anthropic's) with its `GIONG-E44xx` code, also in a `giong-error` header. Each code has a page with the cause and the fix:

| Code | Means | First thing to check |
|---|---|---|
| [E4400](../errors/E4400.md) | the configuration is not valid | the field it names |
| [E4401](../errors/E4401.md) | no model by this name | `GET /v1/models`; add an alias |
| [E4402](../errors/E4402.md) | every engine of the model is failing | the engines it names, and when each is tried again |
| [E4403](../errors/E4403.md), [E4404](../errors/E4404.md) | queue full, or waited too long | more slots or engines, or a longer `max_wait_ms` |
| [E4405](../errors/E4405.md), [E4406](../errors/E4406.md) | over a rate limit | `Retry-After` |
| [E4407](../errors/E4407.md) | no valid API key | the digest in `api_keys_sha256` |
| [E4409](../errors/E4409.md) | the engine's API cannot express part of the request | an engine that speaks Anthropic's API |
| [E4410](../errors/E4410.md), [E4411](../errors/E4411.md), [E4415](../errors/E4415.md) | the engine failed, timed out, or broke a stream off | the engine's own log |
| [E4412](../errors/E4412.md), [E4413](../errors/E4413.md), [E4414](../errors/E4414.md) | a launched engine exited, was not ready in time, or is not installed | the engine's output, in the gateway's |
| [E5099](../errors/E5099.md) | `giong serve` found no `giong-gateway` command | `cargo install giong-gateway` |

## What it costs

On a 4-vCPU cloud VM, one gateway worker adds 0.15 ms at the median and 0.75 ms at p99 to a request at 1,000 requests a second, and uses 4-5 MiB of memory idle. A local model takes tens of milliseconds per token, so this does not show. The numbers, the losses with them, and the scripts that measure them are in [giong-gateway's README](../../giong-gateway/README.md#cost).
