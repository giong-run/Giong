# `/v1/responses` against OpenAI's API, 2026-12-21

What giong-gateway's `POST /v1/responses` does with OpenAI's own Responses API: 22
requests through the gateway, their answers as they came, and the gateway's token
counters before and after each.

- **giong**: commit `d87ebc6f` (1.6.30 plus #1076), `giong-gateway` built with `--release`.
- **Machine**: an Apple silicon iMac, macOS (Darwin 24.6.0).
- **Models**: `gpt-6.2-sol`, `gpt-6.3-astra`, `gpt-6.1-terra`, each a gateway model with
  one backend at `https://api.openai.com`, `cache_hints` off, 4 slots. The three models
  ran side by side; the cases of one model ran in order.

## Cases

| case | request |
|---|---|
| `a-plain` | one short question, no stream |
| `b-plain-stream` | the same with `"stream": true` |
| `c-tool`, `c-tool-stream` | a question that needs the function tool `get_weather`; no `reasoning` setting sent |
| `d-long-stream-1` to `-3` | about 80 KiB of ordinary English prose as `instructions`, streamed; the same request three times, 6 to 10 s apart |
| `e-no-v1-path` | case a on the path `/responses` (`gpt-6.2-sol` only) |
| `e-get-by-id` | `GET /v1/responses/{id}` with the id of case a's answer (`gpt-6.2-sol` only) |

## Results

All 22 `POST` requests were answered with status 200. Cases a, b, d and `e-no-v1-path`
gave a `message`; both tool cases gave a `function_call` of `get_weather` with
`{"city":"Hanoi"}` on every model. `GET /v1/responses/{id}` was answered 404 by the
gateway, which serves only the making of a response.

OpenAI's `usage`, as input / cached / cache write / output tokens:

| case | gpt-6.2-sol | gpt-6.3-astra | gpt-6.1-terra |
|---|---|---|---|
| `a-plain` | 23 / 0 / 0 / 12 | 23 / 0 / 0 / 11 | 23 / 0 / 0 / 11 |
| `b-plain-stream` | 23 / 0 / 0 / 11 | 23 / 0 / 0 / 11 | 23 / 0 / 0 / 12 |
| `c-tool` | 65 / 0 / 0 / 19 | 55 / 0 / 0 / 19 | 55 / 0 / 0 / 19 |
| `c-tool-stream` | 65 / 0 / 0 / 19 | 55 / 0 / 0 / 19 | 55 / 0 / 0 / 19 |
| `d-long-stream-1` | 17538 / 0 / 0 / 77 | 17538 / 0 / 0 / 34 | 17538 / 0 / 17535 / 35 |
| `d-long-stream-2` | 17538 / 0 / 0 / 61 | 17538 / 0 / 0 / 35 | 17538 / 17535 / 0 / 35 |
| `d-long-stream-3` | 17538 / 0 / 0 / 73 | 17538 / 0 / 0 / 45 | 17538 / 17535 / 0 / 36 |
| `e-no-v1-path` | 23 / 0 / 0 / 11 | | |

**The gateway's counters.** For all 22 answers `giong_gateway_tokens_total` moved by
exactly the provider's usage: `input` by the input tokens less the cached ones, `cached`
by the cached ones, `output` by the output tokens. `python3 check.py` repeats the check
on the files here.

**The last event of a long stream.** `response.completed` repeats the whole response,
the instructions included. In case d it was 83,853 to 84,045 bytes, over the 64 KiB from
which the gateway reads only an event's last 16 KiB. The `usage` object started 675 to
683 bytes before the event's end, inside that part.

## Observations

Stated as seen, not explained:

- OpenAI reports `cache_write_tokens` inside `input_tokens`. The gateway has no kind of
  its own for them and counts them as `input`.
- `gpt-6.2-sol` and `gpt-6.3-astra` reported no cache write and no cache read over the
  three identical prompts of case d. `gpt-6.1-terra` wrote 17,535 tokens on the first
  and read 17,535 on the second and third. Three requests are too few to say why.

## Files

`<model>/<case>.` followed by:

- `request.json`: the body as sent. Case d has one file, `d-long-stream.request.json`,
  for its three requests, with `@prompt.txt` where the text of [`prompt.txt`](prompt.txt)
  stood. All nine requests of case d, three per model, used that text.
- `status.txt`: the HTTP status.
- `response.json` or `response.sse`: the answer's body, a stream as it came. Two values
  that describe the OpenAI account are overwritten with as many `x`:
  `access_programs.cyber` and `billing.payer`. Nothing else is changed, and the sizes are
  those received.
- `metrics-before.txt`, `metrics-after.txt`: the `giong_gateway_tokens_total` lines of
  `/metrics`. The other models' lines also move, since the models ran side by side.

The response headers are not here.
