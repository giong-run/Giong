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
| cores | 1 core | rps | 246,608.0 | monoio 209,749.8 | 1.18 | ahead |
| cores | 1 core | cpu_us_per_req | 4.0 | monoio 4.8 | 0.84 | ahead |
| cores | 2 cores | rps | 430,446.7 | monoio 440,828.8 | 0.98 | level |
| cores | 2 cores | cpu_us_per_req | 4.6 | monoio 4.5 | 1.02 | level |

Higher is better for req/s and MB/s, lower for latency and memory.

## cores: 1 core

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | **246,608 (207,323 to 261,266)** | **256 (236 to 290)** | **394 (345 to 555)** | 821 (571 to 1,593) | **4.0 (3.8 to 4.8)** | 4,168 (3,888 to 4,452) | 0.0 |
| giong-1.6.19 | 201,456 (151,246 to 229,526) | 296 (265 to 423) | 458 (402 to 608) | 743 (702 to 1,348) | 4.9 (4.3 to 6.6) | 4,064 (4,032 to 4,328) | 0.0 |
| monoio | 209,750 (162,058 to 267,050) | 300 (237 to 394) | 409 (366 to 462) | **612 (555 to 707)** | 4.8 (3.7 to 6.2) | **3,216 (3,200 to 3,224)** | 0.0 |
| tokio | 117,274 (116,726 to 136,551) | 551 (472 to 551) | 694 (629 to 702) | 874 (793 to 1,610) | 8.5 (7.3 to 8.6) | 3,816 (3,772 to 3,892) | 0.0 |

## cores: 2 cores

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| giong | 430,447 (419,734 to 556,665) | 288 (225 to 306) | 476 (392 to 563) | 723 (702 to 924) | 4.6 (3.6 to 4.7) | 5,524 (5,508 to 5,796) | 0.0 |
| giong-1.6.19 | 427,987 (394,049 to 574,094) | 296 (221 to 320) | **423 (372 to 482)** | **690 (645 to 805)** | 4.6 (3.5 to 5.0) | 5,260 (5,136 to 5,472) | 0.0 |
| monoio | **440,829 (397,880 to 510,112)** | **284 (231 to 320)** | 445 (437 to 513) | 743 (727 to 1,102) | **4.5 (3.9 to 5.0)** | **4,164 (4,148 to 4,208)** | 0.0 |
| tokio | 382,269 (332,168 to 431,512) | 329 (290 to 376) | 616 (547 to 674) | 1,030 (743 to 1,167) | 5.1 (4.5 to 5.9) | 4,680 (4,636 to 4,776) | 0.0 |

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
