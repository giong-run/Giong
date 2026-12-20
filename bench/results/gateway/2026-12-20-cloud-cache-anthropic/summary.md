Tokens are sums over the requests that got an answer; a request the model refused (`stop_reason` "refusal") counts as an error. `price` is what the prompts cost in tokens at the full input price: tokens computed, plus those written to the cache times 1.25 (Anthropic) or 1.0 (OpenAI), plus those read from it times the provider's price for a read (0.1 Anthropic, 0.1 OpenAI as set for this run).

| provider | model | workload | arm | answers | errors | prompt tokens | read from cache | written to cache | price | against plain | median ms |
|---|---|---|---|---|---|---|---|---|---|---|---|
| anthropic | claude-opus-5-5 | shared | plain | 20 | 0 | 195979 | 0 (0%) | 0 | 195979 | 1.00x | 1635 |
| anthropic | claude-opus-5-5 | shared | hints | 20 | 0 | 195979 | 173664 (89%) | 9648 | 42093 | 0.21x | 1826 |
| anthropic | claude-opus-5-5 | conversation | plain | 30 | 0 | 375534 | 0 (0%) | 0 | 375534 | 1.00x | 1152 |
| anthropic | claude-opus-5-5 | conversation | hints | 30 | 0 | 375534 | 300292 (80%) | 44460 | 116386 | 0.31x | 1524 |
| anthropic | claude-opus-5-5 | once | plain | 10 | 0 | 99208 | 0 (0%) | 0 | 99208 | 1.00x | 1689 |
| anthropic | claude-opus-5-5 | once | hints | 10 | 0 | 99208 | 0 (0%) | 0 | 99208 | 1.00x | 1852 |

A key the provider does not know, through the gateway:

- anthropic: status 502, `giong-error: GIONG-E4419`
