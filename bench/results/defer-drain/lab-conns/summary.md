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
| conns | 100 conns at 20000 rps | p99_us | 200.2 | tokio 179.7 | 1.11 | behind |
| conns | 100 conns at 20000 rps | p999_us | 1,822.7 | monoio 1,183.7 | 1.54 | behind |
| conns | 1000 conns at 20000 rps | p99_us | 163.3 | monoio 195.1 | 0.84 | ahead |
| conns | 1000 conns at 20000 rps | p999_us | 1,372.2 | giong-branch 1,355.8 | 1.01 | level |
| conns | 8000 conns at 20000 rps | p99_us | 169.5 | tokio 162.3 | 1.04 | behind |
| conns | 8000 conns at 20000 rps | p999_us | 1,034.2 | giong-branch 944.1 | 1.10 | behind |

Higher is better for req/s and MB/s, lower for latency and memory.

## conns: 100 conns at 20000 rps

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | 20,000 | 61.3 (59.3 to 64.9) | 200 (176 to 341) | 1,823 (1,593 to 8,487) | 12.0 (11.1 to 12.4) | 4,108 (4,060 to 4,116) | 0.0 |
| giong-branch | 20,000 | **58.0 (54.9 to 62.3)** | 202 (151 to 429) | 1,339 (936 to 1,962) | **11.1 (10.6 to 11.8)** | 4,116 (4,084 to 4,144) | 0.0 |
| tokio | 20,000 | 60.3 (57.2 to 63.6) | **180 (177 to 347)** | 1,856 (1,110 to 1,929) | 12.4 (10.9 to 13.1) | 4,224 (4,220 to 4,256) | 0.0 |
| monoio | 20,000 | 66.8 (66.3 to 70.9) | 212 (193 to 551) | **1,184 (1,143 to 2,085)** | 15.7 (13.4 to 16.2) | **3,648 (3,644 to 3,652)** | 0.0 |

## conns: 1000 conns at 20000 rps

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | 20,000 | 63.6 (62.3 to 63.9) | **163 (139 to 203)** | 1,372 (1,069 to 1,454) | 13.5 (12.7 to 13.6) | 12,344 (12,308 to 12,404) | 0.0 |
| giong-branch | 20,000 | **62.6 (61.6 to 64.1)** | 217 (153 to 308) | **1,356 (1,208 to 1,929)** | **13.3 (12.8 to 13.5)** | **12,304 (12,296 to 12,332)** | 0.0 |
| tokio | 20,000 (20,000 to 20,000) | 63.9 (62.6 to 64.6) | 208 (183 to 288) | 1,593 (1,405 to 2,236) | 13.9 (13.1 to 14.0) | 16,048 (16,004 to 16,052) | 0.0 |
| monoio | 20,000 | 70.9 (68.9 to 70.9) | 195 (161 to 205) | 1,511 (1,405 to 1,552) | 17.4 (16.6 to 17.5) | 15,212 (15,212 to 15,228) | 0.0 |

## conns: 8000 conns at 20000 rps

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | 20,000 (20,000 to 20,000) | 63.1 (61.3 to 63.1) | 170 (147 to 184) | 1,034 (776 to 1,593) | **15.1 (14.5 to 15.3)** | 75,092 (75,080 to 75,092) | 0.0 |
| giong-branch | 20,000 | 64.1 (61.6 to 64.4) | 176 (141 to 280) | **944 (899 to 1,716)** | 15.8 (14.9 to 15.8) | **75,036 (74,912 to 75,044)** | 0.0 |
| tokio | 20,000 (20,000 to 20,000) | **61.8 (60.3 to 63.4)** | **162 (148 to 175)** | 1,274 (801 to 1,667) | 15.1 (14.6 to 15.6) | 107,548 (107,540 to 107,560) | 0.0 |
| monoio | **20,000** | 71.4 (71.4 to 72.4) | 220 (156 to 364) | 1,831 (1,192 to 3,482) | 19.4 (19.1 to 19.4) | 105,340 (105,320 to 105,340) | 0.0 |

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
