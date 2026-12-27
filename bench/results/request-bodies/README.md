# Large request bodies, and the client

What an ordinary web API does besides small requests: it takes uploads, over HTTP/1.1 and HTTP/2,
and calls other services with giong-http's client. `main` is giong at eba39f69 (1.6.39), `after` the change
these results came with. axum 0.8 (hyper) and, for the client, reqwest stand beside them.

One CPU for the program that is measured, the other three for the load. Requests per second, medians
of 5 rounds of 1 s in rotating order. The loopback of a cloud machine is noisy: the rounds of a row
lie 8% apart in the middle case and 57% in the worst, so do not read anything into a difference of
less than about 10%.

## A server that takes bodies, HTTP/1.1

`whole` is a handler with a `Bytes` argument, `stream` one that reads the body piece by piece.

| Driver | | Body | main | after | axum |
|---|---|---|---:|---:|---:|
| io_uring | http, whole | 64 KiB | 56,462 | 55,113 | 58,115 |
| | | 200 KB | 19,575 | **46,464** | 30,691 |
| | | 900 KB | 4,391 | **13,913** | 5,821 |
| | | 5 MB | 514 | **1,811** | 998 |
| | http, stream | 64 KiB | 50,657 | 54,931 | 56,818 |
| | | 200 KB | 19,319 | 24,676 | **29,749** |
| | | 900 KB | 4,758 | 9,410 | 9,941 |
| | | 5 MB | 887 | 2,037 | 1,949 |
| | https, whole | 64 KiB | 35,833 | 36,594 | 29,278 |
| | | 200 KB | 13,515 | 15,457 | 12,738 |
| | | 900 KB | 2,878 | 3,011 | 2,678 |
| | | 5 MB | 299 | 363 | 333 |
| | https, stream | 64 KiB | 29,608 | 33,110 | 31,116 |
| | | 200 KB | 10,685 | 13,467 | 12,568 |
| | | 900 KB | 2,766 | 2,926 | 3,143 |
| | | 5 MB | 415 | 422 | 459 |
| | http, small GET | | 253,459 | 256,152 | 112,390 |
| | https, small GET | | 210,420 | 210,766 | 99,095 |
| epoll | http, whole | 64 KiB | 71,558 | 73,313 | 60,188 |
| | | 200 KB | 36,948 | 37,036 | 28,592 |
| | | 900 KB | 9,983 | 10,061 | 5,345 |
| | | 5 MB | 1,110 | **1,855** | 934 |
| | http, stream | 64 KiB | 58,962 | 57,999 | 57,848 |
| | | 200 KB | 19,477 | 30,965 | 28,312 |
| | | 900 KB | 3,756 | 8,266 | **9,932** |
| | | 5 MB | 698 | 1,682 | **1,913** |
| | https, whole | 64 KiB | 27,917 | 33,942 | 30,769 |
| | | 200 KB | 12,588 | 13,263 | 12,262 |
| | | 900 KB | 2,963 | 3,173 | 2,626 |
| | | 5 MB | 235 | 418 | 333 |
| | https, stream | 64 KiB | 28,726 | 29,105 | 30,374 |
| | | 200 KB | 10,136 | 13,321 | 13,808 |
| | | 900 KB | 2,454 | 2,937 | 3,314 |
| | | 5 MB | 444 | 458 | 489 |
| | http, small GET | | 165,635 | 165,435 | 117,752 |
| | https, small GET | | 141,729 | 142,331 | 107,990 |

What cost the time, the largest first:

- **Page faults.** The buffer for a body of some hundred KB came from the system for each request and
  went back after it. Now such buffers are kept while uploads go on.
- **A copy.** A piece went from the receive buffer to a buffer of the connection and from there to
  the body. Large bodies are now received where the handler gets them, over TLS decrypted there.
- **A turn of the event loop per receive.** On io_uring, a socket that just gave 32 KiB or more is
  asked again at once.
- **A task switch per piece** of a streamed body. The connection now goes on while there is more.

**Still behind:** streamed bodies over plain HTTP are up to 17% behind axum (200 KB on io_uring,
900 KB on epoll), over TLS up to 11% (900 KB).

## HTTP/2

io_uring, TLS, requests per second over 8 (64 KiB) or 4 (900 KB) connections of 4 streams:

| | Body | main | after | axum |
|---|---|---:|---:|---:|
| whole | 64 KiB | 26,876 | 27,948 | 26,076 |
| | 900 KB | 1,867 | 2,400 | 2,345 |
| stream | 64 KiB | 32,250 | 32,015 | 31,051 |
| | 900 KB | 2,580 | 2,575 | 2,673 |

On a network with 50 ms of round trip, milliseconds from request to answer:

| | main | after | axum |
|---|---:|---:|---:|
| 20 KB | 51 | 51 | 51 |
| 100 KB | 102 | **51** | 51 |
| 900 KB | 256 | 104 | **53** |
| 16 MiB, streamed | 3,332 | **888** | 885 |
| 8 times 100 KB side by side, on a new connection | 165 | 165 | 216 |

A client may send as much as the server gave it a window for, and then waits a round trip. A stream
had about 5 KB to begin with; it has 256 KiB now, and a body that is alone on its connection up to
1 MiB. **Still behind:** a body between the two sizes takes one round trip more than with axum,
which gives every stream 1 MiB from the start. That is a choice: what a client can make the server
hold without ever finishing a request is up to 2.2 MiB per connection here (it was 1.7).

## The client

The same giong server for all; the client has one CPU and 16 requests at once.

| | | main | after | reqwest |
|---|---|---:|---:|---:|
| HTTP/1.1, http | GET 900 KB | 3,393 | 5,082 | **5,713** |
| | GET 16 MiB in pieces | 141 | 266 | 240 |
| | POST 900 KB | 4,232 | 6,598 | 6,070 |
| HTTP/1.1, https | GET 900 KB | 2,655 | 2,814 | **3,148** |
| | GET 16 MiB in pieces | 120 | 126 | 129 |
| | POST 900 KB | 2,730 | 3,210 | **3,505** |
| HTTP/2, https | GET 900 KB | 1,566 | 1,746 | 1,705 |
| | GET 16 MiB in pieces | 124 | 168 | 171 |
| | POST 900 KB | 2,297 | 2,683 | 2,680 |

A body to send is lent to the socket and not copied, and a large answer is received where the caller
gets it. **Still behind:** GET of 900 KB by 11%, and POST over TLS by 8%. What is left of the GET is
the allocator: the answer is the caller's, and when it is dropped glibc returns the memory to the
system.

## Method

`giong/` and `axum/` are the servers and the clients, `bodies.py` says how each case runs, and
`raw/linux.csv` holds every round. The delay is `delay.py`, a proxy that passes every byte on 25 ms
later in each direction; what it cannot show is loss and the slow start of a real network. Load:
wrk 4.1.0, h2load 1.59.0, curl. Machine: a cloud machine with 4 CPUs (Intel Xeon, 2.30 GHz), Linux
6.18.44, rustc 1.100.1.

    git worktree add /tmp/base eba39f69
    cp -r bench/results/request-bodies/giong /tmp/base/bench/results/request-bodies/
    # cargo build --release in both copies of giong/ and in axum/, then for each part:
    python3 bodies.py server-io_uring raw/linux.csv <base dir> <new dir> <axum dir>
