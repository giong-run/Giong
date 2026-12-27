# giong-gateway

An OpenAI- and Anthropic-compatible gateway for local model engines, on the
[giong](https://github.com/giong-run/Giong) runtime. It sits in front of llama.cpp's
`llama-server`, Ollama, MLX (`mlx_lm.server`), vLLM, SGLang or any OpenAI-compatible
server, on this machine or on others; agents and SDKs change only their base URL. A
model can also have OpenAI's or Anthropic's own API among its engines
(`Engine::OpenAi`, `Engine::Anthropic`).

The gateway does not run models: an engine does.

## Use

From the command line, one model, its engine started on the first request:

```sh
cargo install giong-gateway
giong-gateway serve ~/models/qwen3-0.6b-q8_0.gguf        # llama-server -m ...
giong-gateway serve Qwen/Qwen3-0.6B-GGUF                 # llama-server -hf ... (downloads it)
giong-gateway serve mlx-community/Qwen3-0.6B-4bit        # mlx_lm.server on macOS
giong-gateway serve qwen3:8b                             # the Ollama server
giong-gateway --config gateway.json --listen 127.0.0.1:4000
```

`giong serve` and `giong gateway` (giong-cli) run the same command. `serve` listens on
127.0.0.1:4000 (`--port`), picks the engine from what the model names and what is on `PATH`
(`--engine llama.cpp|ollama|mlx|vllm|sglang` to choose), and names the model by the file's
stem or the id it was given. A Hugging Face id goes to MLX on macOS, else llama.cpp, else
vLLM, unless the id says GGUF (llama.cpp) or MLX; its first start may download it, so it
is given an hour. An engine that is not installed is `GIONG-E4414`, with the command that
installs it. Ctrl+C or SIGTERM stops the gateway and kills its engines.

Each release also carries the command built for Linux, macOS and Windows, with a bill of
materials, a signed provenance, and a build anyone can repeat to the same bytes: see
[Release binaries](#release-binaries).

In a program:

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

## Engines the gateway starts

A backend with a `launch` is started by the gateway itself when a request for its model
comes and it is not running, and stopped again after `idle_ttl` without requests:

```json
{ "models": [ { "name": "qwen3-8b", "backends": [
    { "url": "http://127.0.0.1:{port}", "engine": "llama_cpp", "slots": 4,
      "launch": { "command": "llama-server",
                  "args": ["-m", "/models/qwen3-8b.gguf", "--port", "{port}", "--parallel", "4"],
                  "idle_ttl_s": 600, "start_timeout_s": 300, "exclusive_group": "gpu" } } ] } ] }
```

(`Backend::launch(Launch::command(..).args(..).idle_ttl(..))` in code.)

- `{port}` in the URL is a free loopback port the gateway picks when it is built, below
  the ephemeral range (20000 to 32767), which the kernel never hands out for outgoing
  connections, so it stays free between starts; `{port}` and `{model}` (the backend's
  `engine_model`, else the model's name) are filled in the arguments and the `env` values.
- Before each start the gateway checks that nothing listens on the engine's loopback port:
  another program there would answer the health URL and read the prompts, so the start
  fails instead (`GIONG-E4412`). It waits up to a second for the port first, since the kernel
  may keep it for some milliseconds after the engine before has exited. An engine that exits while its health URL answers fails
  too.
- The requests that start it wait for its health URL to answer (asked every 50 ms), up to `start_timeout`
  (5 minutes by default), instead of the queue's `max_wait`; then it gets them like any
  engine. An engine that does not answer in time is stopped (`GIONG-E4413`).
- Its output goes to the gateway's own stdout and stderr. A command that is not there is
  `GIONG-E4414`; one that exits while starting or running is `GIONG-E4412`, and is started
  again by a request after a pause of 1 second, doubling up to 30.
- Stopping, for being idle or for its group: no new requests, those in flight have 10
  seconds to end, then `SIGTERM`, and `SIGKILL` 10 seconds later. On macOS and Windows
  the engine is killed at once instead (`giong::process` is Linux only, so the gateway
  uses `std::process` there and looks for an exit every 100 ms). When the gateway's
  runtime ends, its engines are killed. Only the engine's own process is signalled: an
  engine that starts children of its own (Ollama's runners) must end them on `SIGTERM`,
  as Ollama does.
- Members of one `exclusive_group` (models that do not fit in memory together) never run
  at once: a request for one stops the running member first, once its requests have ended
  (at most 10 seconds), then starts its own. Requests for two members at once take turns.
- giong-mcp's `sources` shows `running` for each engine the gateway starts.

### Cold start (B9)

The first request for a model whose engine is not running, against llama-swap (built from
its main branch of 2026-12-15), both starting the same mock engine that answers `503
Loading model` for a set time as llama.cpp's server does, then a request for a second model
of the same group (the first stopped, the second started). Medians of 5 rounds, 4 vCPUs,
`bench/gateway-cold-start.sh`, raw data in `bench/results/gateway/2026-12-15-cold-start`:

| model loads in | engine alone | giong-gateway | llama-swap | swap: giong-gateway | swap: llama-swap |
|---:|---:|---:|---:|---:|---:|
| 0 ms | 10.3 ms | 58.6 ms | 267.3 ms | 153.0 ms | 355.9 ms |
| 500 ms | 508.1 ms | 511.5 ms | 1,265.8 ms | 607.2 ms | 1,357.7 ms |
| 2,000 ms | 2,007.5 ms | 2,020.6 ms | 2,268.2 ms | 2,118.6 ms | 2,357.8 ms |

The gateway asks the engine's health URL every 50 ms from the moment it starts it, so it
adds at most about 50 ms (+48 ms when the engine is ready at once, as its first answer comes
just after the first ask); llama-swap waits 250 ms, then asks every second. A swap adds
the mock's exit after `SIGTERM` (about 100 ms when measured alone) in both: 94-99 ms through
the gateway, 88-92 ms through llama-swap. The gateway's memory: 5.0-5.3 MiB idle and
5.3-5.5 MiB after the three requests, llama-swap's 32.8-33.5 MiB and 37.0-37.8 MiB. A
real engine's load (seconds to minutes) dwarfs both; the numbers say what the front adds.

## Routes

| Route | API |
|---|---|
| `POST /v1/chat/completions`, `/v1/completions`, `/v1/embeddings`, `/v1/responses` (also without `/v1`) | OpenAI |
| `POST /v1/messages`, `/v1/messages/count_tokens` | Anthropic |
| `GET /v1/models`, `/v1/models/{name}` | both (Anthropic's form when the request has `anthropic-version`) |
| `GET /v1/gateway/status` | the slots, queue and health of every model's engines, as JSON |
| `GET /metrics` | the metrics below, in Prometheus' text format (OpenMetrics when the scraper asks for it) |
| `GET /health` | `ok` |
| `GET /v1/receipts/{n}` | signed receipt `n`, as JSON (with `Builder::receipts`) |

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
- **Routing that keeps a conversation on its cache.** An agent sends its whole
  conversation every turn, and an engine that read the turn before still holds most of it
  (its KV cache) and starts answering sooner. With `Policy::PrefixAffinity`, the default,
  the gateway cuts each prompt (`system`, `tools`, then `messages`) into 512-byte blocks,
  hashes each block with all those before it, and sends a turn to the engine that read
  the longest start of it; a new conversation goes by consistent hashing of its first
  block, so conversations that share a system prompt meet on one engine. An engine that
  would have more than 1.25 times its share of the requests in flight is passed over
  (consistent hashing with bounded loads). `Policy::LeastLoaded` and
  `Policy::RoundRobin` ignore the prompt (`Model::policy`, `"policy"` in the file).
- **A queue fair between API keys** (off by default). With
  `Model::queue_order(QueueOrder::FairByKey)` (`"queue_order": "fair_by_key"` in the
  file), a free slot goes to the waiting request whose API key has been served the
  fewest tokens so far, prompt tokens counting once and answer tokens twice (the
  virtual token counter of Sheng et al., OSDI 2024). A key that starts waiting starts
  level with the least served key still waiting, so a quiet key gets in between the
  requests of a busy one instead of behind all of them, and a key that was away does not
  bank credit. Requests of one key keep their order. It needs `api_key_sha256`
  (`GIONG-E4400` otherwise); `QueueOrder::Fifo`, first come first served, is the default.
- **Engines that fail are set aside.** An engine that cannot be reached, answers `502`,
  `503` or `504`, or breaks a stream off is passed over for 1 second, then 2, 4, up to
  30; after that one request at a time tries it, and the first answer brings it back. A
  request an engine failed before anything reached the client is sent to another engine
  with a slot free. When every engine of a model is set aside, requests are refused at
  once with `GIONG-E4402`, which names each engine and when it is tried again.
  `GET /v1/gateway/status` shows each engine's `healthy` and `failures`.
- **Engines that load a model are waited for.** A `503` that says so (llama.cpp's
  `Loading model`, or any `503` with `Retry-After`) does not count as a failure: the
  engine is passed over for its `Retry-After` (1 second without one, 10 at most) and the
  request waits in the queue, within its `max_wait`, for this engine or another, rather
  than get `GIONG-E4402`. An engine that sheds load with `503` and `Retry-After` (an
  overloaded server, not a loading one) is treated the same: its requests wait up to
  `max_wait` instead of failing at once. Local engines send `Retry-After` only while
  loading; behind such a server, keep `max_wait` short.
- **Health checks.** While an engine is set aside or loading, the gateway asks its health
  URL once a second (`/health` for llama.cpp, vLLM and SGLang, `/api/version` for Ollama,
  `/v1/models` for the others, with the engine's key): an engine that answers comes back
  at once, and the requests waiting in the queue go to it, instead of after its time is
  out. One that had failed is still tried by one request at a time first. giong-mcp's
  `sources` shows each engine's `loading`.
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
- **API keys of its own.** `Builder::api_key_sha256` (`"api_keys_sha256"` in the file)
  takes the SHA-256 of each key (`printf %s "$KEY" | sha256sum`), so the configuration
  holds no key. With keys, every route but `GET /health` needs one, as
  `Authorization: Bearer KEY` or `x-api-key: KEY`, compared by digest in constant time
  (`GIONG-E4407`, `401`); the client's key never reaches an engine, which gets its own
  (`Backend::api_key`). Without keys, `serve` listens on loopback only.
- **Rate limits per model and key.** `Model::rate_limit(requests_per_min, tokens_per_min)`
  (`"rate_limit": {"requests_per_min": .., "tokens_per_min": ..}`), each a bucket that
  holds a minute's worth and fills evenly; over it, `429` with `Retry-After`
  (`GIONG-E4405`, `GIONG-E4406`). Each key has its own buckets; without keys, all callers
  share one. Tokens are those the engine works on (the prompt's, less cache reads, and
  the answer's): a request is charged its prompt's estimate, a token per 4 bytes, and
  set right from the engine's `usage` when the answer ends. An OpenAI stream carries a
  usage only when the request asks with `"stream_options": {"include_usage": true}`;
  without one the estimate stands.
- **Signed receipts** (off by default). With `Builder::receipts(Receipts::new(key,
  log_dir))` (`"receipts": {"key": "receipt-key.pem", "log": "receipts/"}` in the file),
  every answer an engine gives carries a `giong-receipt: <n>` header. When it ends, its
  leaf (the SHA-256 of the request and of exactly the bytes the client got, the model, the
  engine's URL, the status, the tokens in and out, the time) waits for the next batch:
  once a second the gateway builds a Merkle tree of that second's leaves (RFC 6962's
  hashing) and signs its root once with ML-DSA-65, Gióng's own post-quantum signature in
  giong-tls. `GET /v1/receipts/<n>` gives receipt `n` with its path to the root and the
  signature (the last 100,000 are kept in memory; `GIONG-E4417` otherwise, with
  `retry-after: 1` while its answer has not ended or its batch is not signed yet); every batch, all its leaves
  included, is appended to `receipts.jsonl` in the log folder, next to `public-key.pem`.
  Anyone with the public key checks a receipt offline:
  `giong-gateway verify-receipt --public-key public-key.pem receipt.json` (exit 0 when it
  holds, 1 when it does not). The key is an ML-DSA-65 PKCS#8 PEM file
  (`openssl genpkey -algorithm ML-DSA-65 -out receipt-key.pem`, OpenSSL 3.5 or newer);
  one that cannot be read is `GIONG-E4416` at build. A receipt proves what this gateway
  sent and received, signed by its key; it does not prove which weights the engine ran.
  The answers of the last second before the gateway stops are not signed.
  A number names one answer for good: receipt and batch numbers go on after a restart,
  from `numbers.json` in the log folder (a million or two receipt numbers are always set
  aside there, so a restart skips up to that many), and an earlier run's receipts are in the
  log only. Give each running gateway a log folder of its own: two that write one folder
  at once give the same numbers. **Who can read them:** any caller the gateway lets in (any API key; without
  keys, anyone on the loopback address) can read any receipt by its number, and numbers
  go up one by one. A receipt holds the model, the engine's URL, the status, the tokens,
  the time and the SHA-256 of another caller's request and answer, never their text.
- **Metrics** at `GET /metrics` (with the runtime's worker and process families once
  `serve` runs), and the models and engines in giong-mcp's `sources` tool. When API keys
  are set, `/metrics` needs one like every route but `/health`: give the scraper a key
  (Prometheus' `authorization` with `credentials`).
- **Engines' keys kept out of memory reads.** `Backend::api_key_file(path)`
  (`"api_key_file"`) reads an engine's key from a file the gateway keeps open, by each
  worker into its thread's key vault (giong-tls's: `memfd_secret` pages, out of the
  kernel's direct map, behind the thread's memory protection key where the CPU has PKU),
  so the copy the gateway keeps is neither in the configuration nor on the heap. The
  limits: a request to the engine carries the key in its headers, so a copy is in the
  request's buffers while it is sent, and stays in that memory until something else is
  written there (giong-http does not wipe a buffer it frees); and a worker whose vault
  has no memory keeps the key on the heap. It narrows what a bug that reads the
  gateway's memory can find; it does not hide the key from code that runs in the
  gateway.
- **OpenAI's and Anthropic's own APIs as engines.** `Engine::OpenAi` and
  `Engine::Anthropic` (`"engine": "openai"`, `"anthropic"`) with the provider's URL over
  `https://` (`Backend::url("https://api.anthropic.com")`), the backend's key
  (`Backend::api_key_file` or `api_key`) and `engine_model` for the provider's name of
  the model. Requests go on as they are, like to a local engine, and everything above
  holds: the queue, `slots` as the number of requests the gateway has at the provider at
  once (the default is 1: set it), rate limits, receipts, and failover between a
  provider and a local engine of one model. Each provider gets the key where it reads
  it: OpenAI as `Authorization: Bearer` alone; Anthropic as `x-api-key` alone on the
  Messages API, with `anthropic-version: 2023-06-01` when the client sent no version. An
  Anthropic client's request for an `Engine::OpenAi` backend is translated to Chat
  Completions as for MLX. An OpenAI client's request for an `Engine::Anthropic` backend
  goes, as it is, to Anthropic's OpenAI compatibility endpoint, with the key as
  `Authorization: Bearer`; that endpoint is Anthropic's to describe, and it has no
  prompt caching. A provider that answers `401` has refused the backend's key or found
  none: the client gets `GIONG-E4419` (`502`) and not the provider's own answer, which
  may quote part of the key; the backend is set aside like an engine that failed, and
  the request goes to another backend of the model when one is free; while every backend
  of a model is set aside for a refused key, its requests get `GIONG-E4419` at once and
  not `GIONG-E4402`. A key file is read
  again after a refusal, so a key written anew into the same file is used without a
  restart. A local engine's `401` goes to the client as before. Not with `seal`,
  which takes engines by their address over `http://` only (`GIONG-E4400`).
- **Marks for the provider's prompt cache** (off by default). `Backend::cache_hints(true)`
  (`"cache_hints": true`), for `Engine::Anthropic` and `Engine::OpenAi` only, is the one
  case where the gateway changes a request's body beyond its `model`. A Messages request
  that has no `cache_control` anywhere is marked where the gateway has seen its prompt
  repeat: from the second request with the same tools and `system`, the last block of
  the `system` gets a `cache_control` (a `system` given as text becomes one text block;
  without a `system`, the last tool gets it), so requests that share them read them
  from Anthropic's cache; and a request whose messages go on from those of a request
  sent before gets a top-level `cache_control`, Anthropic's automatic caching, so each
  turn of a conversation reads the turns before it. A request that repeats examples and
  ends in a message of its own each time is not marked as a whole: nothing would read
  what it wrote. The gateway remembers what it sent since it started as 16,384 digests
  (128 KiB). A Chat Completions request without a `prompt_cache_key` gets one made from
  its tools and its leading system and developer messages. A request that sets either
  itself goes on as it is, and so does a request of the other API (one sent to
  Anthropic's OpenAI compatibility endpoint, which has no caching). The cost: by its
  price list of December 2026, Anthropic charges a prompt written to its cache 1.25
  times the input price and one read from it a tenth to a fortieth, by the model (Claude
  Opus 5.6: a twentieth). A prompt sent only once is never marked and costs the same; one
  sent exactly twice costs more with marks than without (the second request writes it and
  none reads it), and so does the new part of a conversation's last turn.
  Measured at the providers' own APIs on 2026-12-20, in tokens at the full input price
  (a cache write counted 1.25 times, a read a tenth; `bench/gateway-cloud-cache.sh`, raw
  data in `bench/results/gateway/2026-12-20-cloud-cache*`). Anthropic, `claude-opus-5-5`:
  20 requests that share tools and a system prompt of about 9,600 tokens cost 0.21 times
  what they cost without marks (89% of the prompt tokens read from the cache); 3
  conversations of 10 turns cost 0.31 times (80% read); 10 prompts sent once cost the
  same, with nothing written. OpenAI, `gpt-5.5` and `gpt-6.1-terra`: no gain. OpenAI
  caches by itself, 82% to 96% of the prompt tokens were read from its cache with and
  without the key, and on `gpt-6.1-terra` the two arms have the same token counts to
  the token; its guide says of the models from GPT-5.6 on that the key is not needed.
  The time to an answer was not compared: the runs shared one machine and one line.
  Two things the run met that a client of these engines meets too, since the gateway
  passes its body on: Claude refuses a prompt of random words (`stop_reason` `refusal`,
  status `200`), and a refused request reports a cache write that nothing reads; and
  OpenAI's models from GPT-5.6 on answer `400` to function tools on
  `/v1/chat/completions` unless `reasoning_effort` is `none`, which `gpt-6.2-sol`,
  `gpt-6.2-astra` and `gpt-6.3-astra` do not accept: those three take function tools on OpenAI's
  `/v1/responses` alone (below).
- **OpenAI's Responses API.** `POST /v1/responses` goes to the model's engine as it is,
  like a Chat Completions request: the queue, slots, rate limits, receipts and failover
  hold, the body changes only in its `model`, and prefix affinity reads `instructions`,
  `tools` and `input`. The answer's usage is read for the token limits and metrics
  (`input_tokens` less `input_tokens_details.cached_tokens`, and the cached ones); in a
  stream it is in the last event, which carries the whole response and can be long:
  of an event over 64 KiB the gateway reads the last 16 KiB, where OpenAI puts the usage.
  What it does not do: the request is not translated, so the engine has to speak the API
  itself (OpenAI does; a local engine that does not answers its own `404`), and a model
  whose engine is `Engine::Anthropic` gets `GIONG-E4409`; `cache_hints` adds nothing on
  this path; and only the making of a response is served, not what a provider stores
  (`GET`, `DELETE` and `cancel` under `/v1/responses/{id}` are `404`). A request with
  `previous_response_id` reaches the response it names only when the model's backends
  share one account at the provider.
  Tried against OpenAI's own API on 2026-12-21 (1.6.30 with the fix of 1.6.31;
  [`2026-12-21-responses-api`](../bench/results/gateway/2026-12-21-responses-api/)):
  `gpt-6.2-sol`, `gpt-6.3-astra` and `gpt-6.1-terra`, each with a plain request, a
  stream, a function tool (answered by a `function_call` on all three, streamed or not)
  and a prompt of 17,538 tokens streamed three times. All 22 answered `200`, and the
  gateway's token metrics moved by exactly the usage OpenAI reported in each, cached
  tokens included; the last events of the long streams were about 84 KiB, with the usage
  about 680 bytes before their end. Not counted apart: the tokens OpenAI reports as
  written to its cache (`input_tokens_details.cache_write_tokens`) count as plain input.
  The cache reads show in the answer's `usage` (`cache_read_input_tokens`,
  `prompt_tokens_details.cached_tokens`) and in the gateway's token metrics.
- **A sealed process** (off by default). With `Builder::seal(true)` (`"seal": true`), the
  first `serve` that has bound its address seals the process with
  `giong::sandbox::seal()`: seccomp on every thread (and Landlock where the kernel has
  ABI 8), checked by giong's self-proof, so a compromised gateway cannot run a program,
  read another process, or open a file by its path (`~/.ssh`, a `.env`, a cloud token).
  It keeps connecting to its engines, reading the key files it has open and writing
  signed receipts to the files it opened before. Engines it starts
  are started by a small launch helper, the gateway's own program started again before
  the seal: it takes orders only on the socket its parent made for it, and starts and
  stops only the engines of the configuration, with their own command, arguments and
  environment. A gateway program that gets rights from its file (`setcap`, a set-user-ID
  bit) gets no helper, and fails with `GIONG-E4418` when it is built. Linux only; engine
  URLs then give their host as an address over `http://` (`GIONG-E4400` otherwise: this
  seal does not count on host names or certificate authorities, whose files it closes).
  The limit: a sealed gateway can still open connections, as it must to reach its
  engines, so the seal does not keep what a compromised gateway already holds from
  leaving over the network. The `giong-gateway` command builds its runtime with a
  sandbox when the file says `"seal": true`; serving fails with `GIONG-E4418` when the
  process cannot be sealed.

## Jobs in bulk

With the cargo feature `jobs` (off by default; it needs Rust 1.89), a program that embeds
the gateway can hand it a pile of work (records to classify, documents to extract from,
answers to grade) and get each item done once, whatever happens to the process on the way:

```rust
let jobs = Jobs::open(gateway, "runs/2026-12-23")?; // a new run, or go on with this one
for (id, body) in records {
    jobs.add(Job::new(id, "extractor", Api::Messages, body)).await?;
}
// The closure decides what counts as an acceptable answer.
let report = jobs.run(|answer| check(answer.id(), answer.body())).await?;
println!("{} done, {:?} dollars each", report.accepted(), report.cost_per_accepted());
```

- **Only what is left is sent again.** Every job, answer and verdict is a JSON line in the
  run's folder, on the disk before the next step. Start the program again with the same
  folder and the same jobs: an accepted job is never sent again, and an answer that was
  paid for but not judged is judged from the disk. The requests in flight when the process
  died are sent again, at most as many as the engines have slots.
- **A bad answer is not a bad model.** An answer the closure turns down, or a request the
  engine failed, is sent again, 3 times in all unless `Job::max_attempts` says otherwise. A
  request the engine calls wrong (`400`) is not. A rate limit or an overloaded model uses up
  no attempt: the run waits, and ends with the error after 10 minutes without an answer.
- **The cost is that of a usable answer.** Give the model its prices (`Model::price`, or
  `"price": {"input": 4, "output": 20, "cache_write": 5, "cache_read": 0.2}` per million
  tokens in the file) and the report divides what every attempt cost by the answers accepted.
  Prices change, so none is built in; without one the report has the tokens alone.

The jobs go through the gateway as its clients' requests do, so they share the slots and
the queue with them, and a local model serves them as well as a provider's. In a rate limit
and in a queue fair between API keys they count as a client of their own, with limits like
the others', so a bulk run uses up no client's share. Requests and answers are in the folder
as plain text, in files only their user can read (on Unix).

### In batches, at half the price

Anthropic and OpenAI do work that can wait up to a day for half the price of its tokens
(the Message Batches API and the Batch API). A run uses them for the jobs that say they may
wait and be stored there:

```rust
let model = Model::new("extractor")
    .backend(Backend::url("https://api.anthropic.com").engine(Engine::Anthropic)
        .api_key_file("anthropic.key").slots(8)
        .batch(true)) // "batch": true in the file; off by default
    .price(Price::per_mtok(4.0, 20.0).cache(5.0, 0.2)); // a batch at 0.5 of it (batch_factor)

jobs.add(Job::new(id, "extractor", Api::Messages, body)
    .finish_within(Duration::from_secs(26 * 3600)) // default: at once
    .provider_may_store(true))                     // default: false, never batched
    .await?;
```

Each job takes the first lane that fits: realtime when the provider may not store it, when
less than 2 hours are left, when its model has no backend with `batch` or the job is not in
that provider's own API (Messages at Anthropic, Chat Completions and Responses at OpenAI),
or when the realtime lane is cheaper; else a batch.

- **Half the price is not always the lowest one.** Where jobs share a long start and the
  provider's prompt cache is in use, reading it from the cache in the realtime lane can cost
  less than half. A batch may read from the cache as well, or not: Anthropic calls it best
  effort. So the run measures both. Of 40 such jobs or more, four go realtime first, one
  after the other. When the last two cost less than in a batch without the cache, a quarter of
  the rest (16 to 1,000 jobs) goes in a first batch. The others wait for it and take the lane
  that cost less, but for those that come to have less than 2 hours left: they go realtime.
  This is measured only with a price, and at Anthropic only when the jobs have a
  `cache_control` or the backend has `cache_hints` (OpenAI's cache is always on). It costs
  time: the jobs take that of two batches in place of one, or of a batch and the realtime
  lane. Anthropic says that most batches are done within an hour, and none may take more than
  24. Without a price every job that may wait goes in a batch at once.
- **The time is kept to.** 30 minutes before the first of its jobs is due, a batch that is not
  done is canceled; the answers it has are taken, and the rest goes realtime.
- **No batch is sent twice.** The log has a batch before the provider does. When the process
  dies while it submits one, or the reply is lost, the run looks for it among the batches of
  the account. OpenAI shows the batch's tag there. Anthropic shows it in the results alone, so
  each batch that could be it is waited for. The one exception: when a job is due and such a
  batch still runs, the job goes realtime, and may be paid for twice.
- **A batch's answers are not lost.** They stay at the provider until the run has them, so a
  crash costs nothing in this lane. An item that expired or that the run canceled uses up no
  attempt and is not charged.
- **What the provider sees and keeps:** the requests, under a random tag and a number, never
  your IDs. A batch is not covered by zero data retention: Anthropic keeps it for 29 days and
  OpenAI its files for 30, unless they are deleted, which the run does once every answer is
  recorded. OpenAI has no way to delete the batch's own entry (tag, times, counts).
- **A full account makes the batches smaller.** OpenAI limits the tokens an account may have
  waiting. A batch over that limit is made again at half the size, or once another is done.

A batch goes past the gateway's queue, limits, metrics and receipts. A batch the provider
refuses as a whole is `GIONG-E4425`. Bodies are not checked when the batch is made: a request
the provider calls wrong comes back with the results, and is given up.

Measured at Anthropic's own API on 2026-12-24 (`bench/gateway-jobs.sh`, raw data in
`bench/results/gateway/2026-12-23-jobs`): the 100 made-up customer records of the trial below,
each a short note after the same 1,047 tokens of instructions, in US dollars per 1,000
accepted answers:

| | Claude Opus 5.6 | Claude Haiku 5.5 | Read from the cache | Time for all 100 |
|---|---|---|---|---|
| Realtime | 5.098 | 0.127 | 0% | 0.4 min |
| Batch | 2.549 (0.50x) | 0.064 (0.50x) | 0% | 2.1 and 3.1 min |
| Realtime, instructions marked with `cache_control` | 1.321 (0.26x) | 0.038 (0.30x) | 92% | 0.4 min |
| Batch, marked for an hour (`"ttl": "1h"`) | 0.601 (0.12x) | 0.018 (0.14x) | 95% | 2.1 and 6.2 min |

In the marked batches 99 of 100 requests read the instructions from the cache. Do not count
on that: Anthropic calls it best effort, and says that its users see 30% to 98%. By the tokens
and prices here, a marked batch costs less than an unmarked one when more than about half of
its requests read from the cache, and less than the marked realtime lane from about 80% on; at
30% it costs 0.67x, more than an unmarked batch, since every miss pays for a write. The marked
batch also started right after the marked realtime run with the same instructions. It wrote
them once itself; whether the run before helped the other 99 cannot be told from the data.

All 800 answers were accepted at once, so this says nothing of what a retry costs. It is one
run a way, with easy records and with instructions many times longer than a note: with less to
share, the cache saves less. The costs are the tokens the API reported times its price list,
not the bill. A batch may take up to 24 hours. OpenAI's Batch API was only tested against a
mock.

`tests/jobs.rs` has the trial behind this: 100 made-up customer records with known answers,
and a mock provider that fails 5, is overloaded for 5 and cuts 5 answers short. The process
is killed (`SIGKILL`) before it sends anything, with every slot's request in flight, and
while answers come in. All 100 end with one accepted answer, no accepted record is sent
again, and the report has every token the provider charged but for those of the requests
the kills cut off. `tests/jobs_batch.rs` has the same trial with batches: the process is
killed while it adds the records, when the provider has the batch and the run does not know
it yet, and while the results come in. Against the mock of Anthropic two batches are made in
all, one of the 100 and one of the 15 that failed, expired or were cut short. Against that of
OpenAI four records go realtime first, for the price, and the rest the same way. The report
has every token charged.

## Metrics

| Family | Labels | What |
|---|---|---|
| `giong_gateway_requests_total` | `model`, `status` (`2xx` to `5xx`) | answers, the gateway's own errors among them |
| `giong_gateway_errors_total` | `code` | errors the gateway raised (`GIONG-E44xx`), unknown models and missing keys too |
| `giong_gateway_queue_wait_seconds` | `model` | time waiting for a slot (histogram) |
| `giong_gateway_time_to_first_byte_seconds` | `model`, `engine` | arrival to the first piece sent to the client: the first token of a stream (histogram) |
| `giong_gateway_stream_gap_seconds` | `model` | time between pieces of a stream, about one token each (histogram) |
| `giong_gateway_request_duration_seconds` | `model` | arrival to the end of the answer (histogram) |
| `giong_gateway_tokens_total` | `model`, `kind` (`input`, `cached`, `output`) | from the engines' `usage`: prompt tokens computed, read from the prompt cache, written |
| `giong_gateway_waiting` | `model` | requests in the queue now |
| `giong_gateway_broken_streams_total` | `model` | streams an engine broke off (`GIONG-E4415`) |
| `giong_gateway_engine_in_flight`, `_slots`, `_healthy`, `_failures` | `model`, `engine` | each engine now |

Prompts and answers are never recorded. The metrics cost 166-182 ns of CPU per request
and 125-137 ns per streamed piece (the gap and the look for `usage`), by `time_metrics`
in `src/metrics.rs` (release build, the VM below, three runs), beside the 23 µs the
gateway spends per small request and 17 µs per forwarded piece: under 1%.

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

API keys and rate limits cost nothing when they are off, the default. On, by
`time_keys_and_limits` in `src/limit.rs` (release build, same VM, three runs): hashing a
request's key takes 254-258 ns, letting it in and settling its charge 71-72 ns. Looking
for `usage` in each streamed event (for the token limit and the metrics) takes 100-106 ns
for a 139-byte chunk and 430-471 ns for the one event that carries it.

Signed receipts cost nothing when they are off, the default. On, the cost is one SHA-256
pass over the request and over the answer (about 0.6 µs per KB), plus one ML-DSA-65
signature a second whatever the load. One worker, on a 4-vCPU cloud VM of the same size
(Xeon 2.3 GHz), medians of 5 rounds
([`2026-12-18-receipts`](../bench/results/gateway/2026-12-18-receipts/)):

| | no receipts | receipts |
|---|---|---|
| 1,000 req/s, 84-byte request: p50 / p99, CPU each | 126 / 316 µs, 52.7 µs | 127 / 355 µs, 53.7 µs |
| 1,000 req/s, 31 KB agent request: p50 / p99, CPU each | 179 / 482 µs, 77.6 µs | 205 / 456 µs, 102.5 µs |
| as fast as it goes, 84-byte request | 47.5k req/s (20.9 µs CPU each) | 44.1k req/s (22.5 µs) |
| as fast as it goes, 31 KB agent request | 22.1k req/s (44.7 µs CPU each) | 14.1k req/s (70.6 µs) |
| 100 streams of 50 tokens: CPU per stream | 730 µs | 770 µs |

A worker that does nothing but pass 31 KB requests to an engine that answers at once
gives 0.64x the requests with receipts on; with small requests, 0.93x. There the batch
of a second is some 44,000 leaves, hashed, signed and written to the log on a blocking
thread that shares the worker's one CPU: p99 goes from 0.8 to 1.0 ms and p99.9 from 1.5
to 5.0 ms. Beside a model reading a 31 KB prompt, 25 µs does not show.

A seal and a key file cost nothing when they are off, the default. On, a request to the
engine opens the worker's key vault once, and every system call the gateway makes passes
the seal's seccomp filter. On a 4-vCPU cloud VM (Xeon 2.3 GHz), a gateway that sends the
engine a key from its configuration against one sealed with that key in a file, medians of
5 rounds
([`2026-12-18-seal`](../bench/results/gateway/2026-12-18-seal/)):

| | key in the configuration | sealed, key in a file |
|---|---|---|
| 1,000 req/s, 84-byte request: p50 / p99, CPU each | 127 / 354 µs, 50.7 µs | 119 / 348 µs, 46.8 µs |
| as fast as it goes, 84-byte request | 46.8k req/s (21.2 µs CPU each) | 45.2k req/s (22.0 µs) |
| as fast as it goes, 31 KB agent request | 18.8k req/s (53.0 µs CPU each) | 18.9k req/s (52.8 µs) |
| 100 streams of 50 tokens: CPU per stream | 710 µs | 730 µs |

With the smallest request as fast as it goes, sealed gives 0.97x the requests (lower in
each of the 5 rounds, by 0.4% to 9%); the other rows are within what a row moves between
rounds. On that machine (Linux 6.18) the seal is seccomp and the self-proof: Landlock
covers every thread of a running process only from its ABI 8.

### An hour of work

Does its memory grow with the work it has done? `bench/gateway-endurance.sh` gives one
gateway worker 400 streamed answers a second from the mock engine for an hour, every
prompt its own, so the table of prompt prefixes fills and turns over many times. Raw data
in `bench/results/gateway/2026-12-18-endurance`:

| | |
|---|---|
| answers | 1,439,856, none failed or cut short |
| resident memory after minute 1 | 9.57 MiB |
| after minute 12 | 10.17 MiB |
| after minute 60 | 10.21 MiB |
| first token p99, first and last ten minutes | 0.5 ms, 0.6 ms |

Memory rose in steps and stood still between them, the last one 36 kB at minute 52, over
the 1.15 million answers after minute 12. That last step was heap (5.5 of the 10.2 MiB;
the rest is the program's own pages). It is one hour of one run: it shows no growth with
the number of answers, not that there is none over days.

### Against other gateways

`bench/gateway-competitors.sh` puts LiteLLM's proxy (1.113.5, Python) and Bifrost (Go,
built from its transports v1.6.11 source) in front of the same mock engine, one gateway at
a time, each given one CPU: one giong worker, `--num_workers 1` for LiteLLM,
`GOMAXPROCS=1` for Bifrost. All three scale out with more workers or cores; this compares
what each does with one. Medians of 3 rounds in rotating order, on a 4-vCPU cloud VM (Xeon
2.3 GHz); raw data in
[`2026-12-16-competitors`](../bench/results/gateway/2026-12-16-competitors/):

| | direct | giong-gateway | LiteLLM | Bifrost |
|---|---|---|---|---|
| 50 req/s: p50 / p99 | 0.33 / 1.29 ms | 0.54 / 2.06 ms | 15.61 / 179.83 ms | 0.97 / 3.12 ms |
| 500 req/s: p50 / p99 | 0.22 / 0.89 ms | 0.33 / 1.28 ms | falls behind | 0.98 / 2.96 ms |
| as fast as it goes | 85,801 req/s | 46,266 req/s | 61 req/s | 2,969 req/s |
| 100 streams: first token p50 / p99 | 0.23 / 1.05 ms | 1.15 / 3.46 ms | 928 / 2,372 ms | 2.60 / 64.25 ms |
| 100 streams: gap between tokens p99 | 20.92 ms | 21.17 ms | 1,021.90 ms | 30.03 ms |
| memory idle / after 100 streams | | 4.7 / 6.3 MiB | 478.7 / 570.0 MiB | 115.5 / 139.1 MiB |

The load is open loop: at 500 req/s LiteLLM's one process answers 50 to 80 a second, so
every request is late and none is counted. With 100 streams of 50 tokens it finished 16
to 23 streams a second against the 100 the others kept up. Bifrost re-encodes every
request it passes on (indented, which is why the mock looks for `"stream": true` with a
space too).

### Against other gateways, in front of a real engine

A mock engine, answers that are not streamed and medians alone hide much of what a
gateway's users see. `bench/gateway-public.sh` puts each gateway in front of llama.cpp's
`llama-server` (commit 96ffc68, CPU build, 8 slots on two vCPUs), with every answer
streamed and every gap between tokens measured: open-loop Poisson arrivals, a fresh
200-word prompt per request (no prompt cache helps), 128 tokens per answer, times from
when each request was due. The gateways: giong-gateway 1.6.23, LiteLLM 1.113.5, Bifrost
(core v1.7.10), Envoy AI Gateway (`aigw run`, a development build whose commit was not
recorded, with Envoy 1.40.2; memory and CPU are of all its processes, its external
processor included) and vLLM's Rust router 0.1.18, each alone on one vCPU with one worker
or process. The model is Qwen3 0.6B's shape made smaller with random weights
(`bench/gateway/make_model.py`; the VM cannot reach Hugging Face). Medians of 3 rounds of
90 s in rotating order, 4-vCPU VM, Linux 6.18; raw data in
[`2026-12-18-public`](../bench/results/gateway/2026-12-18-public/) (the engine's own
15 MB log is left out).

OpenAI's API, 1 request/s (CPU: the gateway's processes' CPU time over a run divided by
the thousands of tokens it streamed, median of the rounds, as `summary.md` gives it):

| | first token p50 / p99 | gap between tokens p99 | whole answer p99 | memory | CPU per 1,000 tokens |
|---|---|---|---|---|---|
| engine alone | 59.9 / 100.2 ms | 19.7 ms | 2,104.9 ms | | |
| giong-gateway | 59.9 / 109.4 ms | 16.3 ms | 1,810.5 ms | 4.9 MiB | 48.3 ms |
| vLLM Router | 60.0 / 105.6 ms | 21.1 ms | 2,100.0 ms | 28.0 MiB | 71.6 ms |
| Bifrost | 60.0 / 110.8 ms | 19.8 ms | 2,089.4 ms | 137.2 MiB | 146.3 ms |
| Envoy AI Gateway | 62.0 / 106.5 ms | 19.1 ms | 1,884.0 ms | 289.1 MiB | 292.9 ms |
| LiteLLM | 72.9 / 116.4 ms | 20.2 ms | 1,982.4 ms | 520.0 MiB | 758.7 ms |

In front of a real engine the gateways' latencies come close: the engine's own time
(about 60 ms to the first token, 5-20 ms between tokens) is what a client sees, and only
LiteLLM adds a visible 13 ms to the first token. What sets them apart is what they hold
and burn: giong-gateway kept 4.9 MiB and used 48.3 ms of CPU per thousand streamed
tokens, 6 to 106 times less memory and, at 1 request/s, 1.5 to 16 times less CPU than the
others (1.2 to 15 times at 2 requests/s, with vLLM Router the closest). At 2 requests/s,
close to what the engine can serve, the engine's queue decides the tail: the first token's
p99 moved several times over between rounds for every target, the engine alone included
(127 to 211 ms in each one's best round, 730 to 1,293 ms in its worst, on OpenAI's API),
so no gateway's p99 can be told from the noise there (giong-gateway's on Anthropic's API
was above the engine alone's in all three rounds, 314-1,535 against 137-1,004 ms, with
about 160 answers each, so a p99 is the second slowest; the medians are level, 72.0
against 71.4 ms). Every target answered every request, but for one error of Bifrost's at 2
requests/s.

From starting the command to the first answer: giong-gateway 26 ms, vLLM Router 133 ms,
Bifrost 260 ms, Envoy AI Gateway 2.2 s, LiteLLM 6.5 s (medians of 5). The script asks
again every 100 ms, so the times of the others can be up to 100 ms too long; giong-gateway
answered the first ask.

One hour at 2 requests/s (7,088 streamed answers): no error; the first token's p99 855
ms in the first ten minutes and 732 ms in the last (the engine's queue), the gap
between tokens' p99 70.9 and 67.5 ms; memory 5.1 MiB after the first minute and 5.8 MiB
at the end, growing in steps (5.1-5.2, 5.4, 5.5-5.6, 5.8 MiB) and flat for the last 20 minutes.
That growth is not explained yet: a three-hour run is the next step, before calling
memory flat over time.

## Routing

`bench/gateway-routing.sh` runs 24 agents on four engines of 4 slots each, through one
gateway worker. Every agent shares a 24 KiB system prompt; each conversation has 8 turns of
4 KiB of question and 4 KiB of answer, sent whole every turn, 0.1 to 0.3 s apart. The
engines are mocks that "read" the part of a prompt they do not already hold (2.5 ms per
KiB, one read at a time per engine, a local engine sped up about a hundred times so a run
takes seconds) and then stream 20 tokens 5 ms apart. Medians of 3 rounds of 30 s, cold
caches each run; raw data in [`bench/results/gateway/`](../bench/results/gateway/):

| engine keeps 16 prompts (vLLM, SGLang, llama.cpp `--cache-ram`) | cache hit | first token p50 / p90 / p99 | answers |
|---|---|---|---|
| `PrefixAffinity` | 76.0% | 31.8 / 141.1 / 261.2 ms | 1,996 |
| `LeastLoaded` | 62.7% | 77.1 / 198.4 / 305.8 ms | 1,810 |
| `RoundRobin` | 63.2% | 77.6 / 185.8 / 303.4 ms | 1,823 |

| engine keeps only what its 4 slots hold | cache hit | first token p50 / p90 / p99 | answers |
|---|---|---|---|
| `PrefixAffinity` | 53.3% | 137.5 / 293.6 / 418.2 ms | 1,582 |
| `LeastLoaded` | 49.1% | 157.3 / 343.2 / 461.1 ms | 1,505 |
| `RoundRobin` | 49.5% | 152.3 / 338.9 / 481.0 ms | 1,513 |

With more conversations than slots, a slot that held a conversation is often taken by
another before its next turn, so less is left to win.

Routing by prompt has a cost of its own: the gateway hashes every prompt it routes.
Against a gateway with `Policy::LeastLoaded` on the same CPU, in rotating order
([`2026-12-15-prefix-cost`](../bench/results/gateway/2026-12-15-prefix-cost/), 4
rounds), a 31-34 KB agent request costs 3.1-4.9 µs more CPU, and one worker answers
0.92-0.94x as many of them at full speed (18.4k instead of 19.6k req/s); for an 84-byte
request it measured 0.96x, within the 4% this VM moves between runs. Beside an engine reading the same prompt, this does not
show; `Policy::LeastLoaded` does without it.

## Late binding

A request waits in the gateway's queue and goes to the first engine that frees a slot,
instead of being sent on at once to queue inside one engine. `bench/gateway-late-binding.sh`
runs 24 agents on three engines of 4 slots, one of them four times slower than the
others, with no prompt cache in play; the other two modes send at once and let the
engines queue (as llama.cpp's server does), picking the engine with the fewest requests
(a least-connections balancer) or each in turn. A 4-vCPU cloud VM (Xeon 2.3 GHz), one
gateway worker, medians of 3 rounds of 30 s (per-round spread within 1.5 ms at p50 and 2%
at p99); raw data in
[`2026-12-15-late-binding`](../bench/results/gateway/2026-12-15-late-binding/):

| | answers | first token p50 | p90 | p99 | whole answer p99 |
|---|---|---|---|---|---|
| late binding (the gateway) | 2,433 | 138.0 ms | 167.7 ms | 200.4 ms | 601.5 ms |
| engines queue, least connections | 2,438 | 101.4 ms | 417.2 ms | 497.0 ms | 899.7 ms |
| engines queue, round robin | 824 | 14.7 ms | 1,959.8 ms | 2,053.7 ms | 2,454.4 ms |

Late binding cuts the tail: p99 2.5 times lower than a least-connections balancer, with
the same throughput. It costs at the median: 138.0 ms against 101.4 ms, since one queue
serves requests in order, and a request that finds the queue long waits its turn, where a
balancer lets most requests skip ahead on the fast engines and leaves the rest stuck
behind the slow one. Round robin keeps sending a third of the requests to the slow
engine, whose queue grows until the agents themselves slow down.

## A fair queue

One API key that sends more than the engines can serve fills the queue, and with a queue
first come, first served every other key waits behind its backlog. With
`QueueOrder::FairByKey` the next free slot goes to the waiting key served the fewest
tokens. `bench/gateway-fairness.sh` puts two keys on one llama.cpp server of 4 slots (the
Qwen3-shaped model of random weights of the other benchmarks, 2 threads): a heavy key
sending 4 requests a second of 600 words for 128 tokens, more than the engine serves, and
a light key sending one request every 2 seconds of 50 words for 32 tokens. Runs of 90 s
after 15 s of warm-up, each run ending when its last request is answered; medians of 3
rounds, times from when a request was due
([`2026-12-18-fairness`](../bench/results/gateway/2026-12-18-fairness/)):

| queue order | key | first token p50 | p90 | p99 | whole answer p50 |
|---|---|---|---|---|---|
| `Fifo` | light | 75.6 s | 105.3 s | 107.2 s | 76.2 s |
| `Fifo` | heavy | 66.0 s | 101.2 s | 107.9 s | 67.8 s |
| `FairByKey` | light | 0.7 s | 1.3 s | 1.6 s | 1.2 s |
| `FairByKey` | heavy | 64.4 s | 97.2 s | 102.3 s | 66.3 s |

The light key's first token comes in 0.7 s instead of 75.6 s: what is left is the wait
for one of the 4 slots to finish the heavy request it is on. The heavy key waits as long
as before (64.4 s against 66.0 s; between rounds its median moves from 58 to 75 s): the
light key asks for under 2% of the tokens. A fair queue does not make the engine faster,
and a key that sends more than its share still waits for all it sent; rate limits
(`Model::rate_limit`) are what refuses it. Without API keys there is one caller, and the
order cannot be asked for (`GIONG-E4400`).

The queue above was made deep enough to hold everything (`max_waiting` 100,000), to show
the waiting. With the default queue (256 requests wait, at most 30 s) one key's backlog
fills it, and first come, first served then refuses whoever arrives. A fair queue shares
the room as well: when it is full, and the key that arrives would still have fewer
requests waiting than the key with the most, the newest waiting request of that key is
refused in its place (`GIONG-E4403`). `bench/gateway-burst.sh`: five keys each send a
request every 2 seconds (50 words, 32 tokens) to the same engine, and a sixth key sends
10,000 requests at once (600 words, 128 tokens each). The five keys over the 60 s from
the burst, medians of 3 rounds, each time the median of the five keys and (the worst of
them) ([`2026-12-18-burst`](../bench/results/gateway/2026-12-18-burst/)):

| | answered | refused or timed out | first token p50 | p99 |
|---|---|---|---|---|
| the five alone, no burst | 145 | 0 | 22 ms (24) | 42 ms (57) |
| `Fifo`, with the burst | 133 | 14 | 4.3 s (7.3) | 27.2 s (27.4) |
| `FairByKey`, with the burst | 145 | 0 | 0.26 s (0.38) | 1.5 s (2.6) |

Fair, none of the five keys' requests is refused, and the slowest first token comes in
2.6 s where it took 27 s. They are still slower than alone (0.26 s against 22 ms at the
median): the four slots are busy with the burst's requests, and a request waits for one
to end. The burst key had 48 of its 10,000 requests answered within the 30 s (63 first
come, first served); the others were refused or timed out, either way.

What it costs when it is on: a pass over the waiting requests (one comparison each) when
a request starts to wait and when a slot comes free; off, the default, the queue is the
same `VecDeque` as before; a request that arrives to a full queue costs one more pass. A
request is charged its prompt once, by an estimate (a token per 4 bytes), when it gets
its slot, however often it has to ask (an engine that was loading); when the answer
ends, the engine's `usage` takes the estimate's place, larger or smaller, and adds the
answer's tokens. A request that comes to no answer is charged nothing; an answer without
a `usage` (an OpenAI stream not asked for `include_usage`) keeps the estimate, and
nothing for its answer.

## With a real engine

`bench/gateway-real.sh` puts the gateway in front of llama.cpp's `llama-server` (commit
96ffc68, CPU build) on the same 4-vCPU VM. The VM cannot reach Hugging Face, so the
model is one `bench/gateway/make_model.py` writes: Qwen3 0.6B's shape (28 layers, 1,024
wide) with random Q8_0 weights and Qwen2's vocabulary. Each token costs what it costs on
the real model; the words are noise, and `ignore_eos` keeps every answer at its full
length. Raw data in [`2026-12-16-real-engine`](../bench/results/gateway/2026-12-16-real-engine/).

One engine (3 threads, 1 slot), one gateway worker on the fourth vCPU, 50 answers per
API and path (5 rounds of 10 in rotating order), each a fresh 200-word prompt and 64
tokens, medians:

| API | first token, direct | through the gateway | tokens/s, direct | through the gateway |
|---|---|---|---|---|
| OpenAI | 584.2 ms | 577.4 ms | 34.20 | 34.17 |
| Anthropic | 576.9 ms | 579.7 ms | 34.33 | 35.00 |

The differences (-6.8 and +2.8 ms, -0.1% and +1.9%) are smaller than the spread between
rounds (about ±50 ms and up to 10% in tokens/s): beside a model, the gateway does not
show.

Two engines (one thread each, 2 slots, 16,384 tokens of context per slot) with a model
of the same family made smaller (8 layers, 512 wide) so that a run of 150 s holds many
turns. Four agents share a 2 KiB system prompt; each conversation has 4 turns of 1 KiB,
sent whole every turn, 8 tokens per answer, 0.25 to 0.75 s apart. llama.cpp keeps the
prompt each slot last read, so a turn sent to the engine that answered the last one reads
only what is new. Medians of 3 rounds, policies in rotating order, engines restarted for
every run; prompt tokens are what the engines report reading (`llamacpp:prompt_tokens_total`):

| policy | answers | prompt tokens read per answer | first token p50 / p90 / p99 |
|---|---|---|---|
| `PrefixAffinity` | 156 | 902 | 2,292 / 4,645 / 5,331 ms |
| `LeastLoaded` | 134 | 1,103 | 2,437 / 5,816 / 8,480 ms |
| `RoundRobin` | 139 | 1,047 | 2,380 / 4,930 / 8,008 ms |

Keeping a conversation on its engine reads 14-18% fewer prompt tokens per answer and
cuts the first token's p99 by a third, so the same engines give 12-16% more answers. The
rounds vary: in one, `LeastLoaded` gave 155 answers and a p99 of 5,256 ms.

Longer sessions (`bench/gateway-long-sessions.sh`): the same two engines with 24,576 tokens
of context per slot, agents of 30 turns, each turn a tool call (the model of random
weights is steered to one: a chat template and a logit bias, see the script) and a 1 KiB
result 0.5 to 5 s later, so a conversation reaches about 17,000 tokens. With as many
agents as slots, 4, medians of 3 rounds
([`2026-12-18-long-sessions-4agents`](../bench/results/gateway/2026-12-18-long-sessions-4agents/)):

| policy | prompt tokens read per answer | first token p50 / p90 / p99 | agent's session p50 |
|---|---|---|---|
| `PrefixAffinity` | 562 | 5.5 / 10.2 / 12.2 s | 390 s |
| `LeastLoaded` | 1,031 | 6.6 / 16.8 / 29.0 s | 456 s |
| `RoundRobin` | 1,125 | 5.9 / 21.6 / 48.6 s | 512 s |

The gap grows with the session: each turn adds about 550 tokens, close to what
`PrefixAffinity` reads per answer, while the others read about twice that. With twice as many
agents as slots (8, one round,
[`2026-12-18-long-sessions-8agents`](../bench/results/gateway/2026-12-18-long-sessions-8agents/))
routing stops helping: 1,069 tokens per answer for `PrefixAffinity` and `LeastLoaded`,
1,078 for `RoundRobin`, because the engine gives an agent's slot to another one while the
first runs its tool, and its prompt is read again whichever engine gets the next turn.

## An agent's session

`bench/gateway-agent-loop.sh` plays a coding agent: 30 turns, one after another, each
sending a 12 KiB system prompt, four tool definitions and the whole conversation so far
(a tool call and a 2 KiB result per turn, so the last request is about 75 KB), and
waiting for a streamed answer of 20 events before the next. The engine is the mock,
answering at once, so the difference is the gateway's. 20 sessions per run, 9 rounds in
rotating order, on a 4-vCPU cloud VM (Xeon 2.3 GHz); raw data in
[`2026-12-16-agent-loop`](../bench/results/gateway/2026-12-16-agent-loop/):

| | session, direct | through the gateway | added per turn | gateway CPU per turn |
|---|---|---|---|---|
| OpenAI, passed through | 8.90 ms | 10.10 ms | +40 µs | 232 µs |
| Anthropic, passed through | 6.12 ms | 10.57 ms | +149 µs | 249 µs |
| Anthropic, translated for an OpenAI-only engine | 6.12 ms | 17.86 ms | +392 µs | 439 µs |

With one request at a time, every hop waits for a CPU to wake, and on this VM that moves
a session's time by up to 2.5 times between rounds, direct included (5.2 to 15.5 ms): read
the added time as up to 0.2 ms a turn passed through and 0.2 to 0.4 ms translated (three
earlier runs of the same sessions gave +15 to +218 µs and +186 to +412 µs). The gateway's
CPU per turn is about what the mock engine's own HTTP side spends on the same turn
(169-247 µs direct): on loopback, the kernel's work for what a process sends is counted
to it. Beside an engine that takes half a second to start each answer (above), a 30-turn
session through the gateway is longer by a few milliseconds in 15 s or more.

## Cancellation

When a client goes away mid-answer, the gateway drops its request to the engine, and the
engine frees the slot. `bench/gateway-cancel.sh` asks llama.cpp (the 0.6B-shaped model,
one slot) for 4,000 tokens, resets the connection after the first text, and polls the
engine's `/slots` every millisecond until no slot is busy. 30 requests per API and path,
raw data in [`2026-12-16-cancel`](../bench/results/gateway/2026-12-16-cancel/):

| API | slot free after, direct: p50 / p90 / max | through the gateway |
|---|---|---|
| OpenAI | 64.8 / 75.4 / 80.0 ms | 95.9 / 108.3 / 141.9 ms |
| Anthropic | 64.9 / 73.8 / 76.5 ms | 93.1 / 116.6 / 117.9 ms |

Every slot was freed, but about 30 ms later through the gateway: one token. Over HTTP/1.1,
giong-http learns that a client left only when it next writes to it (see
`BodySender::closed`), so the gateway drops the engine's request when the next token
arrives, and the engine notices when it writes the one after. A read kept waiting on the
client's connection while an answer streams would remove that token; it is not built yet.

## In Kubernetes: an endpoint picker

In a cluster the proxy is already there: a gateway of the
[Gateway API Inference Extension](https://gateway-api-inference-extension.sigs.k8s.io/)
(Envoy Gateway, Istio, kgateway, GKE's gateways) routes a request to an `InferencePool`
and asks the pool's *endpoint picker* which pod should serve it. `giong-gateway epp` is
such a picker: the gateway's routing without its proxy. It answers over Envoy's external
processing protocol (the extension's Endpoint Picker Protocol 1.0.0) with the pods to
try, in order, and never sees the model's answer pass.

```sh
giong-gateway epp --pool-name qwen        # in a pod, next to the InferencePool "qwen"
```

For each request it reads the body's prompt as the gateway does, and picks among the
pool's ready pods as [Routing](#routing) says: the pod that was sent the longest known
start of the prompt, so that a conversation stays where its prompt cache is; for a prompt
seen for the first time, the pod its first block hashes to, so that prompts with one
start meet on one pod and a pod that leaves moves only its own; and never a pod that
would have more than 1.25 times its share of the requests in flight. The proxy is given
up to three endpoints, the picked one first, for its retries.

| Flag | Default | What it sets |
|---|---|---|
| `--pool-name` | required | the `InferencePool` (`inference.networking.k8s.io/v1`) to pick for |
| `--pool-namespace` | the picker's own | its namespace |
| `--grpc-port` | 9002 | where proxies reach the picker |
| `--grpc-health-port` | 9003 | gRPC health checks without TLS, for the kubelet: `liveness`, `readiness` (serving once the pool's pods are read) |
| `--secure-serving` | `true` | TLS for the proxies, with a certificate the picker signs itself at each start (gateways do not verify a picker's certificate) |
| `--cert-path` | none | a folder with `tls.crt` and `tls.key` to serve with instead |
| `--pod-limit` | none | requests a pod takes at once from this picker; one more waits |
| `--max-wait` | 30 | seconds a request waits for a pod under the limit before it is refused with `429` |
| `--max-body` | 16 MiB | the longest body read for its prompt; a longer one is passed on and goes by load |
| `--kube-api` | the pod's | the Kubernetes API for a picker outside a pod: `http://127.0.0.1:8001` with `kubectl proxy` |

The first five are the flags of the extension's own picker, so a chart written for that
one starts this one. What its service account must be allowed, in the pool's namespace:

```yaml
rules:
  - apiGroups: [inference.networking.k8s.io]
    resources: [inferencepools]
    verbs: [get, watch]
  - apiGroups: [""]
    resources: [pods]
    verbs: [list, watch]
```

What it does when things change, each checked against a real API server
(`scripts/epp-kube.sh`):

- A pod gets requests while it is ready, has an address, matches the pool's selector and
  is not being deleted. A change is acted on when the API's watch reports it (under a
  second in the test).
- The pool is watched too: another selector or port, or a pool deleted and made anew, is
  seen at once. A service account without `watch` on `inferencepools` still works; the
  picker says so once and sees such a change up to 50 seconds late.
- While the API server cannot be reached, restarts, goes silent or refuses the token, the
  picker keeps the pods it read last and goes on picking ([`GIONG-E4421`](../docs/errors/E4421.md)
  on stderr, once); it follows again by itself. The token is read from its file for each
  request, so the one the kubelet replaces is picked up. Whatever the API answers, the
  picker reads the pool and starts its two watches at most once a second: a pool older
  than a restarted API server, whose version that server calls too old to watch from
  (`410`), is watched from no version instead of being asked for again and again.
- Without a pool, or without the right to read it, it has no pods: `503` with
  [`GIONG-E4420`](../docs/errors/E4420.md), and `readiness` stops serving. A pool with no
  ready pod, or none among the endpoints the proxy allows, is `503` with `GIONG-E4402`;
  pods at their limit for longer than `--max-wait`, `429` with `GIONG-E4404`.
- Several pickers of one pool put a prompt on the same pod: the key their hashes start
  from is the pool's `uid`. What each has learned of the prompts it routed, and the
  requests it counts in flight, are its own: a `--pod-limit` holds per picker.

`scripts/epp-envoy.sh` runs the picker behind Envoy 1.36.2, set up as those gateways set
it up (ext_proc with streamed bodies, the `override_host` policy): the pod picked is the
one that serves; 24 conversations of 4 turns stay on their pods and spread over all
three, also with two pickers behind the proxy; bodies of 1 byte to 5 MB arrive whole;
streamed answers stay streamed; a destination header a client sends itself is
overwritten; the proxy's subset of endpoints is kept to; and Envoy counts no failed
stream and no message it did not expect. Envoy ends every stream to a picker with a
reset, however the request went, so the picker's port takes a proxy's resets
(`giong_http::Server::max_stream_resets`) where a server on the internet would close the
connection as a rapid reset attack. CI runs both scripts in the merge queue
(`epp-envoy`).

The picker's port is for the gateway's proxies alone, and the picker cannot tell them
from anyone else: it asks a client for no certificate and no key, takes resets without
a limit that matters (a million a second for each connection), and keeps for each stream
a body of up to `--max-body` until it has picked. Allow only the proxies to reach it,
with a `NetworkPolicy` for the picker's pods that admits the gateway's pods on
`--grpc-port` and the kubelet on `--grpc-health-port`.

### Beside the extension's own picker

`bench/gateway-epp.sh` puts this picker and the extension's own (`epp` 1.0.0, built from
its source, with the plugins its chart configures) behind the same Envoy, reading the
same pool from the same Kubernetes API, each picker on one CPU and Envoy with one worker
on another ([results](../bench/results/gateway/2026-12-19-epp/summary.md): a 4-CPU cloud
VM, medians of 3 rounds).

What asking a picker costs, with engines that answer at once:

| | no picker | giong-gateway epp | the extension's epp |
|---|---|---|---|
| 84-byte request, 1,000 a second: p50 / p99 | 0.32 / 0.72 ms | 0.65 / 1.91 ms | 0.78 / 2.28 ms |
| 31 KB agent request, 1,000 a second: p50 / p99 | 0.39 / 0.82 ms | 0.82 / 1.97 ms | 6.36 / 83.1 ms |
| the picker's CPU per request at full load, small / 31 KB | | 16 / 68 µs | 157 / 922 µs |
| most requests a second through one Envoy worker, small / 31 KB | 19,316 / 14,533 | 7,314 / 4,571 | 4,784 / 1,023 |
| the picker's CPU for a streamed answer of 50 events | | 460 µs | 2,110 µs |
| the picker's resident memory, idle / at its peak | | 7.0 / 12.7 MiB | 51.3 / 77.2 MiB |

A picker is not free, whoever wrote it. Every request, and every piece of a streamed
answer, goes to the picker and back: with this one the proxy's own CPU for a small
request goes from 146 to 395 µs, one Envoy worker carries 7,314 small requests a second
in place of 19,316, and the first piece of a streamed answer comes after 1.50 ms in
place of 0.36 (p50). At 1,000 requests a second of 31 KB the extension's picker used 96%
of its one CPU, which is where its p99 comes from; with more CPUs it has more room.

Where conversations go, with engines that keep a prompt cache (18 agents, conversations
of 8 turns over a shared system prompt, three engines of 4 slots): the mean time to the
first piece of an answer, and the share of all prompt bytes an engine already held.

| shared system prompt | no picker | giong-gateway epp | two of them | the extension's epp |
|---|---|---|---|---|
| 24 KiB | 74 ms, 69% | 47 ms, 81% | 72 ms, 76% | 110 ms, 65% |
| 2 KiB ([results](../bench/results/gateway/2026-12-19-epp-short-system/summary.md)) | 71 ms, 49% | 48 ms, 68% | 68 ms, 61% | 38 ms, 73% |

Behind a long system prompt the extension's picker cannot tell conversations apart: its
prefix scorer reads the first 16,384 characters of a prompt unless configured otherwise
(256 blocks of 64). Behind a short one it is ahead of this picker (38 ms against 48, 73%
against 68%): it reads each engine's queue from the engine's metrics, which this picker
does not, and the busiest and the idlest engine got 34% and 33% of its requests against
37% and 28%. And two of these pickers lose most of what one gains (72 ms against 47):
each knows only the turns it routed itself, so a turn that reaches the other picker goes
by the prompt's start, which the conversations share. One picker keeps the gain; a second
is there for when the first is not.

Not there: it has not run in a cluster behind one of those gateways, nor against the
extension's conformance suite; there is no container image (the image is yours to build
around the binary); it reads no metrics from the model servers, so load is the requests
this picker has in flight, not an engine's queue or cache use; it knows no
`InferenceObjective` (priorities); and it writes no status to the pool.

## Release binaries

A [release](https://github.com/giong-run/Giong/releases/latest) carries
`giong-gateway-<version>-<target>.tar.gz` (`.zip` for Windows) for
`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` (static, no libc to match),
`aarch64-apple-darwin`, `x86_64-apple-darwin` and `x86_64-pc-windows-msvc`, each with:

- `.sha256`, the archive's checksum;
- `.cdx.json`, a CycloneDX bill of materials: every crate compiled in and the three that
  run only at build time (`cc` and what it needs, for ring's C), each with its version,
  license and package URL, and no other. The binary carries a list of its own
  (`cargo auditable`), so `cargo audit bin giong-gateway` checks the file you run against
  the advisory database; that list names seven crates more (serde and what builds it),
  which another crate of the workspace uses and this binary does not hold: cargo-auditable
  resolves features for the whole workspace, the bill of materials for this command alone;
- GitHub artifact attestations of the archive and of the binary in it: a SLSA build
  provenance and the bill of materials, signed with the release job's identity.

```sh
tar -xzf giong-gateway-<version>-x86_64-unknown-linux-musl.tar.gz
gh attestation verify giong-gateway-<version>-x86_64-unknown-linux-musl/giong-gateway \
    --repo giong-run/Giong \
    --signer-workflow giong-run/Giong/.github/workflows/release.yml
```

The crates of others in the binary are the ones [`third-party.txt`](third-party.txt)
names: the TLS stack (rustls, ring and what they need) and nothing else. HTTP, JSON, the
runtime, the signatures of receipts and the gateway are this repository's code. CI fails a
pull request that compiles in a crate the file does not name.

The build can be repeated. The release job builds the command twice, in its checkout and
from a copy of the sources in another directory with a cargo home of its own, and ships it
only if the two binaries are the same bytes; so does CI, on all five targets, for every
pull request that changes the build scripts, the gateway's manifest or `Cargo.lock`. To
check a release yourself, build its tag with the
same script and compare with the binary in the archive:

```sh
git clone --branch v<version> https://github.com/giong-run/Giong && cd Giong
cargo install cargo-auditable@0.7.7 --locked
scripts/build-gateway.sh x86_64-unknown-linux-musl     # prints the binary's SHA-256
sha256sum target/x86_64-unknown-linux-musl/release/giong-gateway
```

It is the same binary when the tools are the same: the Rust release the tag's
`.github/workflows/release.yml` names (`RUST_STABLE`) and, for the C in ring, the compiler of the runner image the release
ran on (`musl-gcc` of Ubuntu 24.04's `musl-tools` for Linux, Xcode's clang on macOS 15,
MSVC on Windows Server 2025). Another C compiler gives a working binary with another hash.
Where the checkout, cargo's home, the Rust toolchain and cargo-auditable are on the disk
does not matter: for `x86_64-unknown-linux-musl`, a build on another machine under other
paths gave the bytes CI built. The other four targets are checked from two directories on
one runner, not yet across machines. The archive itself is not byte-for-byte repeatable
(it holds file times); the binary in it is.

## Not yet

Health checks of engines that are not set aside or loading, and draining an engine by hand.
Noticing at once that an HTTP/1.1 client went away mid-answer (see
[Cancellation](#cancellation)). An OpenAI request is never translated: every engine the gateway knows speaks
OpenAI's API. A request that a provider answers with `429` or `529` (its rate limit,
its overload) goes to the client as it is, not to another backend of the model. A
sealed gateway cannot have a provider's API among its engines.

## Fuzzing

`fuzz/` holds eight targets: `scan` (the request scanner, held against giong-json on every
input), `config` (the configuration file), `translate_request` (Messages requests and
Chat Completions answers), `translate_stream` (a Chat Completions stream, which must
give the same events whole and cut into pieces), `usage` (the scanner that finds
`usage` in a streamed answer, the same whole and in pieces, with bounded memory),
`cache_hints` (a body marked for a provider's prompt cache must still scan to the same
model, be JSON, and equal the body the client sent once the gateway's marks are taken
out), `epp_kube` (what the Kubernetes API sends the endpoint picker: watch lines the
same whole and in pieces, events of the pods and of the pool, an `InferencePool`) and
`epp_exchange` (what a proxy sends the picker on one stream: a request is answered at
most once and with pods of the pool, its body comes back byte for byte, and no pod is
left with a request when the stream is gone).

```bash
cd giong-gateway && cargo +nightly fuzz run scan fuzz/seeds/scan -- -max_total_time=60
```
