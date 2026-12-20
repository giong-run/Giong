Tokens are sums over the requests that got an answer. `price` is what the prompts cost in tokens at the full input price: tokens computed, plus those written to the cache times 1.25 (Anthropic), plus those read from it times the provider's price for a read (0.1 Anthropic, 0.1 OpenAI as set for this run).

| provider | model | workload | arm | answers | errors | prompt tokens | read from cache | written to cache | price | against plain | median ms |
|---|---|---|---|---|---|---|---|---|---|---|---|
| anthropic | claude-opus-5-5 | shared | plain | 20 | 0 | 150738 | 0 (0%) | 0 | 150738 | 1.00x | 990 |
| anthropic | claude-opus-5-5 | shared | hints | 20 | 0 | 150738 | 0 (0%) | 141113 | 186016 | 1.23x | 1001 |
| anthropic | claude-opus-5-5 | conversation | plain | 30 | 0 | 285085 | 0 (0%) | 0 | 285085 | 1.00x | 959 |
| anthropic | claude-opus-5-5 | conversation | hints | 30 | 0 | 285085 | 0 (0%) | 261431 | 350443 | 1.23x | 1029 |
| anthropic | claude-opus-5-5 | once | plain | 10 | 0 | 75259 | 0 (0%) | 0 | 75259 | 1.00x | 1725 |
| anthropic | claude-opus-5-5 | once | hints | 10 | 0 | 75259 | 0 (0%) | 0 | 75259 | 1.00x | 1224 |
| openai | gpt-5.5 | shared | plain | 20 | 0 | 125063 | 103680 (83%) | 0 | 31751 | 1.00x | 1528 |
| openai | gpt-5.5 | shared | hints | 19 | 1 | 118810 | 97920 (82%) | 0 | 30682 | 0.97x | 1391 |
| openai | gpt-5.5 | conversation | plain | 30 | 0 | 239419 | 195456 (82%) | 0 | 63509 | 1.00x | 1492 |
| openai | gpt-5.5 | conversation | hints | 30 | 0 | 239419 | 195200 (82%) | 0 | 63739 | 1.00x | 1352 |
| openai | gpt-5.5 | shared_fast | plain | 30 | 0 | 187623 | 167040 (89%) | 0 | 37287 | 1.00x | 1439 |
| openai | gpt-5.5 | shared_fast | hints | 29 | 1 | 181369 | 161280 (89%) | 0 | 36217 | 0.97x | 1459 |

A key the provider does not know, through the gateway:

- anthropic: status 502, `giong-error: GIONG-E4419`
- openai: status 502, `giong-error: GIONG-E4419`
