# Architecture

How a worker, its ring and its buffers work, what the drivers do where there is no io_uring, and how the design compares with the other thread-per-core runtimes. To find a file, see the [code map](agents/code-map.md); for what each design choice is worth, [the benchmark tables](BENCHMARKS.md).

## One worker, one core

```text
        worker 0                 worker 1                 worker N
 ┌────────────────────┐   ┌────────────────────┐   ┌────────────────────┐
 │ tasks (!Send)      │   │                    │   │                    │
 │ run queue          │   │        ...         │   │        ...         │
 │ timer wheel        │   │                    │   │                    │
 │ receive buffers    │   │                    │   │                    │
 │ its own io_uring   │   │                    │   │                    │
 └─────────┬──────────┘   └─────────┬──────────┘   └─────────┬──────────┘
           │   eventfd + injector (only when another thread wakes a task)  │
           └──────────────────────────┴────────────────────────────────────┘
```

Each worker is a thread pinned to one core that owns everything it touches. Its loop:

```text
run the tasks that are ready  →  io_uring_enter (submit everything, collect everything)  →  fire timers  →  repeat
```

| Part | How | Why |
|---|---|---|
| **Threads** | Thread-per-core, shared-nothing. A task never changes thread. | Futures need not be `Send`; `Rc` and `RefCell` just work. No locks on the hot path. |
| **Wakers** | A waker does not own its task; it holds a slot number and a handle to the worker. Same thread: push onto the local queue. Other thread: injector plus eventfd. | Wakers must be `Send + Sync` although tasks are not. This gets there without `unsafe`. |
| **I/O** | Everything a tick produces enters the kernel in one `io_uring_enter`, with `DEFER_TASKRUN` and `SINGLE_ISSUER`, through the thread's registered ring descriptor (5.18+). | The fewest system calls possible; completions are processed only when the worker asks. |
| **Accept and receive** | Multishot accept; multishot receive with a provided buffer ring, for TCP, Unix sockets and UDP (`recvmsg`). On Linux 6.12+ streams fill each buffer piece by piece (`IOU_PBUF_RING_INC`). A saturated worker arms stream receives single-shot instead, as its readers ask. | One submission for the life of a listener, connection or socket. The kernel picks a buffer only when data arrives, so the buffer is warm in cache and idle connections hold none; connections that send a little share a buffer. On a saturated worker the data is already there when the reader asks, and a single-shot receive completes as it is submitted: 12% more requests per second on one core (`bench/results/adaptive-recv`). |
| **Writes and files** | Ownership passing: `write_all(buf)` returns `(result, buf)`. TCP sends of 16 KiB and more from bytes that cannot change (`&'static`, `Rc<[u8]>`, `Arc<[u8]>`) go out without a copy on 6.2+ (`SEND_ZC`), and the write still returns as soon as they are queued. File operations are ordinary entries in the same ring. | The kernel keeps a pointer to the buffer until it is done; this API makes that sound in Rust. Files need no pool of blocking threads. |
| **Cancellation** | When a future is dropped mid-flight, its buffer moves to the driver, a cancel is sent, and the memory is freed only when the kernel confirms. | Avoids use-after-free, the classic bug of completion-based runtimes. |
| **Idle connections** | An idle HTTP/1.1 connection gives up its task after a second. On io_uring it then waits with a poll request instead of a receive, and so does any stream that has waited 15 to 30 seconds. | Waiting costs almost nothing: 190 bytes of the process for an idle HTTP/1.1 connection. |
| **Backpressure** | A reader more than an eighth of the pool behind has its multishot receive paused (TCP then slows the sender), and its backlog copied off the pool while the pool runs low. A dry pool reclaims buffers that hold data left unread for a whole turn of the event loop. An accept backlog over 1,024 pauses the accept. | One stalled connection cannot starve the rest, and a busy one that keeps up is never copied. |
| **Timers** | A hierarchical timing wheel in user space (six levels of 64 slots, 1 ms ticks), with each timer's exact deadline: the worker sleeps until the earliest one. | Arming and cancelling are O(1) and make no system call. Nearly every timer is an I/O timeout that is cancelled before it fires. |
| **Latency dial** | Optionally busy-poll the ring for a while before sleeping. | A sleeping thread must be woken by an interrupt and rescheduled, which costs tens of microseconds, more in a virtual machine. |
| **Panics** | A panic in a task is caught and reported through its `JoinHandle`. One in a waker that an application wrote itself (`std::task::Wake`) is caught where the runtime calls it, and the panic hook reports it: only that wake-up is lost. | One bad connection does not take down the worker. |
| **Shutdown** | With a grace period, a worker keeps running its tasks after its main future returns, until they finish or the period ends. Then: cancel everything, wait for the kernel to confirm, free. If confirmation does not come, leak on purpose. | Requests in progress are answered. Memory safety matters more than a few megabytes at exit. |
| **Old kernels** | Three ring setups, tried in order: `DEFER_TASKRUN` (6.1+), `COOP_TASKRUN` (6.0), no flags. | The same code runs on 6.0; the two fallbacks are tested on every change by forcing them. |
| **No io_uring** | An epoll driver behind the same operations, chosen when the ring cannot be set up. | Containers and sandboxes that block io_uring still run giong (see [Drivers](#drivers)). |

## Drivers

Each worker runs on one I/O driver, behind the same API. Linux has two:

- **io_uring**, the default, which everything above describes. It needs Linux 6.0 or newer
  and the three io_uring system calls.
- **epoll**, chosen without being told where io_uring cannot be set up: a Docker container
  with the default seccomp profile, Kubernetes with `RuntimeDefault`, gVisor, the
  `kernel.io_uring_disabled` sysctl, or a kernel older than 6.0 (tested on 5.15).
  [docs/DEPLOYMENT.md](DEPLOYMENT.md) shows how to allow io_uring where it is blocked.

`Builder::driver(DriverKind::IoUring)`, or `GIONG_DRIVER=io_uring`, makes the runtime fail
to start where io_uring is missing ([GIONG-E0001](errors/E0001.md)) instead of falling
back; `DriverKind::Epoll`, or `GIONG_DRIVER=epoll`, chooses epoll anywhere. A fallback
is said once on stderr, with the reason, and `giong::driver_choice()` tells which driver
a worker got, who chose it and why. Kernel bugs that would cost io_uring are worked
around: Ubuntu 24.04's 6.8 kernels from 6.8.0-135 on refuse correctly formed buffer rings,
and giong registers its ring the way they accept ([DEPLOYMENT.md](DEPLOYMENT.md#ubuntu-2404)).
The whole test suite runs on both drivers, and in CI also inside a Docker container with
the default profile and on six real kernels from 5.15 to 6.18; CI fails if giong would not
choose io_uring where it should.

| | io_uring | epoll |
|---|---|---|
| A socket read or write | queued, and handed to the kernel with the rest of the tick in one `io_uring_enter` | tried at once with a non-blocking system call; on `EAGAIN` the task waits until the socket is ready |
| Accept and receive | multishot, into a buffer the kernel picks | tried when the socket becomes readable, into the same pool of buffers |
| Registering a socket | nothing to register | once, edge-triggered, when it is first used |
| Waiting | `io_uring_enter` | `epoll_pwait2` |
| Files | entries in the same ring | a pool of blocking threads; pipes and sockets opened as files use readiness |
| Cancelling a file read or write | the kernel cancels it | one already running on a thread finishes there, and its buffer is freed then |
| A task whose I/O never waits | yields at the end of the tick | yields after 128 operations, so it cannot starve the others |

On epoll giong is an epoll runtime like the others and as fast as they are (two system
calls per request, the same requests per second as raw Tokio); what sets it apart comes
from io_uring, such as 70% more requests per second on 8 KB responses. The measured table
is under [io_uring against epoll](BENCHMARKS.md#io_uring-against-epoll).

The other systems have one driver each, chosen by default (`DriverKind` is
`non_exhaustive`; asking for a driver the system does not have fails with
[GIONG-E0004](errors/E0004.md), or with [GIONG-E0001](errors/E0001.md) when it is io_uring):

- **kqueue on macOS** (`DriverKind::Kqueue`): the readiness loop of the epoll driver, files
  on the pool of blocking threads, a wake-up through `EVFILT_USER`. The workers of an
  address share one socket bound without `SO_REUSEPORT`, so no other process can take the
  port.
- **I/O completion ports on Windows** (`DriverKind::Iocp`, `GIONG_DRIVER=iocp`): operations
  complete the way they do on io_uring, so buffers are handed over and handed back the same
  way. Multishot accept is `AcceptEx` into a socket made ahead; a busy connection receives
  straight into a pool buffer; an idle one gives its buffer up within two seconds and
  waits with a zero-byte receive; a dropped operation is cancelled with `CancelIoEx` and
  its buffer kept until the kernel lets go of it. Windows has no
  `SO_REUSEPORT`, so the workers of an address share one socket: connections are handed to
  them in turn, datagrams by a hash of the sender's address.

## Compared with Monoio and Glommio

|  | giong | Monoio 0.2.4 | Glommio 0.9.0 |
|---|---|---|---|
| Platforms | Linux: io_uring on ≥ 6.0, an epoll driver elsewhere (tested on 5.15); macOS (kqueue); Windows (IOCP) | Linux ≥ 5.6, with an epoll/kqueue fallback (runs on macOS) | Linux ≥ 5.8, needs a raised memlock limit |
| Receiving | multishot, kernel-provided buffers | one submission per read, caller's buffer | direct `recv`, io_uring to wait |
| Accepting | multishot | one submission per accept | one submission per accept |
| Buffer API | ownership passing | ownership passing | borrowed (`AsyncRead` / `AsyncWrite`) |
| Timeout around a read | `recv()` loses no data; `read(buf)` can | needs the separate `cancelable_*` API | not checked |
| Ring defaults | `DEFER_TASKRUN` on | no flags; pass your own builder | not checked |
| Busy-poll option | yes | no | yes |
| Multi-core | built-in builder with graceful draining and signals | `#[monoio::main(threads = N)]` | executor pools placed by CPU topology |
| Scheduling | FIFO; on request short polls first, a slot for the task just woken, new work on the least busy worker | FIFO | weighted queues with latency classes |
| I/O | TCP, UDP, Unix sockets, files | TCP, UDP, Unix sockets, files | TCP, UDP, Unix sockets, files (Direct I/O and buffered) |
| Ecosystem | its own HTTP/1.1, HTTP/2 and HTTP/3 server and client, WebSocket, gRPC, web framework, TLS for both sides (kernel TLS, post-quantum key exchange), DNS, JSON, gzip, PostgreSQL, MySQL and Redis clients, locks and channels, metrics; Tokio's I/O traits for crates such as h2 | TLS, HTTP, codecs, Tokio compatibility layer | channels, semaphores, rate control |

Monoio is the mature choice and runs in production at ByteDance; if you need Tokio-compatible crates today, use it. Glommio is built for storage engines: Direct I/O and priority scheduling are its strengths, not HTTP. giong's case is the receive path (multishot with provided buffers, cancel safe with `recv()`), good defaults, the latency dial, its own crates for a whole service instead of a compatibility layer, and an API with one way to do each thing. It is younger than both, and one service runs on it so far. How the three measure against each other is in [the benchmark lab](BENCHMARKS.md#benchmark-lab).
