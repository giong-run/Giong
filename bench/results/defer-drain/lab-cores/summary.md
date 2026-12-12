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
| cores | 1 core | rps | 184,366.2 | giong-branch 218,411.3 | 0.84 | behind |
| cores | 1 core | cpu_us_per_req | 5.4 | giong-branch 4.6 | 1.18 | behind |
| cores | 2 cores | rps | 491,786.0 | giong-branch 488,208.8 | 1.01 | level |
| cores | 2 cores | cpu_us_per_req | 4.0 | giong-branch 4.1 | 0.99 | level |

Higher is better for req/s and MB/s, lower for latency and memory.

## cores: 1 core

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | 184,366 (176,297 to 200,274) | 327 (302 to 349) | 499 (472 to 555) | **662 (559 to 1,511)** | 5.4 (4.9 to 5.7) | 4,048 (4,016 to 4,060) | 0.0 |
| giong-branch | **218,411 (194,375 to 224,872)** | **286 (273 to 304)** | 466 (357 to 641) | 801 (539 to 1,520) | **4.6 (4.4 to 5.1)** | 4,048 (3,808 to 4,312) | 0.0 |
| monoio | 201,354 (199,421 to 229,289) | 312 (269 to 318) | **406 (384 to 448)** | 862 (503 to 1,159) | 4.9 (4.3 to 5.0) | **3,160 (3,136 to 3,196)** | 0.0 |
| tokio | 126,828 (123,642 to 134,743) | 511 (476 to 523) | 662 (653 to 698) | 879 (731 to 1,577) | 7.9 (7.4 to 8.1) | 3,808 (3,692 to 3,808) | 0.0 |

## cores: 2 cores

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | **491,786 (441,684 to 519,229)** | **256 (242 to 286)** | **400 (386 to 454)** | **825 (604 to 1,006)** | **4.0 (3.8 to 4.5)** | 5,144 (5,096 to 5,152) | 0.0 |
| giong-branch | 488,209 (472,196 to 548,425) | 258 (230 to 284) | 470 (409 to 511) | 1,034 (727 to 1,225) | 4.1 (3.6 to 4.2) | 5,432 (5,396 to 5,684) | 0.0 |
| monoio | 470,610 (450,998 to 557,341) | 271 (216 to 273) | 421 (390 to 509) | 838 (735 to 1,014) | 4.2 (3.6 to 4.4) | **4,164 (4,128 to 4,180)** | 0.0 |
| tokio | 399,714 (374,990 to 419,185) | 314 (294 to 333) | 608 (588 to 682) | 1,042 (948 to 1,331) | 4.9 (4.7 to 5.2) | 4,640 (4,612 to 4,664) | 0.0 |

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
