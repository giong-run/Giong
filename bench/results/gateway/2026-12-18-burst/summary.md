The five keys together, medians over rounds; times in ms, each the median of the five keys and (the worst of them).

| run | answers | errors | ttft_p50 | ttft_p99 | e2e_p50 | e2e_p99 | burst key: answers | errors |
|---|---|---|---|---|---|---|---|---|
| alone | 145 | 0 | 22 (24) | 42 (57) | 136 (159) | 352 (369) |  |  |
| fifo | 133 | 14 | 4261 (7339) | 27241 (27447) | 4510 (7609) | 27562 (27861) | 63 | 9937 |
| fair_by_key | 145 | 0 | 255 (383) | 1498 (2587) | 631 (723) | 1952 (3064) | 48 | 9952 |
