# Idle HTTP/2 connections over TLS give their record keys back

Change: the connection loop of `giong-http/src/h2/server.rs` (`changelog.d/perf-h2-tls-rest.md`),
on top of giong-tls' own TLS 1.3 records (`bench/results/tls-records/`).

An HTTP/1.1 connection of `serve_tls` already gave its expanded AEAD keys back once idle for
`Server::park_idle_after` (1 s by default). An HTTP/2 connection now does too: once no stream
has been open for `park_idle_after`, the loop calls `Transport::idle` once per idle spell, and
the keys are built again with the next record either way. Plain TCP connections arm no such
deadline.

## bench/instr

`scripts/instr.py measure --rounds 3 --cases idle-h2-tls,h2,https`, 4-vCPU cloud VM (Intel
Xeon @ 2.10GHz, Linux 6.18, rustc 1.97.0, valgrind 3.22.0). `idle-h2-tls` now counts 1.5 s
after the last connection opened, like `idle-https`; before this change it counts the same at
1.5 s as at 200 ms (`../tls-records/instr-idle-1500ms-records.csv`). Raw rounds:
`instr-change.csv`.

| `idle-h2-tls` (io_uring / epoll) | before (records) | change | |
|---|---:|---:|---:|
| heap bytes per connection | 5,058.4 / 5,019.2 | **3,970.4 / 3,931.2** | −21.5% / −21.7% |
| resident bytes per connection | 5,576.7 / 5,392.4 | 5,070.8 / 4,859.9 | −9.1% / −9.9% |
| allocations per connection | 143.1 / 142.0 | 143.8 / 142.8 | +0.7 |

`h2` and `https` instructions are unchanged (25,649 and 24,537 on epoll). The heap row is from
a later round (`instr-fix.csv`), after the loop stopped keeping the rest deadline across its
await: the first version (`instr-change.csv`, 4,002.4 / 3,963.2) made every HTTP/2
connection's future 32 bytes larger, plain ones included (`idle-h2` +1.4% on CI); now
`idle-h2` is unchanged (2,334.3 / 2,294.5).

## A real server: 8,000 idle HTTP/2 connections over TLS

`PROTOCOL=h2 bench/tls-idle.sh 3 8000`, one worker, three binaries in interleaved rounds: main
84bfa7d (rustls' records), giong-tls' own records (#675) and this change. Raw:
`tls-idle-h2-raw.csv`, `tls-idle-h2-summary.txt`.

| | anonymous KiB per connection | resident KiB per connection | resident MiB afterwards |
|---|---:|---:|---:|
| main 84bfa7d | 6.38 | 6.42 | 54.3 |
| own records | 5.21 | 5.25 | 45.2 |
| own records, keys back when idle | **4.29** | **4.30** | **38.1** (−30% against main) |
