# A quiet event stream keeps no buffers: 1,359 bytes instead of 9,991

A Server-Sent Events stream says something now and then and is silent in between. While its
producer was silent, a connection of `giong-http` kept its read buffer, its write buffer and the
heap block of the future that wrote its body. Now it keeps none of them: the body is written from
the connection's own future, and the buffers go back when the producer has nothing.

## Memory per open stream

Resident memory of the server per stream, 10 seconds after the last one opened; bytes, medians of
3 rounds in rotating order (`memory.csv`; no case moved by more than 2.4% between rounds):

| Driver | Protocol | Streams | main | after | |
|---|---|---:|---:|---:|---:|
| io_uring | HTTP/1.1 | 10,000 | 9,991 | **1,359** | -86% |
| | HTTP/1.1 over TLS | 1,500 | 12,810 | 4,110 | -68% |
| | HTTP/2 | 1,500 | 7,657 | 3,711 | -52% |
| | HTTP/2 over TLS | 1,500 | 10,199 | 6,261 | -39% |
| epoll | HTTP/1.1 | 10,000 | 9,920 | **1,265** | -87% |
| | HTTP/1.1 over TLS | 1,500 | 12,629 | 3,741 | -70% |
| | HTTP/2 | 1,500 | 7,520 | 3,438 | -54% |
| | HTTP/2 over TLS | 1,500 | 9,983 | 6,078 | -39% |

Each stream is a connection of its own, over HTTP/2 too. The 1,500 carry a larger share of what
the server allocates once than the 10,000 do, so the rows with different counts are not to be
compared with each other. The kernel's memory for the sockets is not counted; the change does not
touch it. After the silence one event was sent to all, and every client heard it.

## Cost

Instructions per request or event (`scripts/instr.py`, `instr.csv`), main against this change
alone (6bba8317):

- a response of four small pieces takes 2.2% fewer on io_uring and 0.3% fewer on epoll;
- an event on an open stream, HTTP/1.1 and HTTP/2 requests, HTTPS and `giong-web` are within 0.13%
  of main.

## Method

`measure.py` says how each case runs, `server.rs` is the server. "main" is 5ccee7cc, "after" the
branch of this change with the fixes it came with (455a0aa0). The machine (`conditions.txt`) ran a test suite next to the
memory runs, which resident memory does not feel; the instructions are counted, not timed.
