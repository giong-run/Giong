# Windows against Tokio

`bench/windows.sh 5` on GitHub's `windows-2022` and `windows-2025` runners (virtual machines
with four CPUs), 24 December 2026. One file per system and number of server CPUs; one line per
run, five runs of each. The load generator has the last two CPUs, the server the first one or
two. `giong-base` and `giong-http-base` are 1.6.36, built and run in turns with this branch on
the same machine; `cycles` are the server's CPU cycles per operation, which move less on a shared
machine than operations per second do. All four machines had an AMD EPYC 9V74.

`spin-*.csv`: one connection again, on other runners, with `Builder::spin_when_busy` at 20 us
(`VARIANTS=GIONG_SPIN_WHEN_BUSY_US:20`).
