# giong-gateway endurance, 2026-12-18T20:52Z

4 CPUs, kernel 6.18.44-fc-v2836, giong 422f6131. One gateway worker in front of the mock engine, 400 streamed answers a second of 16 events, every prompt its own (200 words), for 60 minutes after 60 s of warm-up.

| minutes | answers | errors | ttft p99 | memory: median | largest | CPU s/min |
|---|---|---|---|---|---|---|
| 1-10 | 240340 | 0 | 0.5 ms | 9.86 MiB | 10.13 MiB | 6.7 |
| 11-20 | 240709 | 0 | 0.5 ms | 10.17 MiB | 10.17 MiB | 6.8 |
| 21-30 | 239200 | 0 | 0.5 ms | 10.17 MiB | 10.17 MiB | 6.6 |
| 31-40 | 239538 | 0 | 0.5 ms | 10.17 MiB | 10.17 MiB | 6.7 |
| 41-50 | 239278 | 0 | 0.6 ms | 10.17 MiB | 10.17 MiB | 6.8 |
| 51-60 | 240791 | 0 | 0.6 ms | 10.21 MiB | 10.21 MiB | 6.8 |

Answers in all: 1439856; errors: 0; short answers: 0. Memory after the first minute 9.57 MiB, after the last 10.21 MiB, largest 10.21 MiB.

Memory rose in steps and stood still between them: 12 kB at minutes 2 and 5, 548 kB at minute 6, 44 kB at minute 12, 36 kB at minute 52 (raw.txt). From minute 12 to the end that is 36 kB over 1.15 million answers.

Read by hand from `/proc/<gateway>/status` during this run (the script writes this split to memory.txt every minute from now on): at about minute 42 anonymous memory 5,568 kB and file-backed 4,848 kB; at minute 60, 5,604 kB and 4,848 kB. So the last step was heap; which of the two the earlier steps were was not recorded.
