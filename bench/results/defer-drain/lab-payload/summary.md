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
| payload | answer 1 KB | payload_mb_s | 150.1 | monoio 154.5 | 0.97 | level |
| payload | answer 16 KB | payload_mb_s | 1,777.4 | monoio 1,935.5 | 0.92 | behind |
| payload | answer 64 KB | payload_mb_s | 2,853.2 | monoio 2,919.5 | 0.98 | level |
| payload | answer 1024 KB | payload_mb_s | 2,590.0 | monoio 2,604.5 | 0.99 | level |
| payload | upload 1 KB | payload_mb_s | 151.3 | giong-branch 151.8 | 1.00 | level |
| payload | upload 64 KB | payload_mb_s | 3,718.3 | giong-branch 3,874.6 | 0.96 | behind |
| payload | upload 1024 KB | payload_mb_s | 8,839.0 | giong-branch 8,363.1 | 1.06 | ahead |

Higher is better for req/s and MB/s, lower for latency and memory.

## payload: answer 1 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | 146,564 (134,002 to 150,328) | **103 (103 to 114)** | 199 (199 to 202) | **273 (256 to 290)** | 6.8 (6.6 to 7.5) | 150 (137 to 154) | 3,356 (3,344 to 3,356) | 0.0 |
| giong-branch | 136,808 (135,404 to 148,611) | 111 (103 to 111) | 201 (181 to 210) | 284 (259 to 308) | 7.3 (6.7 to 7.3) | 140 (139 to 152) | 3,352 (3,332 to 3,384) | 0.0 |
| monoio | **150,910 (144,184 to 155,773)** | 103 (100 to 108) | **163 (156 to 174)** | 329 (212 to 376) | **6.6 (6.4 to 6.9)** | **154 (148 to 160)** | **2,604 (2,596 to 2,612)** | 0.0 |

## payload: answer 16 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | 108,485 (107,728 to 108,774) | 141 (136 to 143) | 306 (292 to 316) | **437 (384 to 682)** | 9.1 (9.1 to 9.3) | 1,777 (1,765 to 1,782) | 3,776 (3,772 to 3,788) | 0.0 |
| giong-branch | 105,450 (99,466 to 106,615) | 144 (139 to 152) | 298 (286 to 329) | 517 (406 to 645) | 9.5 (9.3 to 10.0) | 1,728 (1,630 to 1,747) | 3,776 (3,772 to 3,796) | 0.0 |
| monoio | **118,131 (112,217 to 120,144)** | **132 (132 to 137)** | **207 (184 to 244)** | 466 (267 to 468) | **8.4 (8.3 to 8.9)** | **1,936 (1,839 to 1,968)** | **2,968 (2,932 to 2,972)** | 0.0 |

## payload: answer 64 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | 43,536 (42,963 to 48,198) | 341 (304 to 345) | 723 (707 to 735) | 903 (805 to 1,315) | 22.7 (20.4 to 22.9) | 2,853 (2,816 to 3,159) | 5,328 (5,272 to 5,328) | 0.0 |
| giong-branch | 43,250 (42,552 to 46,307) | **339 (318 to 349)** | 727 (715 to 739) | 1,018 (834 to 1,151) | 22.7 (21.3 to 23.2) | 2,834 (2,789 to 3,035) | 5,288 (5,284 to 5,308) | 0.0 |
| monoio | **44,549 (44,040 to 45,238)** | 351 (351 to 357) | **462 (437 to 478)** | **735 (600 to 817)** | **22.3 (21.9 to 22.5)** | **2,920 (2,886 to 2,965)** | **4,544 (4,524 to 4,580)** | 0.0 |

## payload: answer 1024 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | 2,470 (2,350 to 2,472) | **6,275 (6,275 to 6,570)** | 12,878 (12,747 to 13,795) | 14,058 (13,926 to 19,726) | **359 (354 to 375)** | 2,590 (2,464 to 2,592) | 36,164 (36,152 to 36,216) | 0.0 |
| giong-branch | 2,343 (2,276 to 2,400) | 6,668 (6,603 to 6,963) | 12,878 (12,222 to 13,140) | 14,909 (13,861 to 15,106) | 376 (368 to 389) | 2,457 (2,387 to 2,516) | 36,176 (36,160 to 36,220) | 0.0 |
| monoio | **2,484 (2,351 to 2,525)** | 6,373 (6,308 to 6,832) | **7,782 (7,356 to 8,618)** | **8,487 (8,421 to 9,470)** | 367 (365 to 392) | **2,604 (2,465 to 2,647)** | **35,340 (35,332 to 35,344)** | 0.0 |

## payload: upload 1 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | 147,787 (144,267 to 151,787) | 101 (100 to 104) | 201 (195 to 201) | 323 (288 to 384) | 6.7 (6.5 to 6.9) | 151 (148 to 155) | 3,408 (3,372 to 3,440) | 0.0 |
| giong-branch | **148,262 (144,504 to 154,409)** | **100 (100 to 108)** | 172 (172 to 194) | **273 (240 to 374)** | **6.7 (6.4 to 6.9)** | **152 (148 to 158)** | 3,376 (3,364 to 3,396) | 0.0 |
| monoio | 146,633 (142,198 to 150,041) | 105 (104 to 110) | **159 (156 to 170)** | 304 (205 to 464) | 6.8 (6.7 to 7.0) | 150 (146 to 154) | **2,584 (2,584 to 2,604)** | 0.0 |

## payload: upload 64 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | 56,736 (56,166 to 59,228) | 269 (263 to 276) | **382 (353 to 476)** | **584 (423 to 879)** | 17.6 (16.9 to 17.7) | 3,718 (3,681 to 3,882) | 6,120 (6,076 to 6,240) | 0.0 |
| giong-branch | **59,122 (56,354 to 61,536)** | **267 (256 to 278)** | 396 (364 to 400) | 666 (620 to 965) | **16.8 (16.2 to 17.6)** | **3,875 (3,693 to 4,033)** | 6,116 (6,084 to 6,200) | 0.0 |
| monoio | 42,304 (41,407 to 43,355) | 370 (362 to 378) | 539 (515 to 584) | 956 (809 to 1,046) | 23.5 (22.9 to 24.1) | 2,772 (2,714 to 2,841) | **4,308 (4,212 to 4,392)** | 0.0 |

## payload: upload 1024 KB

| runtime | req/s | p50 us | p99 us | p99.9 us | CPU us/req | payload MB/s | peak KiB | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| giong | **8,430 (8,221 to 9,255)** | **1,888 (1,675 to 1,913)** | 3,006 (2,630 to 3,154) | 5,685 (3,990 to 5,849) | **117 (107 to 121)** | **8,839 (8,621 to 9,704)** | 26,128 (25,140 to 26,168) | 0.0 |
| giong-branch | 7,976 (7,896 to 8,196) | 1,962 (1,921 to 1,995) | **2,859 (2,810 to 3,318)** | **5,554 (4,669 to 6,177)** | 124 (121 to 126) | 8,363 (8,280 to 8,594) | 25,120 (23,096 to 26,180) | 0.0 |
| monoio | 2,484 (2,396 to 2,544) | 6,504 (6,210 to 6,668) | 7,914 (7,160 to 8,946) | 9,601 (7,651 to 20,251) | 401 (390 to 415) | 2,605 (2,513 to 2,668) | **19,468 (19,372 to 19,636)** | 0.0 |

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
