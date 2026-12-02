# Timer wheel: the top level's next slot (changelog.d/timer-wheel-top-level.md)

The fix starts the search for the next occupied slot one slot later, which is one more
addition each time the wheel looks for its next deadline.

`scripts/instr.py measure --cases timeout,yield,tcp-echo,http1 --rounds 3`, main 37aa5e4
(`instr-main.txt`) and this change (`instr-change.txt`), one after the other on a 4-vCPU
cloud VM (Linux 6.18). Medians, instructions per operation:

| driver | case | main | change |
|---|---|---|---|
| io_uring | yield | 331.2 | 331.2 |
| io_uring | timeout | 98.1 | 98.1 |
| io_uring | tcp-echo | 3,235.0 | 3,235.0 |
| io_uring | http1 | 6,435.6 | 6,437.6 (+0.03%) |
| epoll | yield | 308.3 | 308.3 |
| epoll | timeout | 98.1 | 98.1 |
| epoll | tcp-echo | 4,089.4 | 4,089.4 |
| epoll | http1 | 7,269.8 | 7,271.8 (+0.03%) |

Allocations did not change. The http1 cost is 2 instructions per request, inside the
baseline's tolerance, so `bench/instr/baseline.csv` keeps its rows.
