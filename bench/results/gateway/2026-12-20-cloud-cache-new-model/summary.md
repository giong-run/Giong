Tokens are sums over the requests that got an answer; a request the model refused (`stop_reason` "refusal") counts as an error. `price` is what the prompts cost in tokens at the full input price: tokens computed, plus those written to the cache times 1.25 (Anthropic) or 1.25 (OpenAI), plus those read from it times the provider's price for a read (0.1 Anthropic, 0.1 OpenAI as set for this run).

| provider | model | workload | arm | answers | errors | prompt tokens | read from cache | written to cache | price | against plain | median ms |
|---|---|---|---|---|---|---|---|---|---|---|---|
| openai | gpt-6.1-terra | shared | plain | 20 | 0 | 125103 | 118142 (94%) | 6901 | 20500 | 1.00x | 1809 |
| openai | gpt-6.1-terra | shared | hints | 20 | 0 | 125103 | 118142 (94%) | 6901 | 20500 | 1.00x | 1795 |
| openai | gpt-6.1-terra | conversation | plain | 30 | 0 | 239479 | 211088 (88%) | 28301 | 56575 | 1.00x | 1749 |
| openai | gpt-6.1-terra | conversation | hints | 30 | 0 | 239479 | 211088 (88%) | 28301 | 56575 | 1.00x | 1679 |
| openai | gpt-6.1-terra | shared_fast | plain | 30 | 0 | 187683 | 180351 (96%) | 7242 | 27178 | 1.00x | 1487 |
| openai | gpt-6.1-terra | shared_fast | hints | 30 | 0 | 187683 | 180351 (96%) | 7242 | 27178 | 1.00x | 1535 |

A key the provider does not know, through the gateway:

- openai: status 502, `giong-error: GIONG-E4419`
