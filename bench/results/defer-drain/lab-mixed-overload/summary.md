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
| mixed | 1 core at 4000 rps | p99_us | 796.7 | giong-branch 534.5 | 1.49 | behind |
| mixed | 1 core at 4000 rps | p999_us | 1,830.9 | giong-branch 1,626.1 | 1.13 | behind |
| mixed | 2 cores at 8000 rps | p99_us | 776.2 | giong-branch 682.0 | 1.14 | behind |
| mixed | 2 cores at 8000 rps | p999_us | 1,716.2 | giong-branch 2,252.8 | 0.76 | ahead |
| overload | 1000 conns offered 600000 rps | goodput_rps | 201,128.1 | giong-branch 109,983.4 | 1.83 | ahead |
| overload | 1000 conns offered 600000 rps | cpu_us_per_req | 4.9 | giong-branch 8.8 | 0.56 | ahead |
| overload | 1000 conns offered 600000 rps | server_hwm_kib | 13,540.0 | giong-branch 13,568.0 | 1.00 | level |

Higher is better for req/s and MB/s, lower for latency and memory.

## mixed: 1 core at 4000 rps

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | 4,000 (4,000 to 4,000) | 95.5 (95.0 to 95.5) | 797 (637 to 801) | 1,831 (1,454 to 1,880) | 39.4 (38.4 to 40.0) | **3,780 (3,748 to 3,784)** | 0.0 |
| giong-branch | 4,000 (4,000 to 4,000) | **91.4 (91.4 to 96.5)** | **534 (509 to 805)** | **1,626 (1,454 to 2,630)** | **34.7 (34.7 to 37.5)** | 3,788 (3,780 to 3,796) | 0.0 |

- giong: json p99 636.9 us, p99.9 1454.1 us; json p99 800.8 us, p99.9 1830.9 us; json p99 796.7 us, p99.9 1880.1 us
- giong-branch: json p99 534.5 us, p99.9 1626.1 us; json p99 508.9 us, p99.9 1454.1 us; json p99 804.9 us, p99.9 2629.6 us

## mixed: 2 cores at 8000 rps

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | 8,000 (8,000 to 8,000) | 78.6 (78.6 to 81.2) | 776 (682 to 793) | **1,716 (1,208 to 2,351)** | 38.1 (37.2 to 38.9) | **4,624 (4,616 to 4,636)** | 0.0 |
| giong-branch | **8,000** | **77.6 (76.0 to 80.1)** | **682 (571 to 686)** | 2,253 (1,536 to 2,269) | **34.2 (34.2 to 34.4)** | 4,640 (4,636 to 4,660) | 0.0 |

- giong: json p99 776.2 us, p99.9 2351.1 us; json p99 792.6 us, p99.9 1716.2 us; json p99 682.0 us, p99.9 1208.3 us
- giong-branch: json p99 682.0 us, p99.9 2269.2 us; json p99 686.1 us, p99.9 2252.8 us; json p99 571.4 us, p99.9 1536.0 us

## overload: 1000 conns offered 600000 rps

| runtime | answers/s | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|
| giong | **201,128 (134,882 to 208,696)** | **4.9 (4.7 to 7.2)** | **13,540 (13,496 to 13,544)** | 0.0 |
| giong-branch | 109,983 (99,660 to 121,428) | 8.8 (8.0 to 9.7) | 13,568 (13,516 to 13,572) | 0.0 |

- giong: after: p99 151.0 us, p99.9 1347.6 us, errors 0; after: p99 225.8 us, p99.9 1699.8 us, errors 0; after: p99 273.4 us, p99.9 2809.9 us, errors 0
- giong-branch: after: p99 187.9 us, p99.9 1495.0 us, errors 0; after: p99 132.6 us, p99.9 1667.1 us, errors 0; after: p99 251.4 us, p99.9 1749.0 us, errors 0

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
