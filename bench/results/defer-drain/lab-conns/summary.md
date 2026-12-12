# Benchmark lab results

Medians of all rounds (min to max in brackets). For each point, **bold** marks the best
runtime on that metric; the last column says whether giong (io_uring) is ahead, level
(within 3%) or behind the best of the others. Raw data: `raw.csv` and `raw/`.

On a shared cloud VM the tail (p99.9) moves by several times between rounds, as the
ranges show: a single stall of the VM lands there. Treat tail rows from a cloud VM as
indicative and decide on a bare-metal run.

## Where giong stands

| scenario | point | metric | giong | best other | ratio | |
|---|---|---|---:|---|---:|---|
| conns | 100 conns at 20000 rps | p99_us | 165.4 | monoio 142.8 | 1.16 | behind |
| conns | 100 conns at 20000 rps | p999_us | 1,806.3 | monoio 1,454.1 | 1.24 | behind |
| conns | 1000 conns at 20000 rps | p99_us | 130.8 | tokio 144.9 | 0.90 | ahead |
| conns | 1000 conns at 20000 rps | p999_us | 1,314.8 | tokio 1,200.1 | 1.10 | behind |
| conns | 8000 conns at 20000 rps | p99_us | 151.0 | tokio 139.8 | 1.08 | behind |
| conns | 8000 conns at 20000 rps | p999_us | 1,191.9 | monoio 1,077.2 | 1.11 | behind |

Higher is better for req/s and MB/s, lower for latency and memory.

## conns: 100 conns at 20000 rps

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | 20,000 | 63.4 (56.4 to 63.4) | 165 (120 to 973) | 1,806 (973 to 3,154) | 12.8 (11.5 to 12.9) | 4,252 (4,232 to 4,316) | 0.0 |
| giong-1.6.19 | 20,000 | 58.0 (52.4 to 63.1) | 150 (106 to 157) | 1,503 (600 to 1,978) | 11.2 (10.4 to 12.7) | 4,184 (4,124 to 4,192) | 0.0 |
| tokio | 20,000 (19,998 to 20,000) | **52.9 (52.6 to 60.8)** | 146 (115 to 167) | 1,479 (866 to 1,684) | **10.7 (10.2 to 12.6)** | 4,272 (4,272 to 4,320) | 0.0 |
| monoio | 20,000 | 62.6 (59.0 to 64.4) | **143 (134 to 162)** | **1,454 (1,014 to 1,610)** | 13.8 (12.7 to 14.3) | **3,644 (3,636 to 3,684)** | 0.0 |

## conns: 1000 conns at 20000 rps

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | 20,000 | 57.2 (52.6 to 63.4) | **131 (117 to 159)** | 1,315 (862 to 1,569) | 10.9 (9.1 to 12.4) | **12,384 (12,368 to 12,400)** | 0.0 |
| giong-1.6.19 | 20,000 | **53.6 (51.6 to 65.2)** | 154 (134 to 172) | 1,569 (1,233 to 1,651) | **10.1 (8.8 to 13.3)** | 12,404 (12,368 to 12,420) | 0.0 |
| tokio | 20,000 | 55.4 (51.8 to 57.5) | 145 (136 to 503) | **1,200 (1,151 to 12,222)** | 10.2 (9.7 to 11.4) | 16,096 (16,024 to 16,164) | 0.0 |
| monoio | 20,000 | 60.8 (60.3 to 66.8) | 212 (136 to 282) | 1,470 (1,053 to 1,839) | 12.3 (11.9 to 14.2) | 15,264 (15,256 to 15,268) | 0.0 |

## conns: 8000 conns at 20000 rps

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | 20,000 (20,000 to 20,000) | 64.4 (59.0 to 64.6) | 151 (141 to 196) | 1,192 (793 to 1,618) | 15.1 (12.8 to 15.4) | **75,168 (75,136 to 75,192)** | 0.0 |
| giong-1.6.19 | 20,000 | 62.3 (59.8 to 63.4) | 142 (133 to 235) | 1,315 (707 to 1,577) | 14.9 (13.6 to 15.0) | 76,168 (75,064 to 76,196) | 0.0 |
| tokio | **20,000 (20,000 to 20,000)** | **57.0 (56.7 to 63.1)** | **140 (139 to 220)** | 1,176 (780 to 2,580) | **12.9 (12.8 to 15.3)** | 107,548 (107,536 to 107,652) | 0.0 |
| monoio | 20,000 (20,000 to 20,000) | 70.4 (63.9 to 76.0) | 166 (141 to 232) | **1,077 (666 to 1,618)** | 18.6 (16.4 to 20.5) | 105,344 (105,300 to 105,360) | 0.0 |

## The matrix

| scenario | rows | where |
|---|---|---|
| cores | 1 core | cloud |
| cores | 2 cores | cloud |
| cores | 4, 8, 16+ cores | bare-metal (needs 2N CPUs: N for the server, N for the load) |
| conns | 100, 1k, 8k connections | cloud (the VM allows 20,000 file descriptors) |
| conns | 30k, 100k connections | bare-metal (needs 2N file descriptors) |
| memory | 1k, 8k idle connections | cloud |
| memory | 30k, 100k idle connections | bare-metal (needs 2N file descriptors) |
| payload | answers 1 KB, 16 KB, 64 KB, 1 MB; uploads 1 KB, 64 KB, 1 MB | cloud |
| mixed | 5% compute (~1 ms) among /json, 1 and 2 cores | cloud |
| overload | open loop past capacity, then recovery | cloud |
| loss | 0.1% and 1% packet loss | root (iptables) |
| latency | delay 1 ms +- 0.5 ms, spikes | netem (not on the cloud VM: no sch_netem) |
| soak | hours at steady load | bare-metal or a dedicated VM (long) |
