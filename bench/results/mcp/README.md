# giong-mcp-server against rmcp

`bench/mcp.sh` on the machine in machine.txt: one small tool, the sum of two numbers,
called over HTTP with 64 connections. rmcp 3.17.0 is the official Rust library, here on
axum, without sessions and with JSON answers. Release builds with LTO.

- raw.tsv: every round (4), the order of the servers turning.
- median.tsv: the median round.

| CPUs | MCP | Calls/s | CPU time for a call | Peak memory |
|---|---|---|---|---|
| 1 | 2026-07-28 | 115,009 vs 23,033, 5.0x | 8.7 vs 43.4 µs | 6.5 vs 11.0 MB |
| 1 | 2025-11-25 | 150,766 vs 28,932, 5.2x | 6.6 vs 34.6 µs | 5.0 vs 10.9 MB |
| 2 | 2026-07-28 | 217,647 vs 35,926, 6.1x | 9.2 vs 52.3 µs | 6.9 vs 14.3 MB |
| 2 | 2025-11-25 | 276,446 vs 44,386, 6.2x | 7.2 vs 42.3 µs | 6.9 vs 14.0 MB |

p99 with 2 CPUs: 0.44-0.50 ms vs 2.87-3.58 ms (2026-07-28), 0.31-0.43 ms vs 2.35-3.35 ms
(2025-11-25). The servers are full here, so this is time spent in a queue and not what a
quiet server answers in.

## Caveats

- The tool does nothing. What a real one does (a query, a call to another service) costs the
  same on both, so the whole answer gains less than 5x, often far less.
- This compares whole servers: the library, its HTTP server and its runtime. It does not say
  how much of the difference comes from which.
- A shared 4-core cloud VM; the server and wrk share it, on CPUs of their own, over loopback.
  The servers used all the CPU time they had, but rmcp on 2 CPUs, which used 93-95% of it.
- rmcp ran as its settings allow for such a call, not tuned beyond that.
- Not measured: stdio, event streams, prompts, resources, many tools, large answers.
