# Large transfers under heavy loss: giong's engine of 1.6.44 and quinn-proto

`bench/quic`'s `path`: both sides of a connection in one thread, on virtual time. 100 Mbit/s, a queue
of 50 ms, each datagram lost with the same chance in both directions, no reordering, one stream. 100
seeds for each row, on 2026-12-30, with the engine of 1.6.44 (the fix of
[#1376](https://github.com/giong-run/Giong/issues/1376) in it) and quinn-proto 0.11.19. The time
begins with the first byte written, after the handshake. [`run.py`](run.py) makes
[`runs.csv`](runs.csv) and the table below.

- **At 1% loss the native engine is ahead** with 1 MiB and more: 1 to 10% less time, whoever
  receives.
- **At 5%** it is level with itself as the receiver, and takes up to 11% longer to a quinn-proto one.
- **From 10% on quinn-proto is faster**, the more the shorter the path: 1 MiB to a quinn-proto receiver
  takes 1.09 to 1.63 times as long at 10%, 1.27 to 2.70 times at 20% and 1.44 to 3.12 times at 30%.
  With the native engine on both sides it is up to 1.19 times at 10% and up to 2.12 at 20% (8 MiB, 1 ms).
- A quinn-proto receiver holds its ACKs back for longer after a loss, which costs the native sender more
  than its own: it opens its window by what is acknowledged (RFC 9438), quinn-proto by the time that
  passed (RFC 8312).
- Transfers that were lost are left out of the means and counted: at 30%, 7 of 500 from the native
  engine and none from quinn-proto; at 20% and 1 ms, none and 3 of 300.

"time" is the mean of the native engine over quinn-proto's.

| receiver | size | loss | round trip | native, s | quinn-proto, s | time | lost, native | lost, quinn-proto |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| the sender's engine | 0.1 MB | 1% | 1 ms | 0.009 | 0.009 | x1.00 | 0 | 0 |
| the sender's engine | 0.1 MB | 1% | 20 ms | 0.087 | 0.087 | x1.00 | 0 | 0 |
| the sender's engine | 0.1 MB | 1% | 100 ms | 0.421 | 0.436 | x0.97 | 0 | 0 |
| the sender's engine | 0.1 MB | 5% | 1 ms | 0.013 | 0.015 | x0.90 | 0 | 0 |
| the sender's engine | 0.1 MB | 5% | 20 ms | 0.151 | 0.162 | x0.93 | 0 | 0 |
| the sender's engine | 0.1 MB | 5% | 100 ms | 0.723 | 0.796 | x0.91 | 0 | 0 |
| the sender's engine | 0.1 MB | 10% | 1 ms | 0.024 | 0.028 | x0.85 | 0 | 0 |
| the sender's engine | 0.1 MB | 10% | 20 ms | 0.259 | 0.272 | x0.95 | 0 | 0 |
| the sender's engine | 0.1 MB | 10% | 100 ms | 1.203 | 1.343 | x0.90 | 0 | 0 |
| the sender's engine | 0.1 MB | 20% | 1 ms | 0.123 | 0.093 | x1.33 | 0 | 1 |
| the sender's engine | 0.1 MB | 20% | 20 ms | 0.568 | 0.573 | x0.99 | 0 | 0 |
| the sender's engine | 0.1 MB | 20% | 100 ms | 2.582 | 2.635 | x0.98 | 0 | 0 |
| the sender's engine | 1.0 MB | 1% | 1 ms | 0.089 | 0.090 | x0.99 | 0 | 0 |
| the sender's engine | 1.0 MB | 1% | 20 ms | 0.591 | 0.633 | x0.93 | 0 | 0 |
| the sender's engine | 1.0 MB | 1% | 100 ms | 2.798 | 3.123 | x0.90 | 0 | 0 |
| the sender's engine | 1.0 MB | 5% | 1 ms | 0.179 | 0.178 | x1.00 | 0 | 0 |
| the sender's engine | 1.0 MB | 5% | 20 ms | 2.543 | 2.552 | x1.00 | 0 | 0 |
| the sender's engine | 1.0 MB | 5% | 100 ms | 12.335 | 12.872 | x0.96 | 0 | 0 |
| the sender's engine | 1.0 MB | 10% | 1 ms | 0.434 | 0.376 | x1.15 | 0 | 0 |
| the sender's engine | 1.0 MB | 10% | 20 ms | 4.283 | 4.065 | x1.05 | 0 | 0 |
| the sender's engine | 1.0 MB | 10% | 100 ms | 20.388 | 20.148 | x1.01 | 0 | 0 |
| the sender's engine | 1.0 MB | 20% | 1 ms | 2.121 | 1.061 | x2.00 | 0 | 1 |
| the sender's engine | 1.0 MB | 20% | 20 ms | 8.979 | 7.024 | x1.28 | 0 | 0 |
| the sender's engine | 1.0 MB | 20% | 100 ms | 38.772 | 32.914 | x1.18 | 0 | 0 |
| the sender's engine | 8.4 MB | 1% | 1 ms | 0.722 | 0.735 | x0.98 | 0 | 0 |
| the sender's engine | 8.4 MB | 1% | 20 ms | 8.283 | 8.860 | x0.93 | 0 | 0 |
| the sender's engine | 8.4 MB | 1% | 100 ms | 39.544 | 44.160 | x0.90 | 0 | 0 |
| the sender's engine | 8.4 MB | 5% | 1 ms | 1.540 | 1.515 | x1.02 | 0 | 0 |
| the sender's engine | 8.4 MB | 5% | 20 ms | 22.319 | 22.245 | x1.00 | 0 | 0 |
| the sender's engine | 8.4 MB | 5% | 100 ms | 108.408 | 111.985 | x0.97 | 0 | 0 |
| the sender's engine | 8.4 MB | 10% | 1 ms | 3.688 | 3.105 | x1.19 | 0 | 0 |
| the sender's engine | 8.4 MB | 10% | 20 ms | 35.908 | 33.667 | x1.07 | 0 | 0 |
| the sender's engine | 8.4 MB | 10% | 100 ms | 170.952 | 166.638 | x1.03 | 0 | 0 |
| the sender's engine | 8.4 MB | 20% | 1 ms | 18.270 | 8.626 | x2.12 | 0 | 1 |
| the sender's engine | 8.4 MB | 20% | 20 ms | 77.240 | 56.892 | x1.36 | 0 | 0 |
| the sender's engine | 8.4 MB | 20% | 100 ms | 321.897 | 266.911 | x1.21 | 0 | 0 |
| quinn-proto | 1.0 MB | 1% | 2 ms | 0.103 | 0.107 | x0.96 | 0 | 0 |
| quinn-proto | 1.0 MB | 1% | 10 ms | 0.309 | 0.329 | x0.94 | 0 | 0 |
| quinn-proto | 1.0 MB | 1% | 20 ms | 0.598 | 0.633 | x0.94 | 0 | 0 |
| quinn-proto | 1.0 MB | 1% | 50 ms | 1.461 | 1.585 | x0.92 | 0 | 0 |
| quinn-proto | 1.0 MB | 1% | 100 ms | 2.817 | 3.123 | x0.90 | 0 | 0 |
| quinn-proto | 1.0 MB | 5% | 2 ms | 0.332 | 0.300 | x1.11 | 0 | 0 |
| quinn-proto | 1.0 MB | 5% | 10 ms | 1.392 | 1.301 | x1.07 | 0 | 0 |
| quinn-proto | 1.0 MB | 5% | 20 ms | 2.723 | 2.552 | x1.07 | 0 | 0 |
| quinn-proto | 1.0 MB | 5% | 50 ms | 6.640 | 6.383 | x1.04 | 0 | 0 |
| quinn-proto | 1.0 MB | 5% | 100 ms | 12.840 | 12.872 | x1.00 | 0 | 0 |
| quinn-proto | 1.0 MB | 10% | 2 ms | 0.895 | 0.549 | x1.63 | 0 | 0 |
| quinn-proto | 1.0 MB | 10% | 10 ms | 2.696 | 2.098 | x1.29 | 0 | 0 |
| quinn-proto | 1.0 MB | 10% | 20 ms | 4.978 | 4.065 | x1.22 | 0 | 0 |
| quinn-proto | 1.0 MB | 10% | 50 ms | 11.547 | 10.012 | x1.15 | 0 | 0 |
| quinn-proto | 1.0 MB | 10% | 100 ms | 21.975 | 20.152 | x1.09 | 0 | 0 |
| quinn-proto | 1.0 MB | 20% | 2 ms | 3.606 | 1.338 | x2.70 | 0 | 0 |
| quinn-proto | 1.0 MB | 20% | 10 ms | 6.868 | 3.819 | x1.80 | 0 | 0 |
| quinn-proto | 1.0 MB | 20% | 20 ms | 10.898 | 7.023 | x1.55 | 0 | 0 |
| quinn-proto | 1.0 MB | 20% | 50 ms | 22.649 | 16.720 | x1.35 | 0 | 0 |
| quinn-proto | 1.0 MB | 20% | 100 ms | 41.771 | 32.914 | x1.27 | 0 | 0 |
| quinn-proto | 1.0 MB | 30% | 2 ms | 10.169 | 3.262 | x3.12 | 1 | 0 |
| quinn-proto | 1.0 MB | 30% | 10 ms | 15.721 | 6.899 | x2.28 | 1 | 0 |
| quinn-proto | 1.0 MB | 30% | 20 ms | 22.296 | 12.151 | x1.83 | 2 | 0 |
| quinn-proto | 1.0 MB | 30% | 50 ms | 42.150 | 26.574 | x1.59 | 1 | 0 |
| quinn-proto | 1.0 MB | 30% | 100 ms | 73.956 | 51.280 | x1.44 | 2 | 0 |
