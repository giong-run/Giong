Medians over rounds; times in ms; prompt tokens = tokens the two engines computed.

| target | answers | tool calls | prompt tokens per answer | ttft p50 | ttft p90 | ttft p99 | jct p50 | jct p99 | errors |
|---|---|---|---|---|---|---|---|---|---|
| least_loaded | 120 | 107 | 1031 | 6569 | 16789 | 29023 | 456272 | 501565 | 0 |
| round_robin | 120 | 109 | 1125 | 5899 | 21643 | 48583 | 512302 | 544234 | 0 |
| prefix | 120 | 110 | 562 | 5534 | 10223 | 12196 | 389671 | 392968 | 0 |

Every round:

- round 1 least_loaded: 1121 prompt tokens per answer, ttft p50/p99 6794/27724 ms, jct p50 456272 ms, 114 tool calls, 0 errors
- round 1 round_robin: 1125 prompt tokens per answer, ttft p50/p99 5899/52568 ms, jct p50 510335 ms, 116 tool calls, 0 errors
- round 1 prefix: 562 prompt tokens per answer, ttft p50/p99 5534/12896 ms, jct p50 374356 ms, 110 tool calls, 0 errors
- round 2 round_robin: 1130 prompt tokens per answer, ttft p50/p99 6392/48583 ms, jct p50 512302 ms, 109 tool calls, 0 errors
- round 2 prefix: 562 prompt tokens per answer, ttft p50/p99 5639/12196 ms, jct p50 389671 ms, 115 tool calls, 0 errors
- round 2 least_loaded: 1017 prompt tokens per answer, ttft p50/p99 5881/29023 ms, jct p50 447644 ms, 107 tool calls, 0 errors
- round 3 prefix: 561 prompt tokens per answer, ttft p50/p99 5269/12078 ms, jct p50 405585 ms, 101 tool calls, 0 errors
- round 3 least_loaded: 1031 prompt tokens per answer, ttft p50/p99 6569/44053 ms, jct p50 518218 ms, 102 tool calls, 0 errors
- round 3 round_robin: 1121 prompt tokens per answer, ttft p50/p99 5841/35285 ms, jct p50 542472 ms, 108 tool calls, 0 errors
