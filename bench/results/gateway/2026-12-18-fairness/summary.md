Medians over rounds; times in ms.

| queue order | key | ok | errors | ttft_p50 | ttft_p90 | ttft_p99 | e2e_p50 | e2e_p99 |
|---|---|---|---|---|---|---|---|---|
| fifo | light | 51 | 0 | 75615 | 105260 | 107214 | 76221 | 107650 |
| fifo | heavy | 352 | 0 | 66034 | 101193 | 107850 | 67849 | 109485 |
| fair_by_key | light | 51 | 0 | 706 | 1260 | 1599 | 1168 | 2067 |
| fair_by_key | heavy | 352 | 0 | 64441 | 97160 | 102288 | 66281 | 104047 |
