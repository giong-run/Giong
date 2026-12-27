# Large and streamed downloads

December 2026, `main` at c18dee9 ("base") against this change ("new"). The question was whether a
giong server is slow at sending large answers. It was, in two cases; both came from a small write
too many.

## The causes

**HTTP/2 over TLS.** The connection writes about 64 KiB at a time: four DATA frames, which with
their heads are 65,572 bytes. giong-tls encrypted and sent 65,536 of them, and then the last 36 in a
record and a send of their own. The send alone cost some. On io_uring it cost much more: a small send
made while other tasks are runnable waits in the submission queue for the end of the worker's turn,
and a large one does not overtake what waits there, so after the first connection's 36 bytes every
large send of the turn waited too, and was copied by the kernel once it had left the cache (the loss
that `bench/results/large-sends` removed). `strace` with 16 connections shows one `sendto` of 65,624
bytes and one `io_uring_enter` with 16 operations a turn. Now a rest of at most 16 KiB goes out with
what comes before it.

**Streamed bodies (`Body::channel`).** The connection wrote each piece as soon as it had taken it,
and the producer, woken by the taking, had the next one ready a moment later: a write and a turn of
the worker for each piece, however small. Now the connection lets the producer run before it writes,
up to 16 times or 64 KiB, for as long as the producer has a piece ready each time. Once it has none,
the write goes out, and the connection does not wait again until a piece comes during a write. HTTP/1.1 and
HTTP/2 do the same.

## Linux

One server CPU, load from `h2load` on the other three; 4-vCPU cloud VM (Xeon, 2.10 GHz), Linux
6.18.44, rustc 1.100.1, io_uring. Answers of 16 MiB (`owned`: 1 MiB). Medians in MB/s of 5 rounds of
1 s, with the order of the servers rotated. `axum` is axum 0.8 on Tokio with rustls (`axum/`). All
rounds, with the server's CPU time per MB: `raw/linux.csv`; `download.py` runs them.

| Protocol | Body | Connections | base | new | axum |
|---|---|---|---|---|---|
| HTTP/2, TLS | static memory | 1 | 2,655 | 3,101 | 2,317 |
| | | 16 | 1,928 | 3,022 | 2,411 |
| | built for the request, 1 MiB | 1 | 2,400 | 2,629 | 2,008 |
| | | 16 | 1,710 | 2,977 | 2,269 |
| | file | 1 | 2,302 | 2,615 | 1,629 |
| | | 16 | 1,634 | 2,533 | 1,537 |
| | streamed, 4 KiB pieces | 1 | 695 | 1,600 | 765 |
| | | 16 | 628 | 1,747 | 841 |
| | streamed, 16 KiB pieces | 1 | 1,830 | 2,131 | 2,032 |
| | | 16 | 1,635 | 2,139 | 2,096 |
| HTTP/1.1 | streamed, 4 KiB pieces | 1 | 673 | 2,367 | 2,930 |
| | | 16 | 717 | 2,752 | 2,837 |
| | streamed, 16 KiB pieces | 1 | 2,027 | 2,697 | 3,474 |
| | | 16 | 2,001 | 2,979 | 3,118 |
| HTTP/1.1, TLS | streamed, 4 KiB pieces | 1 | 743 | 1,789 | 2,012 |
| | | 16 | 726 | 1,866 | 2,043 |
| | streamed, 16 KiB pieces | 1 | 1,978 | 2,171 | 2,605 |
| | | 16 | 1,760 | 2,067 | 2,564 |

On the epoll driver HTTP/2 over TLS from static memory goes from 2,608 to 3,038 (1 connection) and
from 2,518 to 2,966 (16); streamed 4 KiB pieces over 16 connections from 729 to 2,648 (HTTP/1.1) and
from 553 to 1,702 (HTTP/2, TLS). Files and bodies in memory over HTTP/1.1 do not take the changed
paths; their rows, 3 rounds each, are in the raw data.

## macOS

Apple M4, macOS 15.6.1, one worker, `curl` 8.7.1 on the same machine, 5 rounds, rotated, medians in
MB/s, 8 clients at once. Over TLS one `curl` alone is the limit (about 580 MB/s), so those rows say
nothing about the server.

| Protocol | Body | base | new | axum |
|---|---|---|---|---|
| HTTP/1.1 | static memory | 11,638 | 11,636 | 12,706 |
| | file | 13,978 | 14,187 | 6,928 |
| | streamed, 4 KiB pieces | 1,991 | 4,714 | 7,655 |
| | streamed, 16 KiB pieces | 4,018 | 5,298 | 10,714 |
| HTTP/1.1, TLS | static memory | 1,623 | 1,620 | 1,617 |
| | file | 1,619 | 1,619 | 1,515 |
| | streamed, 4 KiB pieces | 918 | 1,369 | 1,445 |
| | streamed, 16 KiB pieces | 1,280 | 1,417 | 1,523 |
| HTTP/2, TLS | static memory | 1,514 | 1,560 | 1,371 |
| | file | 1,300 | 1,475 | 1,325 |
| | streamed, 4 KiB pieces | 814 | 1,229 | 961 |
| | streamed, 16 KiB pieces | 1,287 | 1,368 | 1,320 |

## What is left

- Streamed bodies over HTTP/1.1 are still behind axum: by 3 to 22% on this Linux machine, by 38 to
  51% on the Mac with 8 clients and no TLS. Two things differ. giong copies small pieces into one buffer, and axum
  hands them to the kernel (`writev`) from where they are. And the producer here is a task of its own
  behind a channel, axum's a stream that the connection polls. Which of them weighs more was not
  measured.
- All of this is loopback, without the delay or the losses of a network. HTTP/3 was not measured.
