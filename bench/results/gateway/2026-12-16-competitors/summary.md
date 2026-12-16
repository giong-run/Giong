# giong-gateway, LiteLLM and Bifrost in front of one engine

date=2026-12-16T06:10Z kernel=6.18.44-fc-v2641 cpus=4; cpu=Intel(R) Xeon(R) Processor @ 2.30GHz; giong=5c9926b6; litellm=1.113.5; bifrost=bifrost-http 84c6837ad931; bifrost_modules=github.com/maximhq/bifrost/core@v1.7.10 github.com/maximhq/bifrost/framework@v1.5.10 github.com/maximhq/bifrost/plugins/compat@v0.1.36 github.com/maximhq/bifrost/plugins/governance@v1.6.14 github.com/maximhq/bifrost/plugins/logging@v1.6.10 github.com/maximhq/bifrost/plugins/maxim@v1.6.37 github.com/maximhq/bifrost/plugins/mocker@v1.5.37 github.com/maximhq/bifrost/plugins/modelcatalogresolver@v1.0.18 github.com/maximhq/bifrost/plugins/otel@v1.4.9 github.com/maximhq/bifrost/plugins/prompts@v1.0.37 github.com/maximhq/bifrost/plugins/semanticcache@v1.5.37 github.com/maximhq/bifrost/plugins/telemetry@v1.5.37 github.com/maximhq/maxim-go@v0.2.1  (transports v1.6.11 source); light_rate=50 rate=500 tokens=50 gap_us=20000 run_seconds=10 warmup=3 rounds=3

Medians over rounds.

| | direct | giong | litellm | bifrost |
|---|---|---|---|---|
| light rate: p50 | 0.33 ms | 0.54 ms | 15.61 ms | 0.97 ms |
| light rate: p99 | 1.29 ms | 2.06 ms | 179.83 ms | 3.12 ms |
| fixed rate: p50 | 0.22 ms | 0.33 ms | falls behind | 0.98 ms |
| fixed rate: p99 | 0.89 ms | 1.28 ms | falls behind | 2.96 ms |
| fixed rate: errors | 0 | 0 | 0 | 0 |
| as fast as it goes: req/s | 85,801 | 46,266 | 61 | 2,969 |
| as fast as it goes: p99 | 0.69 ms | 1.10 ms | 666.71 ms | 34.98 ms |
| 100 streams: first token p50 | 0.23 ms | 1.15 ms | 928.05 ms | 2.60 ms |
| 100 streams: first token p99 | 1.05 ms | 3.46 ms | 2372.25 ms | 64.25 ms |
| 100 streams: gap p99 | 20.92 ms | 21.17 ms | 1021.90 ms | 30.03 ms |
| memory idle |  | 4.7 MiB | 478.7 MiB | 115.5 MiB |
| memory after 100 streams |  | 6.3 MiB | 570.0 MiB | 139.1 MiB |
