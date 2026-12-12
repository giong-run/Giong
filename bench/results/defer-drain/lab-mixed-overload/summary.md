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
| mixed | 1 core at 4000 rps | p99_us | 649.2 | giong-branch 571.4 | 1.14 | behind |
| mixed | 1 core at 4000 rps | p999_us | 1,454.1 | giong-branch 1,593.3 | 0.91 | ahead |
| mixed | 2 cores at 8000 rps | p99_us | 653.3 | giong-branch 534.5 | 1.22 | behind |
| mixed | 2 cores at 8000 rps | p999_us | 1,429.5 | giong-branch 1,134.6 | 1.26 | behind |
| overload | 1000 conns offered 600000 rps | goodput_rps | 97,967.3 | giong-branch 134,705.3 | 0.73 | behind |
| overload | 1000 conns offered 600000 rps | cpu_us_per_req | 9.9 | giong-branch 7.3 | 1.37 | behind |
| overload | 1000 conns offered 600000 rps | server_hwm_kib | 13,540.0 | giong-branch 13,596.0 | 1.00 | level |

Higher is better for req/s and MB/s, lower for latency and memory.

## mixed: 1 core at 4000 rps

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | 4,000 | 95.5 (88.8 to 98.0) | 649 (608 to 887) | **1,454 (1,372 to 2,187)** | 39.7 (37.2 to 42.8) | 3,784 (3,760 to 3,796) | 0.0 |
| giong-branch | 4,000 (4,000 to 4,000) | **94.0 (90.4 to 96.5)** | **571 (501 to 580)** | 1,593 (1,290 to 1,659) | **35.0 (35.0 to 36.6)** | 3,784 (3,756 to 3,792) | 0.0 |

- giong: json p99 649.2 us, p99.9 1372.2 us; json p99 608.3 us, p99.9 1454.1 us; json p99 886.8 us, p99.9 2187.3 us
- giong-branch: json p99 571.4 us, p99.9 1658.9 us; json p99 579.6 us, p99.9 1290.2 us; json p99 500.7 us, p99.9 1593.3 us

## mixed: 2 cores at 8000 rps

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | 8,000 | 80.6 (74.0 to 82.7) | 653 (584 to 670) | 1,430 (1,151 to 1,446) | 36.9 (35.8 to 37.5) | **4,648 (4,580 to 4,696)** | 0.0 |
| giong-branch | 8,000 (8,000 to 8,000) | **74.5 (72.4 to 77.6)** | **534 (513 to 555)** | **1,135 (1,094 to 1,339)** | **32.5 (31.2 to 33.0)** | 4,664 (4,640 to 4,664) | 0.0 |

- giong: json p99 653.3 us, p99.9 1445.9 us; json p99 583.7 us, p99.9 1151.0 us; json p99 669.7 us, p99.9 1429.5 us
- giong-branch: json p99 534.5 us, p99.9 1339.4 us; json p99 513.0 us, p99.9 1093.6 us; json p99 555.0 us, p99.9 1134.6 us

## overload: 1000 conns offered 600000 rps

| runtime | answers/s | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|
| giong | 97,967 (95,756 to 101,831) | 9.9 (9.5 to 10.1) | **13,540 (13,532 to 13,592)** | 0.0 |
| giong-branch | **134,705 (92,022 to 185,454)** | **7.3 (5.3 to 10.6)** | 13,596 (13,588 to 13,604) | 0.0 |

- giong: after: p99 110.8 us, p99.9 665.6 us, errors 0; after: p99 111.4 us, p99.9 882.7 us, errors 0; after: p99 100.6 us, p99.9 310.3 us, errors 0
- giong-branch: after: p99 103.7 us, p99.9 804.9 us, errors 0; after: p99 142.8 us, p99.9 1151.0 us, errors 0; after: p99 104.2 us, p99.9 616.4 us, errors 0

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
