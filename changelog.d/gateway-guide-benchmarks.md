### Added

- **giong-gateway**: a guide, [Serve local models to agents](docs/guides/gateway.md)
  (also in `llms.txt` and on the site's guides): one model in one command, several
  engines under one name, engines the gateway starts, keys and limits, watching it, and
  its error codes. The README now has measurements with a real engine and against other
  gateways. In front of llama.cpp (a Qwen3-0.6B-shaped model on 3 CPU threads) the
  gateway changed neither the first token (584 vs 577 ms) nor tokens/s (34.2 both) beyond
  the noise between rounds; with two llama.cpp engines, routing by prompt read 14-18%
  fewer prompt tokens per answer than the other policies and cut the first token's p99 by
  a third. On one CPU against a mock engine it answered 46.3k req/s, against 3.0k for
  Bifrost and 61 for LiteLLM's proxy, using 4.7 MiB idle against 115.5 and 478.7 MiB. A
  30-turn agent session through it takes up to 0.2 ms more a turn passed through, 0.2 to
  0.4 ms translated. Loss: a client that goes away frees the engine's slot about one token
  later than it would direct (93-96 ms against 65 ms at the median), since over HTTP/1.1
  the gateway notices only when it next writes to the client.
