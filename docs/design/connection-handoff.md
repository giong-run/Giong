# Handing live connections to a new process on deploy

Status: behind the `unstable-handoff` features (off by default, Linux only, none of it
compiled when off). Public API approved on 2026-12-03: `Server::handoff_path`,
`Server::handoff_allow_exe`, `giong_http::handoff_stats`, codes `GIONG-E0055` to
`GIONG-E0058`.

## The gap

Most servers that restart without refusing connections pass only their *listening* sockets
to the new process: nginx and HAProxy reloads, Envoy's hot restart, Cloudflare's ecdysis
(Rust, February 2026), systemd socket activation. Established keep-alive connections stay
with the old process until it exits, and their clients then connect again: a TCP handshake, a
TLS handshake, a cold start in the new process, all at once for every client. With
post-quantum key exchange each TLS handshake costs more (measured in giong: +20.5%
instructions per handshake, ClientHello 228 to 1,450 bytes), so a deploy of a service with
100k keep-alive clients causes a 100k-handshake storm.

One that does more is MOSN, a proxy written in Go: its
[smooth upgrade](https://mosn.github.io/en/docs/concept/smooth-upgrade), described in January
2020, passes established connections too, with their TLS keys, sequence numbers and buffered
data, also while requests are in progress on them. It was made for multiplexed protocols such
as Dubbo and SOFARPC, which have no frame that asks a client to connect again. What follows
moves idle HTTP/1.1 connections, and does it in a library.

A server whose TLS state lives inside OpenSSL or BoringSSL objects cannot write it out. giong
owns the TLS 1.3 record layer after rustls' handshake (`giong-tls/src/records.rs`), so a
connection's state is about a hundred bytes it can write out.

## How it works

1. **giong** `TcpStream::detach` (hidden): takes a connection out of the driver. On io_uring
   an idle stream keeps a multishot receive armed, which would take bytes meant for the new
   process into this one's buffer pool; it is cancelled, and what it completed before the
   cancellation took effect comes along with the descriptor, in order. On epoll the
   descriptor leaves the epoll set first (`EPOLL_CTL_DEL`), since the set keeps an open file
   registered for as long as any process holds it. Fails, giving the stream back unchanged,
   while a send is in flight or after the peer's end of stream.
2. **giong-tls** `TlsStream::detach` / `TlsStream::attach` (hidden): the record state of a
   TLS 1.3 connection whose keys are in the process: both directions' AEAD key, IV and
   sequence number, the suite's record limit, ALPN, the peer's certificates, whether the
   session was resumed, and the ciphertext received and not opened yet. Version 1 format,
   98 bytes for AES-128-GCM without ALPN. Only an idle connection moves: nothing waiting to
   be sent or read, no post-handshake message half received, not kTLS, not TLS 1.2.
3. **giong-http** `Server::handoff_path(path)`: a server binds `path` at start (beside
   it, then `rename` over it, so the path always leads to a live process) and takes up what
   older processes hand it there. At shutdown each accept loop connects to the path, checks
   the receiver, then sends its parked connections in batches of up to 128 descriptors
   (`SCM_RIGHTS`) with their state, and waits for each batch's acknowledgement. Connections
   busy with a request answer it without `Connection: close`, park at once and follow. The
   new process gives each connection a slot of its accept loop and serves it as a connection
   revived from parking: the next request is read from the bytes that came along, then from
   the socket.

The new process deals the connections it receives round its accept loops, one at a time.
The kernel gives a hand-over stream to whichever accept loop waits for one, often the same
for the streams of all the old workers; when the loop that read a stream also kept its
connections, all of them ended on one worker after a deploy or two and stayed there (64
connections, 4 workers: 64, 0, 0, 0), however many deploys followed. Now the loop that reads
a batch sends each other loop of the same path and kind its share, and acknowledges the
batch once all of them run. The old process and the wire format have no part in it, so it
works with an old process of any build, and with more or fewer workers than that had. Only
loops that serve when the batch arrives take part: stop the old process once every worker of
the new one serves. The share of a loop that has ended, is at `Server::max_connections`, or
whose worker is held up for a second, is dealt to the others.

The price is the message to each worker: 4,000 idle HTTP connections handed to 4 workers
(4 vCPU cloud VM, io_uring, median of 5 deploys) cost the new process 7.4 µs of CPU time each
instead of 6.3 to 6.4, and the old process ended as soon as before (106 ms after SIGTERM).

The listening socket itself is shared the usual way (systemd socket activation, or a
supervisor that passes it on), so no connection attempt is refused either.

## Who may receive

The state carries traffic keys. Before sending anything the old process checks the process
that bound the path, by the kernel's record of the connection (`SO_PEERCRED`, then a pidfd:
`SO_PEERPIDFD` on Linux 6.5+, `pidfd_open` before), so that a reused process id cannot pass:

- same effective user;
- not the old process itself (nothing else bound the path since);
- the same executable file as its own (`/proc/<pid>/exe`, device and inode), checked again
  through the pidfd after the read. A deploy that installs the new build at another path
  names it with `Server::handoff_allow_exe(path)`.

A refusal is `GIONG-E0055`; the old process then shuts down as without a hand-over. A path
with nothing behind it, or that leads back to the old process itself (no newer process
started), is a plain shutdown, not a failure.

The receiver checks the sender's user. Keep the path in a directory only the service's user
can write.

A process that passes these checks is the same binary under the same user: it could read
the old process's memory with `ptrace` unless `kernel.yama.ptrace_scope` forbids that, so
the hand-over gives it nothing more. With `ptrace_scope` 1 or higher it does, and the
executable check is what keeps another program of the same user out.

Wiping: the state is zeroed in memory once sent (sender) and once the stream is rebuilt
(receiver); the receive buffer is cleared after each read. In the old process, giong's own
key bytes are zeroed when the stream is dropped; ring's expanded AES key schedule is not
zeroed by ring (as for every connection that closes today).

Grants and the sandbox: binding the path at start uses direct system calls (`bind`,
`rename`), which the 1.6 sandbox does not restrict (it restricts io_uring); the connect at
shutdown goes through the ring and is an operation the sandbox allows (not yet tested).
Under a capability grant binding the path needs its directory read-write, and a connection
is served under the grants of the accept loop that takes it up, whichever received it. So
two servers under different grants need a path each: on one path, a deploy gives each of
them part of the other's clients. A server under a grant hands none on: the connect needs
`connect_unix` with the path, and no grant builds with that beneath a directory it may write
to. The refused connect makes the hand-over fail safe (the old process shuts down as without
it). A future seccomp layer ("the ring is the only door") would need the bind done before it
applies.

## What does not move

- **Key updates, for some connections.** A server keeps its own TLS 1.3 key schedule when
  giong-tls caught its traffic secrets during the handshake (through rustls' `KeyLog` hook,
  in the configurations giong-tls makes), and the two secrets move with it: a handed-over
  server follows `KeyUpdate`s as before. A server whose schedule rustls kept (a
  configuration from `from_rustls`) moves without one, since rustls gives the secrets out
  only as keys and IVs: a `KeyUpdate` from the peer, or this side reaching the suite's
  record limit (2^24.5 records with AES-GCM), ends it with an alert, and the client
  connects again.
- **Session tickets.** giong-tls sets no ticketer, so rustls keeps resumption state in a
  256-entry in-memory cache; clients that reconnect after a deploy (for another reason)
  cannot resume with the new process. A shared ticket key in the hand-over would fix it.
- HTTP/2 and HTTP/3 connections, kernel TLS, TLS 1.2, client and database connections:
  later steps (HPACK tables and settings for HTTP/2; CIDs, keys, packet numbers and recovery
  state for native QUIC).
- A request still being answered when the runtime's shutdown grace runs out ends as today.
- If the hand-over breaks half way, connections not acknowledged are closed (never served by
  both processes).

## Measured (4 vCPU cloud VM, loopback)

`bench/handoff/run.sh`, raw data in `bench/results/handoff/`. Supervisor binds the
listening socket and passes it to each generation; a new generation every 4 s, SIGTERM to
the old one; 1,000 keep-alive clients at 4,000 requests/s; 2 server workers; both drivers.

| | failed requests | new connections after warm-up |
|---|---|---|
| HTTPS, hand-over (io_uring / epoll) | 0 / 0 | 0 / 0 |
| HTTPS, listener-only (io_uring / epoll) | 3,103 / 4,423 | 4,413 / 5,721 |
| HTTP, hand-over (io_uring / epoll) | 0 / 0 | 0 / 0 |
| HTTP, listener-only (io_uring / epoll) | 4,990 / 4,254 | 6,084 / 5,594 |

"Failed": the request was sent and the connection closed before an answer (a client would
retry an idempotent request). Each of the 6 generations of a hand-over run answered about a
sixth of the requests over the same 1,000 connections.

Cost per connection handed over (sum over all generations of a run):

| | state bytes | detach | send + acknowledgement (incl. detach) | adopt in new process |
|---|---|---|---|---|
| HTTPS under load | 102-103 B | 2.1-3.1 µs | 27-29 µs | 2.7 µs |
| HTTP under load | 4 B | 1.0-1.5 µs | 18-24 µs | 1.4-1.6 µs |
| 5,000 idle HTTPS at once | 102 B | 3.4-4.3 µs | 8.8-14.2 µs | 2.7-3.0 µs |

Under load the send figure is dominated by waiting for the new process to acknowledge each
batch on a saturated 4-vCPU box (client, two servers). 5,000 idle TLS connections move in
44-71 ms per process. The old process exits about 100 ms after SIGTERM with the hand-over,
200-260 ms without.

Not measured yet: bare metal, 100k connections, CPU during the switch, nginx reload.

## Public API (approved 2026-12-03)

- `Server::handoff_path(path)` and `Server::handoff_allow_exe(path)`, feature
  `unstable-handoff` until stabilised.
- Coded errors, printed on stderr by the server and counted in `HandoffStats::failures` and
  `last_failure`:
  - `GIONG-E0055` `HandoffRefused`: the receiver runs as another user or another executable
    (or, receiving, the sender runs as another user);
  - `GIONG-E0056` `HandoffFormat`: another format version, connections of another kind than
    the accept loop serves, or a malformed batch;
  - `GIONG-E0057` `HandoffBroken`: the other process closed or failed before every batch was
    acknowledged;
  - `GIONG-E0058` `HandoffState`: a TLS connection's state does not rebuild (raised by
    `TlsStream::attach`).
- `giong_http::handoff_stats()`: connections sent, closed instead and adopted, state bytes,
  time spent, failures.
- The building blocks (`TcpStream::detach`, `TlsStream::detach/attach`) stay hidden.
