# Gateways in front of a real engine

date=2026-12-18T08:38Z kernel=6.18.44-fc-v2836 cpus=4; cpu=Intel(R) Xeon(R) Processor @ 2.30GHz; model=qwen3-small-shape-q8_0.gguf bytes=115364864; llama_server=version: 1.1.1-dev (build 1, commit 96ffc68); giong=1aa8088b giong_gateway=giong-gateway 1.6.23; litellm=1.113.5; bifrost=84c6837ad931 core@v1.7.10; aigw=Envoy AI Gateway CLI: dev envoy=1.40.2; vllm_router=vllm-router 0.1.18+1; slots=8 engine_cpus=0-1 engine_threads=2 gw_cpu=2 client_cpu=3; rates=1 2 words=200 tokens=128 run_seconds=90 warmup=15 rounds=3

## Steady load

Medians over rounds. Times in ms from when the request was due; CPU in ms of the gateway's processes per 1,000 streamed tokens.

### openai, 1 requests/s

| | answers | errors | short | ttft p50 | ttft p99 | ttft p99.9 | gap p50 | gap p99 | gap p99.9 | answer p99 | memory | CPU / 1k tokens |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| engine alone | 88 | 0 | 23 | 59.9 | 100.2 | 100.2 | 6.45 | 19.71 | 64.97 | 2104.9 |  |  |
| giong-gateway | 88 | 0 | 32 | 59.9 | 109.4 | 109.4 | 5.29 | 16.33 | 61.80 | 1810.5 | 4.9 MiB | 48.3 |
| LiteLLM | 88 | 0 | 27 | 72.9 | 116.4 | 116.4 | 5.50 | 20.19 | 64.80 | 1982.4 | 520.0 MiB | 758.7 |
| Bifrost | 88 | 0 | 16 | 60.0 | 110.8 | 110.8 | 4.94 | 19.82 | 64.29 | 2089.4 | 137.2 MiB | 146.3 |
| Envoy AI Gateway | 88 | 0 | 41 | 62.0 | 106.5 | 106.5 | 5.67 | 19.11 | 65.36 | 1884.0 | 289.1 MiB | 292.9 |
| vLLM Router | 88 | 0 | 37 | 60.0 | 105.6 | 105.6 | 6.25 | 21.09 | 66.75 | 2100.0 | 28.0 MiB | 71.6 |

### openai, 2 requests/s

| | answers | errors | short | ttft p50 | ttft p99 | ttft p99.9 | gap p50 | gap p99 | gap p99.9 | answer p99 | memory | CPU / 1k tokens |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| engine alone | 163 | 0 | 85 | 69.2 | 381.8 | 434.5 | 11.02 | 64.83 | 81.10 | 3052.0 |  |  |
| giong-gateway | 163 | 0 | 111 | 69.0 | 579.9 | 648.4 | 11.11 | 66.08 | 81.44 | 2889.8 | 5.0 MiB | 49.0 |
| LiteLLM | 163 | 0 | 83 | 89.5 | 477.1 | 861.7 | 14.18 | 69.83 | 86.41 | 3348.0 | 523.5 MiB | 742.1 |
| Bifrost | 162 | 0 | 71 | 69.0 | 590.3 | 776.6 | 11.69 | 65.61 | 78.67 | 3326.1 | 112.6 MiB | 144.1 |
| Envoy AI Gateway | 163 | 0 | 115 | 70.7 | 323.4 | 347.1 | 10.98 | 64.38 | 75.90 | 2939.9 | 280.3 MiB | 238.0 |
| vLLM Router | 163 | 0 | 119 | 73.2 | 375.4 | 530.8 | 13.20 | 68.74 | 78.43 | 3171.9 | 30.0 MiB | 57.2 |

### anthropic, 1 requests/s

| | answers | errors | short | ttft p50 | ttft p99 | ttft p99.9 | gap p50 | gap p99 | gap p99.9 | answer p99 | memory | CPU / 1k tokens |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| engine alone | 88 | 0 | 32 | 59.7 | 105.4 | 105.4 | 6.49 | 20.91 | 64.39 | 2301.7 |  |  |
| giong-gateway | 88 | 0 | 44 | 59.0 | 99.0 | 99.0 | 5.61 | 18.96 | 62.20 | 1946.0 | 5.0 MiB | 50.6 |

### anthropic, 2 requests/s

| | answers | errors | short | ttft p50 | ttft p99 | ttft p99.9 | gap p50 | gap p99 | gap p99.9 | answer p99 | memory | CPU / 1k tokens |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| engine alone | 163 | 0 | 90 | 71.4 | 477.9 | 628.7 | 12.29 | 67.58 | 78.07 | 3364.3 |  |  |
| giong-gateway | 163 | 0 | 109 | 72.0 | 649.4 | 903.1 | 12.61 | 67.89 | 86.12 | 3235.3 | 5.1 MiB | 51.4 |

## Cold start

Medians over runs: from starting the gateway's command to its first answer, the first streamed answer's time to its first token, and the memory after it.

| | start to ready | first answer ttft | memory after it |
|---|---|---|---|
| giong-gateway | 26 ms | 57.3 ms | 4.8 MiB |
| LiteLLM | 6530 ms | 71.5 ms | 520.9 MiB |
| Bifrost | 260 ms | 58.9 ms | 114.3 MiB |
| Envoy AI Gateway | 2193 ms | 58.1 ms | 316.2 MiB |
| vLLM Router | 133 ms | 55.0 ms | 25.7 MiB |

## Endurance: giong-gateway, 59 minutes

Medians over the first and the last ten minutes.

| | answers/min | errors | ttft p99 | gap p99 | gap p99.9 | memory | CPU s/min |
|---|---|---|---|---|---|---|---|
| first 10 min | 126 | 0 | 854.6 ms | 70.89 ms | 101.10 ms | 5.2 MiB | 0.73 |
| last 10 min | 121 | 0 | 732.4 ms | 67.52 ms | 76.89 ms | 5.8 MiB | 0.70 |

Largest memory seen: 5.8 MiB; errors in all: 0.
