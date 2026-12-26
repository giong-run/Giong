# Portability layer: one driver boundary for Linux, macOS and Windows

Status: the layer of this document (sections 1 to 3) is branch
`feat/portability-layer`: Linux only, no new driver, no public API change.
The macOS kqueue driver (`feat/macos-kqueue`) and the Windows IOCP driver
(`feat/iocp-driver`) are stacked on it. Nothing here lands on `main` before
`v1.0.0`.

## 1. What must hold

1. **The Linux hot path does not change.** io_uring and epoll make the same
   system calls, in the same order, with the same arguments, through `libc`
   (the simulated kernel in `sim/` interposes those symbols). No trait
   objects, no extra indirection, no new branch per operation.
2. **One public API.** A program written against giong on Linux builds and
   runs unchanged on macOS. Where a platform cannot do what Linux does, the
   API still behaves the same and the difference is a documented cost
   (speed, or a guarantee that is weaker), never a different result.
3. **IOCP fits later without redesign.** The boundary must already be one
   that a completion-based Windows driver can sit behind.
4. **Each OS-specific call is written once**, in one place, next to the
   reason it differs.

## 2. The layers

```text
 public API      net::TcpStream, fs::File, time, sync, Builder ...
                 (no OS-specific calls; they build an Io and await an Op)
                          |
 operation       Op<T> + Io / MultiIo         src/op.rs, src/driver/mod.rs
                 (the buffer moves into the op; dropping the op hands the
                  buffer to the driver until the kernel lets go of it)
                          |
 driver          enum Driver                  src/driver/mod.rs
                 |- Uring                     Linux, completion-based
                 |- Epoll  = Readiness<Epoll> Linux, readiness-based
                 |- Kqueue = Readiness<Kqueue> macOS, readiness-based (stacked branch)
                 '- Iocp                      Windows, completion-based (stacked branch)
                          |
 system          sys::*                       src/sys/{linux,macos}.rs
                 wake-up bells, signals, pinning, accept, stat, pread,
                 fsync, fallocate, sendfile, directory listing, random,
                 batched datagram calls
```

**The `cfg` rule.** An item only Unix has is `cfg(unix)`; an item only one
system has names that system (`cfg(target_os = "linux")`,
`cfg(target_os = "macos")`). No implementation is `cfg(not(windows))` or
`cfg(not(target_os = "linux"))`: a new system must fail to build where it has
no answer yet, not inherit another system's. The dependencies follow the same
rule: `libc` and socket2's `all` feature are `cfg(unix)` dependencies,
`io-uring` is a `cfg(target_os = "linux")` dependency.

### 2.1 The driver boundary

The boundary is the existing `Driver` enum and its methods, unchanged in
shape:

| Method | Contract |
|---|---|
| `start(&Io, &Waker) -> Start` | Begin a single-shot operation. `Done(res, flags)` if it finished at once (readiness drivers), else `Submitted(key)`. |
| `poll_op(key, &Waker, hold)` | Collect the result; `Pending` until then. |
| `cancel_op(key, data, result_is_fd, finish)` | The future was dropped. `data` (the buffers) stays with the driver until nothing can touch it; a descriptor produced by an `open` nobody collects is closed. |
| `new_multi` / `arm_multi` / `poll_multi` / `drop_multi` | Multishot accept and receive. io_uring gets them from the kernel; readiness drivers "try on poll", reporting data in pool buffers with io_uring's completion flags so the socket code has one path. |
| `park(Park)` / `has_completions` | Enter the kernel once per turn; wake what can progress. |
| `waker() -> WakeHandle` | The handle other threads wake this worker with (below). |
| `close_fd`, `shutdown`, `take_graveyard`, `inflight`, `tracked_ops`, `pool`, `ensure_recv_buffer`, `zero_copy_min`, `recv_copied`, `evacuate` | As today. |

Every variant is behind `cfg`. Where a system has one variant, every
`match` compiles to a direct call. On Linux the enum has the same two
variants as before. Two small macros (`each!`, `split!`) write the `match` once for
every method, so adding a variant touches the enum, `new` and `kind`, not
twenty methods.

Why an enum and not `dyn Driver` or a generic runtime: a worker owns exactly
one driver for its whole life, the enum is already there, `DriverKind` is
`#[non_exhaustive]`, and a generic parameter on `Runtime` would leak into
the public API. A trait object would add an indirect call to every
operation.

**The wake-up belongs to the driver.** Each driver makes its worker's
wake-up when it is created (the readiness driver asks its `Poller` for
it); `Driver::waker()` hands out a `WakeHandle`, an enum with one variant
per mechanism. The contract, which every variant keeps:

- it is `Send + Sync + Clone`, and `ring()` may be called from any thread;
- `ring()` never blocks and reports no error;
- a ring that arrives while the worker is awake is not lost: the next
  `park` returns at once;
- a handle may outlive its driver: ringing it then does nothing, and never
  touches a descriptor or handle that was closed or reused.

On Linux the only variant is an `Arc` around the same `eventfd` as before
(io_uring reads it, epoll watches it and drains it), so the system calls of
a wake-up did not change. kqueue adds a variant that triggers
`EVFILT_USER` and IOCP one that calls `PostQueuedCompletionStatus`,
without touching the runtime. The worker's
shared state holds the handle in a `OnceLock`, set on the worker's thread
as soon as the driver exists. Another thread rings it only when the
doorbell says the worker sleeps, and a worker cannot sleep before it has a
driver, so no wake-up can fall between the two.

### 2.2 The readiness driver is written once

The epoll driver was 90% portable POSIX: the non-blocking
attempts, the per-task budget, the blocking pool for files, the
cancellation and graveyard rules, the multishot emulation, the descriptor
table with generations, the batched datagram receive, and the rule that a
busy datagram socket leaves the poller's set. Only registration and waiting were epoll's. It is
now `Readiness<P: Poller>` (`src/driver/readiness.rs`, the old `epoll.rs`;
most lines changed, so git shows a new file, and `git log --follow -M30%`
finds the history), with an eight-method trait:

```rust
trait Poller {
    fn new() -> io::Result<Self>;
    fn waker(&self) -> io::Result<WakeHandle>;           // rings report token WAKE
    fn watch(&self, fd, token) -> io::Result<()>;        // a bell, level-triggered
    fn register(&self, fd, token) -> Result<(), i32>;    // read+write, edge-triggered
    fn rearm(&self, fd, token) -> i32;                   // back into the set; -errno
    fn unregister(&self, fd) -> bool;                    // out of the set, still open
    fn wait(&mut self, Option<Duration>) -> usize;       // EINTR -> 0
    fn event(&self, i) -> (token, readable, writable);
}
```

`Epoll` (`src/driver/epoll.rs`) is the old code moved verbatim:
`epoll_create1`, `epoll_ctl` with `EPOLLIN|EPOLLOUT|EPOLLRDHUP|EPOLLET`,
`epoll_pwait2` with the `epoll_wait` fallback, the same `READABLE` and
`WRITABLE` masks, `EPOLL_CTL_DEL` and `EPOLL_CTL_ADD` for a busy datagram
socket. `Kqueue` (`src/driver/kqueue.rs`, on the stacked branch) registers
`EVFILT_READ` and `EVFILT_WRITE` with `EV_CLEAR` (kqueue's edge-triggered
mode) in one `kevent` call with `EV_RECEIPT`, so a descriptor that refuses
the write filter (a pipe's read end) still registers for reading. The
parameter is monomorphised: `Readiness<Epoll>` is the same machine code it
was as `Epoll`, which the Linux suite and the speed gate are there to
confirm (section 6).

### 2.3 The `sys` module

Everything outside the drivers that differs per OS, one function each:

| `sys::` | Linux (unchanged calls) | macOS | Windows (plan) |
|---|---|---|---|
| `Bell` (blocking pool, signals) | `eventfd` | non-blocking pipe | completion packet to the port |
| A worker's wake-up (behind `WakeHandle`) | `Bell::new_worker`: an `eventfd`, blocking (io_uring reads it) | `kqueue::Wake`: an `EVFILT_USER` event of the worker's own queue, no descriptor | `PostQueuedCompletionStatus` |
| `ring` / `drain` | 8-byte write / read | 1-byte write / read until empty | - |
| `errno_location` | `__errno_location` | `__error` | `GetLastError` |
| `allowed_cpus`, `pin_to_cpu`, `CAN_PIN` | `sched_{get,set}affinity` | all CPUs; no pinning | processor groups |
| `accept` | `accept4(SOCK_CLOEXEC\|SOCK_NONBLOCK)` | `accept` + `FD_CLOEXEC`; `O_NONBLOCK` comes from the listener (checked once a process) | `AcceptEx` |
| `MSG_NOSIGNAL` | `MSG_NOSIGNAL` | 0 (`SO_NOSIGPIPE`, set by socket2) | n/a |
| `pread` / `pwrite` | `pread64` / `pwrite64` | `pread` / `pwrite` | overlapped `ReadFile` |
| `StatBuf`, `stat_at`, `stat_fields` | `statx` (io_uring fills the same struct) | `fstatat`, `fstat` for an empty path | `GetFileInformationByHandleEx` |
| `fsync` | `fsync` / `fdatasync` | `F_FULLFSYNC` (as std) | `FlushFileBuffers` |
| `fallocate` | `fallocate64(mode 0)` | `F_PREALLOCATE` + `ftruncate` | `SetFileInformationByHandle` |
| `sendfile` | `sendfile64` | `sendfile` (file first, length in/out) | `TransmitFile` |
| `read_dir_batch` | `getdents64` | `readdir` re-encoded as `linux_dirent64` | `FindFirstFileEx` |
| `random_bytes` | `getrandom` | `arc4random_buf` | `ProcessPrng` |
| `fd_mode`, `mode::S_IF*` | `fstat64`; `mode_t` is `u32` | `fstat`; `mode_t` is `u16` | - |
| `pread_cached` | `preadv2(RWF_NOWAIT)` | not available (`-1`: the blocking pool reads) | - |
| `RECV_REAL_LEN`, `RECVFROM_REPORTS_TRUNCATION` | `MSG_TRUNC` as an input flag; `true` | 0 (BSD copies input flags into `msg_flags`, so the flag would mark every datagram truncated); `false`, so `recvmsg` is used | `WSARecvMsg` |
| `MMsgHdr`, `recvmmsg`, `sendmmsg` | `mmsghdr`, `recvmmsg`, `sendmmsg` | the same struct, a loop of `recvmsg` / `sendmsg` | a loop |
| `POLL_PEER_CLOSED` | `POLLRDHUP` | `POLLHUP` | - |

The loom models of the wake-up handshakes (`src/notify.rs`) do not change:
the handshake is the same, only the primitive that rings differs.

## 3. Windows: what the boundary already allows, and what it does not

IOCP is completion-based, like io_uring: an operation is submitted with its
buffer, the buffer belongs to the kernel until the completion arrives, and
cancellation (`CancelIoEx`) completes later. That is exactly the contract
`Op` and `cancel_op` already keep, so an `Iocp` variant fits the enum
without a new rule. The readiness driver is not reused for Windows.

What the boundary still assumes, and what was agreed with the IOCP work
(all crate-internal, none public):

1. `Io` and `MultiIo` carry `RawFd` and `libc` types (`sockaddr`,
   `msghdr`). Windows needs `RawSocket`/`HANDLE` and `WSAMSG`. They become
   `sys::RawSock`, `sys::RawFile`, `sys::SockAddrStorage` and `sys::MsgHdr`
   (aliases of today's types on Unix), in this layer; the public
   `AsRawFd` implementations stay `cfg(unix)`.
2. The worker's wake-up: done, `Driver::waker()` (section 2.1). For IOCP
   the handle posts to the completion port.
3. A listening socket shared by workers must allow both "every worker
   accepts on the same socket" (macOS) and "one acceptor hands the accepted
   sockets out" (Windows: a handle belongs to one completion port). So
   `net` must not assume that a worker accepts on a socket it bound; the
   choice is made per system in `src/net/share.rs`.
4. Error codes: macOS-specific codes continue from `E0028`; Windows has
   `E0060` to `E0079`.
5. Multishot accept becomes a loop of `AcceptEx` on sockets created ahead;
   multishot receive becomes a `WSARecv` into a pool buffer, which at most a
   quarter of the pool may be lent to at a time. The others, and connections
   that stayed silent for a second or two, wait with a zero-byte `WSARecv`
   (no pool buffer held) followed by a receive into a pool buffer, the same
   "try on poll" the readiness driver does.
6. File modes and `DirEntry::ino` are left out of a Windows build, as the
   1.0 API freeze decided. Unix sockets came to Windows in 1.5: Winsock's
   `AF_UNIX` (Windows 10 version 1803 and later), stream sockets only.
   `AcceptEx` takes them as they are; `ConnectEx` once the socket is bound to
   the unnamed address (the family alone, which leaves no file). The address
   type is `net::UnixSocketAddr` (the standard library's on Unix, one with the
   same `as_pathname` and `is_unnamed` on Windows); `UnixStream::pair`
   connects through a listener on a fresh path in the temporary directory,
   since Windows has no `socketpair`; a file already at a path is
   `GIONG-E0060`, never removed, and a path over 107 bytes `GIONG-E0061`.
7. The UDP offloads (`unstable-udp-offload`) are Winsock's control messages,
   through `WSASendMsg` and `WSARecvMsg`: `UDP_SEND_MSG_SIZE` for GSO,
   `UDP_RECV_MAX_COALESCED_SIZE` and `UDP_COALESCED_INFO` for GRO (URO),
   `IP_ECN`/`IPV6_ECN` and `IP_RECVECN`/`IPV6_RECVECN` for ECN, `IP_PKTINFO`
   and `IPV6_PKTINFO` for the local address. Which of them a Windows has is
   asked at run time (`gso_supported`; ECN once per process), and a missing
   one falls back as a missing GSO does on macOS. A multishot receive with
   control messages keeps the `WSAMSG` it gave the kernel in the boxed state
   of the operation until the completion, and the datagrams a shared port's
   thread hands out carry their control messages in the same room.

## 4. macOS: what passes, and the real semantic gaps

macOS is a development platform. What its kernel makes cheap is used (see
"What the kqueue driver saves" below); the numbers against Tokio are in
`bench/results/macos/`.
Differences that remain, by area (each is either a later item of the 1.2
plan or a limit of macOS itself):

| Area | Linux | macOS prototype | Kind |
|---|---|---|---|
| Files | io_uring, or blocking pool on epoll | blocking pool (as epoll), a whole file (`fs::read`, `fs::write`, `Root::read`) in one job | macOS has no usable async file I/O |
| `sync_all`/`sync_data` | `fsync`/`fdatasync` | `F_FULLFSYNC` for both | slower but durable; macOS has no `fdatasync` |
| `allocate` | `fallocate` | `F_PREALLOCATE` + `ftruncate` | emulated; same visible result |
| TCP port shared by workers | `SO_REUSEPORT` spreads connections by a hash of their addresses | one listening socket, duplicated for each worker (`src/net/share.rs`): whichever worker accepts first gets the connection; every worker waiting in `accept` is woken for each connection (a herd: all but one find nothing), and balanced listeners judge the other workers by their work alone, since being awake says nothing there | different spread, same API; `SO_REUSEPORT` on macOS would send every connection to one socket; one acceptor at a time is a 1.2.x item |
| UDP port shared by workers | `SO_REUSEPORT` spreads datagrams by sender | one socket bound without `SO_REUSEPORT`, duplicated for each worker (`src/net/share.rs`); each datagram goes to the worker that reads first | macOS differs: no spreading by sender, and `connect` on one worker's socket connects them all |
| Port guard against a second process | the first socket of a port binds without `SO_REUSEPORT` (`src/net/share.rs`) | the shared socket never has `SO_REUSEPORT`, so nothing else can bind the address while it lives (with `SO_REUSEPORT` on a wildcard socket, XNU would let any user's socket join and take the traffic) | stronger than Linux, for TCP and UDP |
| Largest UDP datagram | 65507 bytes | 65507 bytes: giong raises the send buffer of the sockets it binds to 65,535 bytes, where the system's default (`net.inet.udp.maxdgram`) refuses datagrams over 9216 | equivalent; a `from_std` socket keeps what it was given |
| Listen backlog | `net.core.somaxconn` (4096) | `kern.ipc.somaxconn` (128) | macOS limit; bursts of connections are refused sooner |
| A send to a full socket | `MSG_DONTWAIT` on every send | every stream is non-blocking from the start (`StreamSocket::new`): macOS waits in a send even with `MSG_DONTWAIT`, which only a receive honours there | equivalent |
| `sendfile` to a closed peer | `EPIPE` | `ENOTCONN` from the kernel, reported as `EPIPE` | equivalent |
| Reads and writes on a terminal | `pread` fails with `ESPIPE`, then `read` | `pread` fails with `ENXIO`, then `read` | equivalent |
| Memory left (`Server::min_free_memory` in giong-http) | the cgroup's limit and `MemAvailable` | free and inactive pages from `host_statistics64`; no cgroups | equivalent for the machine; no per-container limit exists on macOS |
| Append-mode writes | `pwrite` appends on `O_APPEND` | `write(2)` when the descriptor has `O_APPEND` | emulated; same visible result |
| UDP truncated datagram | true length reported (`MSG_TRUNC` in) | truncation flagged (`recvmsg`'s `msg_flags`), true length unknown | macOS limit |
| UDP GSO/GRO, `IP_PKTINFO`, ECN | not in the API yet | not in the API yet | later 1.x, Linux first |
| TLS offload | kTLS | in-process rustls (`Ktls::Auto` falls back; `Required` fails) | kTLS is Linux-only by design |
| `SIGPIPE` on a send to a closed peer | `MSG_NOSIGNAL` on every send | `SO_NOSIGPIPE` on every socket: set by socket2 on the ones giong creates, inherited by accepted ones, set by giong on every listener and `from_std` socket | equivalent |
| CPU pinning | default where allowed | never (`pin_cores(true)` is a no-op) | macOS limit |
| `accept` close-on-exec | atomic (`accept4`) | set after `accept` | same window std has on macOS |
| Peer-closed check in the HTTP client pool | `POLLRDHUP` | the receive poll only | small; a FIN already received is seen |
| `TCP_USER_TIMEOUT` in DB clients | set | keepalive only | macOS has no such option |
| Trust roots (`TlsConnector::with_system_roots`) | bundle files under `/etc` | the keychain's trust settings (`giong-tls/src/keychain.rs`): Apple's roots and the ones the administrator or user added, without the ones turned off; `/etc/ssl/cert.pem` if the keychain cannot be read | equivalent; settings for one host name or application are passed over |
| DNS servers | `/etc/resolv.conf` | `/etc/resolv.conf`, which macOS writes from its network configuration (the primary resolver) | resolvers for some domains only (`/etc/resolver`, VPN domains) are not consulted |
| Shutdown signals | handler + eventfd | handler + pipe | equivalent; `EVFILT_SIGNAL` is not used (below) |

**Why not `EVFILT_SIGNAL`.** kqueue can report a signal, but it only
observes it: the signal's default action still happens, so `SIGINT` would
still end the process unless a handler is installed as well. With the
handler there anyway, the handler ringing a `Bell` is the whole mechanism,
and it is the same code on Linux and macOS (`sys/unix.rs`). One mechanism
on every Unix beats a second one that saves nothing.

**The wake-up on macOS** is an `EVFILT_USER` event (`EV_CLEAR`) registered
on the worker's kqueue; `WakeHandle::ring` triggers it with `NOTE_TRIGGER`
from any thread. A trigger while the worker is awake stays pending until
its next `kevent`, any number of triggers collapse into one event, and
there is nothing to drain, so it keeps the `WakeHandle` contract of
section 2.1 with one system call per ring and none per wake.

**What the kqueue driver saves.** Checked on macOS 15.6 with
`bench/macos/probe.c`, which prints what each point stands on:

- A read event (`EV_CLEAR`) counts what is there: bytes on a stream (urgent
  data and what is behind it included), connections on a listener. Whatever
  arrives later raises an event of its own, also when a receive took it
  before the event was collected. So a receive that came back short after
  taking all that was counted, and the accept that took the last connection
  counted, leave nothing behind, and the call that would find nothing is not
  made (`Registration::dry`, `left`). A stream whose event said "end"
  (`EV_EOF`) is always asked.
- `EVFILT_WRITE` reports each acknowledgement from the peer, whether or not
  anyone waits for room. It is added (`EV_ONESHOT`) only when an operation has
  to wait, and reports at once if there is room by then.
- `kevent` takes changes with its wait, so new sockets are registered in the
  call that waits, not each in a call of its own. A registration that fails
  comes back as an event (`Poller::refused`): the next operation registers
  the socket itself and gets the error.
- `kevent` with a zero timeout and nothing to report sleeps until a timer
  that has run out wakes it: 12 µs on an M4. `kevent64` with
  `KEVENT_FLAG_IMMEDIATE` returns at once.
- The blocking threads ring the worker's own user event, once for all the
  results the worker has not taken.
- A read of a few KiB that is in the cache takes less time than waking the
  blocking thread for it (0.6 µs against 5). A blocking thread that ran out
  of work after such a job looks for the next one for up to 15 µs before it
  sleeps, as long as jobs keep coming that close together
  (`src/driver/blocking.rs`). At most two threads look at a time.
- Of the tasks that receive from one datagram socket, the first that finds it
  empty has asked for all of them. The byte count of the event is no help
  there: it leaves out empty datagrams.
- There is no `sendmmsg` or `recvmmsg` (`sendmsg_x` is private), so a turn's
  datagrams are not queued for one call: each is sent by its task.

**What kqueue keeps to itself.** A named pipe (`mkfifo`) raises no event when
its last writer closes it, nor when a writer that waits inside one long
`write` puts more in; a pipe from `pipe(2)` raises both. A read or write that
waits on a named pipe is therefore also tried again on a timer, after 50 µs
and then at growing steps up to 32 ms (`src/driver/readiness/nobufs.rs`).

Tests that cannot run on macOS are marked, not deleted:
`tests/blocked.rs` (seccomp, capabilities, io_uring) is `cfg(linux)`;
two tests that send a Linux `SO_TIMESTAMPING` control message are
`cfg(linux)`; one UDP test that finds sockets by inode in `/proc` is
ignored elsewhere. Test helpers that read `/proc/self/fd` use `/dev/fd`
and `F_GETPATH` on macOS. Tests that named `DriverKind::Epoll` use the
platform's readiness driver.

### 4.1 Results

See section 7.

## 5. How the kqueue code is tested without a Mac

`--cfg giong_libkqueue` builds the kqueue poller on Linux against
libkqueue (a kqueue written over epoll, `apt install libkqueue-dev`), as
`DriverKind::Kqueue` beside io_uring and epoll:

```sh
RUSTFLAGS="--cfg giong_libkqueue" GIONG_DRIVER=kqueue \
  CARGO_TARGET_DIR=target/kq cargo test -p giong --all-features
```

It is a test aid for the poller's logic only: libkqueue's own edge cases
are not macOS's. It takes one filter a descriptor (its second `epoll_ctl`
for the same one fails), so nothing that waits to write is woken there, and
sockets are registered at once instead of with the wait. The real test is the
`macos-15` and `macos-26` runners (`.github/workflows/macos.yml`, on the
branch only).

Cross-checking the whole workspace for macOS from Linux also works for
`cargo check` and `cargo clippy` (no linking), given a C compiler for
`ring`'s build script:
`rustup target add aarch64-apple-darwin`, then
`cargo clippy --target aarch64-apple-darwin --workspace --all-targets --all-features`.

## 6. Proving Linux did not change

- The full Linux suite on both drivers (`cargo test`, `GIONG_DRIVER=epoll`),
  TSan, Miri, loom, MSRV 1.80 and clippy, as on `main`.
- The simulation driver's tests (`sim/`) run the readiness driver through
  the same `libc` symbols.
- Speed: the instruction-count gate (when it lands on `main`) on both
  drivers; before 1.2 merges, the bare-metal comparison of 1.0.0 against
  this branch on the same machines.

## 7. Results

**Linux, this layer** (kernel 6.18, on `main` 568d475):
`cargo test --release --workspace --all-features` passes 1187, fails 0,
ignores 5, on io_uring and with `GIONG_DRIVER=epoll`. Clippy is clean for
Linux and, cross-checked, for `aarch64-apple-darwin`; the libraries build
on Rust 1.80.

**libkqueue** (section 5): 11 test files pass whole (blocked, cancel,
channels, driver, error_docs, executor, fs, observe, spin, time, udp). The
multi-worker, large-transfer and shutdown tests hang there, as libkqueue's
thread-based emulation does; the macOS runners are the verdict for those.

**macOS, Apple Silicon runners** (`macos-15` and `macos-26`, every test
binary of the workspace under a time limit, draft PR #173):

| Commit | | Passed | Failed | Ignored | Hung (> 60 s) |
|---|---|---|---|---|---|
| 78da16d | macOS 15 | 905 | 19 | 5 | 4 |
| | macOS 26 | 903 | 20 | 5 | 5 |
| 45f7587 | macOS 15 | 1033 | 8 | 5 | 0 |
| | macOS 26 | 1032 | 9 | 5 | 0 |
| 8d00308 | macOS 15 | 1042 | 0 | 5 | 0 |
| | macOS 26 | 1042 | 0 | 5 | 0 |

What the runs found, by cause:

| Cause | Seen as | Fix |
|---|---|---|
| A send to a full socket waits despite `MSG_DONTWAIT` | giong-compat's direct send held the worker on a Unix socket pair: a hang | streams are non-blocking from the start |
| The keychain reader released a null reference when a trust settings domain was empty | `SIGTRAP` in every test that loaded the system's roots | the null check no longer builds an owner for null |
| UDP datagrams above 9216 bytes refused | two udp tests | the send buffer is raised at bind |
| `sendfile` to a closed peer gives `ENOTCONN` | one net test | reported as `EPIPE` |
| `pread` on a terminal gives `ENXIO` | the pseudo-terminal test in fs | falls back to `read`, as for `ESPIPE` |
| giong-http had no source for the memory left | three tests of `min_free_memory` | `host_statistics64` |
| The tests' port holder kept the shared listening socket from binding | balance, multi, one net test | no holder on macOS |
| Tests that relied on Linux's socket buffer sizes (a megabyte written before its reader starts) | hangs in unix and the kTLS exchange | the tests write and read together |
| Listen backlog of 128 | unix `many_connections_at_once`, net `accept_backlog_is_bounded_and_no_connection_is_lost` | fewer connections on macOS |
| A SYN to a bound socket that does not listen is dropped, not refused | giong-http client timeout test | the port is given back first |
| Tests that named epoll or read `/proc` | cancel, proc_readers, one giong-http unit test | the platform's readiness driver; `cfg(linux)` for `/proc` |
| Elapsed-time bounds that assumed an exact sleep | giong-http shutdown tests | the time really slept is counted |

**The wake-up.** `src/notify.rs` and its loom models are above
`WakeHandle` and do not change with the mechanism behind it. What is new
on macOS is the kernel's part (`EVFILT_USER`), which the lost wake-up race
of `tests/wake.rs` exercises on the runners (300,000 cross-thread wake-ups
with and without spinning), and which ThreadSanitizer checks there over
the tests of the `giong` crate (`.github/workflows/macos.yml`).

**Tested versions.** macOS 15 and macOS 26 on Apple Silicon, the GitHub
runners every pull request runs on (`.github/workflows/macos.yml`). Intel
Macs and macOS 14 or older are not tested: GitHub cancels `macos-14` jobs
for this repository, and its Intel runners were not used. Nothing in the
driver is specific to Apple Silicon or to these versions, but that is not
a claim the tests back.

**Soak on macOS.** `.github/workflows/macos-soak.yml` runs the runtime
and TLS soak tests (connection churn, cancellation, UDP, files, TLS
handshakes and resumption) for 2 h on each runner, with every check the
Linux soak makes and the same load (`GIONG_SOAK_CLIENTS`: 32 per worker,
16 for TLS). Before giong waited for buffers, sends and connects failed
with `ENOBUFS` (the kernel had no buffer for them) for 0.05-0.15% of
connections at that load; Linux makes the sender wait instead. At a
quarter of the clients the runtime soak on both runners and the TLS soak
on macOS 26 had no error at all, and the TLS soak on macOS 15 met two
short bursts of `ENOBUFS` (1,590 errors in 15.4 million connections,
0.01%) while the kernel's buffer use, logged every minute, stayed well
below what it had reached before. So the load is not the whole cause.
None of these runs hung or leaked (23-25 descriptors at the end, flat
memory). A short TIME_WAIT (`net.inet.tcp.msl` 250 ms) keeps the churn
from using up the ephemeral ports.

**Waiting for network buffers.** On macOS a stream send (`send`,
`sendmsg`, `sendfile`) or connect that gets `ENOBUFS` is tried again on a
timer, since the socket stays writable and a readiness wait would spin:
after 1 ms, then 2, 4, 8, 16 and every 32 ms, each step varied by up to a
quarter, for at most 2 s (`driver/readiness/nobufs.rs`). The operation
stays pending, so the worker runs its other tasks meanwhile, and a
`time::timeout` or a dropped future ends the wait as it ends a readiness
wait; `ENOBUFS` is all or nothing on a call, so nothing was sent. A
connect the shortage broke after it began has a dead socket and starts
over on a new one, and a connect whose socket could not be made
(`socket(2)` fails with `ENOBUFS` too) makes it again, within the same
2 s (`StreamSocket::connect_new`).
giong-tls sends its queued records without waiting in two places, and
leaves them queued on `ENOBUFS` as on `EAGAIN`, for the next send, which
waits. After 2 s the error is GIONG-E0028 (`NetworkBuffersExhausted`,
kind `OutOfMemory`, the kernel's error as its source). A datagram send
keeps the kernel's `ENOBUFS`, as on Linux. Rust's standard library, mio
and Tokio return the kernel's `ENOBUFS` as it is. None of this is built
on Linux; on macOS it costs one comparison per poll of an operation while
nothing waits. Tests make the failures with a hook built only with
`--cfg giong_inject_enobufs` (`tests/enobufs.rs`, on macOS CI and on Linux
with epoll or libkqueue).

**Speed on macOS.** `bench/core.sh` on the runners
(`.github/workflows/macos-bench.yml`, 5 rounds, median wall time in ns per
operation, CPU time in brackets; one runtime thread except `tokio-mt`;
commit 66f3b90; best wall time in bold):

| Workload | | giong | tokio-ct | tokio-mt | smol |
|---|---|---|---|---|---|
| spawn | macOS 26 | **60** (59) | 566 (220) | 284 (485) | 402 (271) |
| | macOS 15 | **79** (69) | 699 (269) | 384 (665) | 388 (235) |
| yield | macOS 26 | **16** (16) | 704 (159) | 50 (104) | 241 (142) |
| | macOS 15 | **16** (16) | 713 (150) | 78 (166) | 338 (176) |
| pingpong | macOS 26 | **89** (89) | 22,937 (3,652) | 13,972 (14,858) | 23,265 (4,033) |
| | macOS 15 | **111** (111) | 28,908 (4,333) | 14,086 (14,853) | 30,370 (5,182) |
| mpsc | macOS 26 | **14** (14) | 387 (80) | 447 (205) | 46 (45) |
| | macOS 15 | **14** (14) | 453 (96) | 358 (256) | 51 (51) |
| bounded | macOS 26 | **24** (24) | 222 (81) | 168 (297) | 243 (80) |
| | macOS 15 | **25** (25) | 319 (108) | 193 (359) | 266 (81) |
| oneshot | macOS 26 | **181** (181) | 24,439 (4,005) | 13,767 (14,680) | 23,979 (3,797) |
| | macOS 15 | **186** (186) | 28,966 (4,788) | 17,560 (19,688) | 29,290 (4,818) |
| chain | macOS 26 | **139** (138) | 714 (234) | 368 (571) | 347 (246) |
| | macOS 15 | **186** (185) | 977 (362) | 684 (1,113) | 446 (323) |
| timers | macOS 26 | **366** (365) | 1,288 (639) | 542 (1,145) | 681 (575) |
| | macOS 15 | **558** (558) | 2,380 (1,519) | 1,906 (3,387) | 916 (789) |
| timeout | macOS 26 | **26** | 33 | 33 | 28 |
| | macOS 15 | **26** | 33 | 35 | 28 |
| xthread | macOS 26 | **14** (22) | 217 (83) | 68 (130) | 38 (70) |
| | macOS 15 | **17** (25) | 249 (88) | 80 (153) | 37 (72) |
| tcp-rr | macOS 26 | **41,045** (22,689) | 48,688 (27,297) | 53,839 (33,064) | 49,319 (27,547) |
| | macOS 15 | **52,240** (28,923) | 55,108 (29,687) | 65,508 (40,951) | 56,432 (33,225) |
| connect | macOS 26 | 84,765 (49,448) | 76,873 (54,269) | 115,595 (91,286) | **76,188** (52,328) |
| | macOS 15 | 102,092 (50,857) | 100,430 (60,709) | 127,922 (100,034) | **76,539** (49,434) |
| lookup | macOS 26 | **225** | 208,849 | 188,608 | 211,183 |
| | macOS 15 | **208** | 195,121 | 182,266 | 191,524 |

On these virtual Macs every `kevent` call costs an involuntary context
switch, about 20 µs. Two changes came from that: the worker looks for I/O
after every 61 polls rather than after every batch, and a look that cannot
wait is skipped while no descriptor is registered. Together they took
pingpong from 62,000 to 89 ns and yield from 376 to 16 ns (2 context
switches for 1.28 million yields instead of 20,005).

The loss: connect, where smol is faster in wall time on both runners
(76,000 against giong's 85,000 and 102,000 ns), while giong uses about
the same CPU (49,000 and 51,000 against 52,000 and 49,000). Connect is
the noisiest workload here (a run of 2,000 connections, then 31 s for
TIME_WAIT); in the earlier run on b531ee7 giong was first on macOS 15
(78,000 against smol's 87,000). giong makes the same system calls per
TCP round trip as Tokio (`strace -c` on Linux, where the readiness code is
the same: two `recvfrom`, one of them `EAGAIN`, one `sendto` and one
wait).

## 8. Next steps

- S1: the kqueue driver on this layer, with `EVFILT_USER` behind
  `WakeHandle` (done; shutdown signals stay on the handler, section 4).
- S2: one listening socket shared by the workers on macOS, the port
  guard, `SO_NOSIGPIPE` on every socket path (done, section 4; the shared
  socket is one function in `src/net/share.rs`, where Windows can put an
  acceptor of its own).
- S3: trust roots from the keychain; DNS servers from the file macOS
  writes from its configuration, checked against `scutil --dns` on the
  runners (done, section 4).
- S4: the rest of the suite's Linux assumptions, as the runners showed
  them (done, section 7: every test passes on macOS 15 and 26).
- Before any of it lands: `v1.0.0` tagged, the full Linux gates, and the
  speed comparison above.
