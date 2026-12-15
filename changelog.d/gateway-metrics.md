### Added

- **giong-gateway** (in the workspace, not published yet): `GET /metrics`, in Prometheus'
  text format or OpenMetrics: requests by model and status class, errors by code, queue
  wait, time to first byte per engine, gaps between streamed pieces, request duration,
  tokens (input, cached, output) from the engines' `usage`, the queue, broken streams,
  and each engine's in-flight requests, slots, health and failures; with the runtime's
  worker and process families once `Gateway::serve` runs. About 170 ns of CPU per request
  and 130 ns per streamed piece.
- **giong-gateway**, **giong-mcp**: a served gateway shows its models (`waiting`,
  `broken_streams`) and engines (`in_flight`, `slots`, `healthy`, `failures`) in
  giong-mcp's `sources` tool.
- **giong-gateway**: `bench/gateway-late-binding.sh` measures the queue in the gateway
  against engines that queue for themselves, with one engine four times slower: first
  token p99 200.4 ms against 497.0 ms for a least-connections balancer and 2,053.7 ms
  for round robin (which also answered a third as many requests); the median is higher,
  138.0 ms against 101.4 ms.
