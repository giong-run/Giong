Medians over rounds; times in ms; prompt tokens = tokens the two engines computed.

| target | answers | tool calls | prompt tokens per answer | ttft p50 | ttft p90 | ttft p99 | jct p50 | jct p99 | errors |
|---|---|---|---|---|---|---|---|---|---|
| least_loaded | 240 | 234 | 1069 | 16421 | 31912 | 51640 | 815371 | 836436 | 0 |
| round_robin | 240 | 233 | 1078 | 15886 | 32776 | 43005 | 830680 | 857296 | 0 |
| prefix | 240 | 229 | 1069 | 15986 | 33093 | 44033 | 824299 | 829325 | 0 |

Every round:

- round 1 least_loaded: 1069 prompt tokens per answer, ttft p50/p99 16421/51640 ms, jct p50 815371 ms, 234 tool calls, 0 errors
- round 1 round_robin: 1078 prompt tokens per answer, ttft p50/p99 15886/43005 ms, jct p50 830680 ms, 233 tool calls, 0 errors
- round 1 prefix: 1069 prompt tokens per answer, ttft p50/p99 15986/44033 ms, jct p50 824299 ms, 229 tool calls, 0 errors
