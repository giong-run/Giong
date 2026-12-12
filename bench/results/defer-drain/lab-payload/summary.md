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
| payload | answer 1 KB | payload_mb_s | 120.2 | monoio 125.6 | 0.96 | behind |
| payload | answer 16 KB | payload_mb_s | 1,531.3 | monoio 1,816.6 | 0.84 | behind |
| payload | answer 64 KB | payload_mb_s | 3,441.9 | giong-branch 3,350.4 | 1.03 | level |
| payload | answer 1024 KB | payload_mb_s | 2,652.9 | giong-branch 2,567.8 | 1.03 | ahead |
| payload | upload 1 KB | payload_mb_s | 118.4 | giong-branch 140.6 | 0.84 | behind |
| payload | upload 64 KB | payload_mb_s | 3,774.7 | giong-branch 4,451.7 | 0.85 | behind |
| payload | upload 1024 KB | payload_mb_s | 7,611.1 | giong-branch 7,151.3 | 1.06 | ahead |

Higher is better for req/s and MB/s, lower for latency and memory.

## payload: answer 1 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | 117,364 (113,926 to 143,062) | 133 (107 to 136) | 205 (196 to 214) | 323 (306 to 472) | 8.5 (7.0 to 8.7) | 120 (117 to 146) | 3,384 (3,316 to 3,404) | 0.0 |
| giong-branch | 118,772 (118,347 to 139,327) | 133 (112 to 134) | 181 (175 to 187) | 244 (234 to 258) | 8.4 (7.2 to 8.4) | 122 (121 to 143) | 3,340 (3,328 to 3,392) | 0.0 |
| monoio | **122,626 (121,350 to 123,384)** | **129 (126 to 130)** | **175 (174 to 177)** | **212 (205 to 216)** | **8.1 (8.1 to 8.2)** | **126 (124 to 126)** | **2,576 (2,552 to 2,604)** | 0.0 |

## payload: answer 16 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | 93,464 (88,354 to 116,582) | 165 (133 to 176) | 314 (262 to 347) | 390 (359 to 409) | 10.7 (8.5 to 11.3) | 1,531 (1,448 to 1,910) | 3,728 (3,728 to 3,800) | 0.0 |
| giong-branch | 102,211 (101,577 to 126,745) | 152 (123 to 154) | 278 (223 to 278) | 386 (286 to 392) | 9.7 (7.9 to 9.8) | 1,675 (1,664 to 2,077) | 3,792 (3,728 to 3,804) | 0.0 |
| monoio | **110,874 (107,695 to 121,521)** | **143 (129 to 147)** | **191 (185 to 199)** | **265 (235 to 310)** | **9.0 (8.2 to 9.3)** | **1,817 (1,764 to 1,991)** | **2,952 (2,944 to 2,976)** | 0.0 |

## payload: answer 64 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | **52,519 (35,624 to 54,240)** | **284 (271 to 417)** | 604 (596 to 874) | 969 (690 to 1,018) | **18.8 (18.1 to 27.6)** | **3,442 (2,335 to 3,555)** | 5,264 (5,248 to 5,312) | 0.0 |
| giong-branch | 51,124 (48,330 to 52,967) | 286 (286 to 298) | 670 (596 to 739) | 1,006 (674 to 1,307) | 19.3 (18.7 to 20.3) | 3,350 (3,167 to 3,471) | 5,292 (5,268 to 5,296) | 0.0 |
| monoio | 49,348 (36,193 to 50,025) | 316 (306 to 443) | **437 (419 to 534)** | **834 (760 to 956)** | 20.1 (19.9 to 27.4) | 3,234 (2,372 to 3,278) | **4,508 (4,500 to 4,508)** | 0.0 |

## payload: answer 1024 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | **2,530 (2,338 to 2,586)** | **6,078 (5,947 to 6,668)** | 12,419 (12,157 to 13,468) | 13,664 (13,140 to 14,647) | **347 (338 to 383)** | **2,653 (2,451 to 2,712)** | 36,212 (36,196 to 36,232) | 0.0 |
| giong-branch | 2,449 (2,330 to 2,513) | 6,341 (6,210 to 6,734) | 12,616 (12,222 to 13,074) | 14,058 (13,468 to 14,254) | 360 (351 to 383) | 2,568 (2,444 to 2,635) | 36,168 (36,124 to 36,200) | 0.0 |
| monoio | 2,273 (2,245 to 2,522) | 7,029 (6,341 to 7,094) | **8,077 (7,619 to 8,241)** | **9,994 (8,880 to 10,125)** | 412 (360 to 412) | 2,384 (2,354 to 2,645) | **35,340 (35,336 to 35,368)** | 0.0 |

## payload: upload 1 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | 115,606 (111,924 to 128,385) | 136 (122 to 138) | 243 (200 to 263) | 364 (296 to 370) | 8.6 (7.8 to 8.9) | 118 (115 to 132) | 3,420 (3,348 to 3,420) | 0.0 |
| giong-branch | **137,311 (137,085 to 158,125)** | **111 (98 to 111)** | 172 (164 to 172) | 243 (228 to 474) | **7.3 (6.3 to 7.3)** | **141 (140 to 162)** | 3,408 (3,384 to 3,416) | 0.0 |
| monoio | 128,486 (126,474 to 148,911) | 123 (106 to 125) | **162 (150 to 166)** | **220 (188 to 256)** | 7.8 (6.7 to 7.9) | 132 (130 to 152) | **2,596 (2,556 to 2,616)** | 0.0 |

## payload: upload 64 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | 57,597 (45,980 to 75,913) | 269 (204 to 341) | 406 (302 to 433) | **507 (492 to 596)** | 17.3 (13.1 to 21.7) | 3,775 (3,013 to 4,975) | 6,072 (6,068 to 6,176) | 0.0 |
| giong-branch | **67,927 (47,714 to 78,546)** | **229 (201 to 327)** | **351 (260 to 427)** | 509 (429 to 608) | **14.6 (12.7 to 20.9)** | **4,452 (3,127 to 5,148)** | 6,128 (6,124 to 6,220) | 0.0 |
| monoio | 51,070 (36,069 to 53,039) | 304 (298 to 437) | 468 (376 to 588) | 805 (433 to 874) | 19.5 (18.9 to 27.6) | 3,347 (2,364 to 3,476) | **4,344 (4,340 to 4,348)** | 0.0 |

## payload: upload 1024 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | **7,258 (6,654 to 9,522)** | **2,269 (1,675 to 2,368)** | **3,236 (2,384 to 3,449)** | **4,440 (3,367 to 5,259)** | **136 (104 to 148)** | **7,611 (6,977 to 9,984)** | 26,152 (26,132 to 26,180) | 0.0 |
| giong-branch | 6,820 (6,751 to 8,999) | 2,318 (1,741 to 2,335) | 3,776 (2,662 to 3,809) | 6,078 (5,915 to 7,356) | 144 (110 to 146) | 7,151 (7,079 to 9,436) | 26,176 (26,140 to 26,192) | 0.0 |
| monoio | 2,281 (2,270 to 2,494) | 7,029 (6,341 to 7,062) | 7,520 (7,520 to 7,848) | 8,684 (8,241 to 9,339) | 437 (399 to 439) | 2,392 (2,380 to 2,616) | **19,624 (19,584 to 19,716)** | 0.0 |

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
