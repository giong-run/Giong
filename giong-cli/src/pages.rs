//! The error pages of docs/errors/, embedded so `giong explain` works offline.
//! Generated: `GIONG_CLI_REGENERATE=1 cargo test -p giong-cli pages` rewrites it,
//! and that test fails when it is out of date.

/// (number, page) for every page, in order.
pub const PAGES: &[(u16, &str)] = &[
    (1, r#"# GIONG-E0001: io_uring is not available

Raised by the runtime, when a worker starts. In code: `giong::error::Code::IoUringUnavailable`.

## What happened

The runtime was told to use io_uring (`Builder::driver(DriverKind::IoUring)`, or `GIONG_DRIVER=io_uring`), and `io_uring_setup` failed with `EPERM`, `EACCES` or `ENOSYS`, or with `EINVAL` for a ring Linux sets up from 5.6 on. The kernel has io_uring but this process may not use it, the kernel (or a sandbox in front of it) does not have it at all, or the sandbox has only part of it (gVisor with `runsc --iouring` takes no setup flags). Without that instruction giong would have used its epoll driver instead. The error keeps the kernel's `io::ErrorKind` (`PermissionDenied`, `Unsupported` or `InvalidInput`), and the kernel's error is its `source()`.

## How to fix it

- If epoll is good enough here, stop asking for io_uring: remove `.driver(DriverKind::IoUring)` and unset `GIONG_DRIVER`, and giong falls back to epoll by itself.
- In Docker, the default seccomp profile blocks io_uring. Run with a profile that allows `io_uring_setup`, `io_uring_enter` and `io_uring_register` (see [DEPLOYMENT.md](../DEPLOYMENT.md)), or `--security-opt seccomp=unconfined` to confirm that this is the cause.
- In Kubernetes, the container runtime applies the same default profile: set a `seccompProfile` of type `Localhost` that allows the three calls, as [DEPLOYMENT.md](../DEPLOYMENT.md) shows.
- On the host, `sysctl kernel.io_uring_disabled` must be `0`, or `1` with the process in the group named by `kernel.io_uring_group`.
- gVisor and some other sandboxes do not offer io_uring by default, and gVisor's optional one (`runsc --iouring`) is too small for giong; run giong outside them, or on its epoll driver.

[All error codes](README.md)
"#),
    (2, r#"# GIONG-E0002: the kernel is too old

Raised by the runtime, when a worker starts. In code: `giong::error::Code::KernelTooOld`.

## What happened

The runtime was told to use io_uring (`Builder::driver(DriverKind::IoUring)`, or `GIONG_DRIVER=io_uring`), and the kernel is missing an io_uring feature giong needs: registering a ring of receive buffers (`IORING_REGISTER_PBUF_RING`) failed. It arrived in Linux 5.19 and works reliably from 6.0, the oldest kernel giong's io_uring driver supports. Without that instruction giong would have used its epoll driver, which works on older kernels.

## How to fix it

- If epoll is good enough here, stop asking for io_uring: remove `.driver(DriverKind::IoUring)` and unset `GIONG_DRIVER`.
- Run on Linux 6.0 or newer; 6.1 or newer is faster (giong then uses `IORING_SETUP_DEFER_TASKRUN`). `uname -r` shows the version.
- On a managed platform, pick a node image with a newer kernel.

[All error codes](README.md)
"#),
    (3, r#"# GIONG-E0003: another runtime handles the signals

Raised by the runtime, when it starts. In code: `giong::error::Code::SignalsTaken`.

## What happened

The runtime was built with `Builder::shutdown_on_signals(true)`, but another giong runtime in this process already handles `SIGINT` and `SIGTERM`. Signal handlers belong to the whole process, so only one runtime at a time can own them.

## How to fix it

- Turn on `shutdown_on_signals` for one runtime only, and stop the others through their `Handle::shutdown`.
- Or run one runtime at a time: the handlers are released when that runtime's `run` returns.

[All error codes](README.md)
"#),
    (4, r#"# GIONG-E0004: invalid runtime setting

Raised by the runtime, when it starts. In code: `giong::error::Code::InvalidConfig`.

## What happened

A runtime setting is outside the range giong accepts, such as the number or the size of the receive buffers, or the `GIONG_DRIVER` environment variable names no driver.

## How to fix it

- Read the message: it names the setting, the range and the value given.
- `Builder::recv_buffers(count, size)` takes up to 32768 buffers, rounded up to a power of two, and a size from 64 bytes to 4 GiB.
- `GIONG_DRIVER` takes `io_uring` or `epoll` on Linux, `kqueue` on macOS and `iocp` on Windows; unset or empty (or `auto`) means io_uring where the kernel allows it and epoll elsewhere on Linux, kqueue on macOS and iocp on Windows. It is read only when the code does not call `Builder::driver`. A driver the operating system does not have is refused with this code too (io_uring with `GIONG-E0001`).

[All error codes](README.md)
"#),
    (5, r#"# GIONG-E0005: unexpected result from the kernel

Raised by the runtime's I/O operations, and as a panic that stops the worker when its event loop gets an error it cannot go on after (from `io_uring_enter` or `epoll_wait`). In code: `giong::error::Code::Unexpected`.

## What happened

The kernel returned something giong does not expect, such as received data without a buffer or a datagram from an unknown address family. It points to a bug in giong or in the kernel, with one exception: a panic naming `EBADR` or `ENOMEM` means the kernel ran out of memory and dropped completions, after which the worker cannot know which operations finished.

## How to fix it

- If the message names `EBADR` or `ENOMEM`: give the process more memory, or run fewer connections per worker.
- Otherwise, please report it at https://github.com/giong-run/Giong/issues with the message, your kernel version (`uname -r`) and, if you can, a way to reproduce it.
- Running the same program on another kernel version helps tell the two apart.

[All error codes](README.md)
"#),
    (6, r#"# GIONG-E0006: read used after recv

Raised by `TcpStream`, `UnixStream` and `UdpSocket`. In code: `giong::error::Code::MixedReads`.

## What happened

A one-off read (`read`, `read_from`) was used on a stream or socket that already has a multishot receive (`recv`, `recv_from`) running. The kernel keeps delivering data into the multishot receive, so a one-off read would see the data out of order.

On a `UnixStream`, `recv_with_fds` counts as a one-off read: it cannot follow `recv`, and once it has been used, `recv` and `splice_to` are refused, because a multishot receive or a splice would let the kernel close descriptors that arrive.

## How to fix it

- Use one way of reading per stream or socket: `recv`/`recv_from` (buffers from the runtime's pool, best for many connections) or `read`/`read_from` (your own buffer).
- To read into your own buffer after `recv`, use `recv_into`; to forward a stream's bytes to another stream after `recv`, use `splice_to`. Both may follow `recv` on the same stream.
- On a `UnixStream` that passes descriptors, read only with `recv_with_fds`, and use a separate stream for plain data.

[All error codes](README.md)
"#),
    (7, r#"# GIONG-E0007: the time limit passed

Raised by `giong::time::timeout`, when its error becomes an `io::Error`. In code: `giong::error::Code::TimedOut`.

## What happened

The future given to `giong::time::timeout` did not finish within its time limit, and the `Elapsed` error was turned into an `io::Error` (by `?` in a function returning `io::Result`). The future was dropped, which cancels its I/O.

## How to fix it

- Give it more time if the limit is too tight for the work.
- Otherwise find out why the operation is slow: the peer, the network, or a task that keeps the worker busy (one worker runs every task on its core).

[All error codes](README.md)
"#),
    (8, r#"# GIONG-E0008: no such worker

Raised by `giong::Handle::spawn_on`, as a panic. In code: `giong::error::Code::NoSuchWorker`.

## What happened

`spawn_on` was given a worker index that the runtime does not have. Workers are numbered from 0 to `Handle::workers() - 1`. This is a bug in the calling code, so `spawn_on` panics instead of returning an error.

## How to fix it

- Pass an index below `Handle::workers()`. To spread work over every worker, use `i % handle.workers()`.
- `Builder::workers` sets the count; without it, the runtime starts one worker for each CPU the process may run on, which differs between machines and containers.

[All error codes](README.md)
"#),
    (9, r#"# GIONG-E0009: the kernel refused io_uring buffer rings

Raised by the runtime, when a worker starts. In code: `giong::error::Code::BufferRingRefused`.

## What happened

The runtime was told to use io_uring (`Builder::driver(DriverKind::IoUring)`, or `GIONG_DRIVER=io_uring`), the kernel is 6.0 or newer, and it would not register giong's ring of receive buffers (`IORING_REGISTER_PBUF_RING`). Such a kernel should accept it, and giong already works around the kernel bugs it knows here, such as the inverted check in Ubuntu's 6.8.0-135 and later kernels (`giong::KernelWorkaround`). The message names the kernel release, the kernel's error is the `source()`, and its `io::ErrorKind` is kept. Without that instruction giong would have used its epoll driver.

## How to fix it

- If epoll is good enough here, stop asking for io_uring: remove `.driver(DriverKind::IoUring)` and unset `GIONG_DRIVER`. `giong::driver_choice()` then reports this same error as the reason giong chose epoll.
- `ENOMEM` means the memory for the ring could not be had: check the service's memory cgroup limit, or give it fewer receive buffers (`Builder::recv_buffers`). When the locked-memory limit is the cause (Linux 6.14 to 7.2 count buffer rings against it), giong raises [GIONG-E0010](E0010.md) instead.
- `EINVAL` on a 6.x kernel is most likely a kernel bug giong does not know yet. Please report it with the output of `uname -r` at <https://github.com/giong-run/Giong/issues>; a newer kernel of the same distribution may already have it fixed.

[All error codes](README.md)
"#),
    (10, r#"# GIONG-E0010: the locked-memory limit is used up

Raised by the runtime, when a worker starts. In code: `giong::error::Code::LockedMemoryLimit`.

## What happened

Setting up the worker's io_uring failed with `ENOMEM`, and the process is held to a locked-memory limit (`RLIMIT_MEMLOCK`, `ulimit -l`): it is not unlimited, and the process lacks `CAP_IPC_LOCK`, which would lift it. Linux 6.14 to 7.2 count the memory of every io_uring ring against that limit: the submission and completion queues, and each buffer ring (7.3 stopped, and so did 6.18 from 6.18.58). The count is kept per user ID, summed over all of that user's processes, and the kernel gives the memory of a closed ring back a moment after the close, not at once. A giong worker locks about 150 KiB with the default settings, so a limit of 8 MiB, a common default, holds about fifty workers, and one of 64 KiB, the default on older systems, holds none. The message names the limit and what the memory was for ("rings" or "buffer ring"); the kernel's error is the `source()`, and its `io::ErrorKind` (`OutOfMemory`) is kept.

Without `Builder::driver(DriverKind::IoUring)` or `GIONG_DRIVER=io_uring`, giong runs such a worker on its epoll driver instead, says so once on stderr, and `giong::driver_choice()` reports this error as the reason. Workers that got their rings before the limit was used up stay on io_uring.

## How to fix it

- Raise the limit for the service: `LimitMEMLOCK=infinity` in its systemd unit, `--ulimit memlock=-1` with `docker run` (in Docker Compose, `memlock` under `ulimits` with `soft: -1` and `hard: -1`), or `ulimit -l unlimited` in the shell that starts it. [DEPLOYMENT.md](../DEPLOYMENT.md#locked-memory-limit) has the details, Kubernetes included.
- Or give the process `CAP_IPC_LOCK`, which lifts the limit (`AmbientCapabilities=CAP_IPC_LOCK` in a systemd unit, `--cap-add IPC_LOCK` with `docker run`).
- Or need less: fewer workers (`Builder::workers`), smaller rings (`Builder::ring_entries`), fewer receive buffers (`Builder::recv_buffers`). Other processes of the same user ID count too, other containers running as that ID on the same machine included.
- Or run a kernel that does not count io_uring's rings: Linux 7.3 or newer, or 6.18.58 or newer in the 6.18 series.
- If epoll is good enough here, stop asking for io_uring: remove `.driver(DriverKind::IoUring)` and unset `GIONG_DRIVER`.

[All error codes](README.md)
"#),
    (11, r#"# GIONG-E0011: not inside a giong runtime

Raised by everything that needs a giong worker, as a panic: `giong::spawn`, `giong::time::sleep` and `timeout` when polled, `giong::handle`, `giong::worker_id`, `TcpStream::connect`, `TcpListener::bind`, the file operations, and the rest of the I/O API. In code: `giong::error::Code::NotInRuntime`.

## What happened

The call ran on a thread where no giong runtime runs: a plain thread, a thread of another runtime such as Tokio's, or a `Drop` that ran after the runtime had stopped. giong's I/O and timers live on the worker thread that uses them (each worker has its own io_uring or epoll instance), so they cannot work without one. This is a bug in the calling code, so giong panics instead of returning an error.

## How to fix it

- Start a runtime and call the function from the futures it runs: `giong::block_on(async { ... })` for one thread, or `giong::Builder::new().build()?.run(|worker| async move { ... })` for one worker per CPU.
- Do not await giong futures on another executor (`tokio::spawn`, `futures::executor::block_on`, an async test macro other than giong's). To use giong's sockets with crates written for Tokio's or futures' I/O traits, wrap them with `giong-compat` inside a giong runtime; it adapts the I/O traits, not the runtime.
- From another thread, send work to the runtime with a `giong::Handle` (from `Runtime::handle` or `giong::handle()`): `Handle::spawn_on` or `Handle::spawn_balanced`, whose handles can be awaited from any thread.
- Library code that may run inside or outside giong can check `giong::try_worker_id()`, which returns `None` outside a runtime.

[All error codes](README.md)
"#),
    (12, r#"# GIONG-E0012: a runtime already runs on this thread

Raised by `giong::block_on` and `giong::Builder::block_on`, as a panic. In code: `giong::error::Code::RuntimeAlreadyRunning`.

## What happened

`block_on` was called on a thread where a giong runtime is already running, usually from inside a task or a main future. One thread runs at most one giong worker, and a nested `block_on` would stop every other task of that worker until it returned. This is a bug in the calling code, so giong panics instead of returning an error.

## How to fix it

- Inside a giong task, `.await` the future instead of calling `block_on` on it.
- To run work next to the current task, use `giong::spawn`; to run it on another worker, `Handle::spawn_on` or `Handle::spawn_balanced`, and await the handle they return.
- If a separate runtime is really wanted (for example a test that starts its own), start it on a thread of its own: `std::thread::spawn(|| giong::block_on(...))`.

[All error codes](README.md)
"#),
    (13, r#"# GIONG-E0013: an operation was polled on another worker

Raised by giong's I/O futures, as a panic. In code: `giong::error::Code::WrongWorker`.

## What happened

A future that had started an I/O operation (a read, a write, a connect, a file operation) on one giong worker was polled again on a different worker or runtime. The operation lives in the first worker's io_uring or epoll instance, and only that worker can collect its result. giong's futures are not `Send`, so this takes unusual code: a future kept from one `block_on` and polled in the next one, or a future moved between threads with `unsafe`. This is a bug in the calling code, so giong panics instead of returning an error.

## How to fix it

- Await a giong future to completion on the worker that first polled it, within the same `block_on` or `Runtime::run`.
- Send data between workers and threads, not futures: `Handle::spawn_on` takes a closure and builds the future on the worker that runs it, and channels (`giong::sync`) carry values.

[All error codes](README.md)
"#),
    (14, r#"# GIONG-E0014: the compute lane is full

Raised by `giong::try_spawn_compute` and `Handle::try_spawn_compute`. In code: `giong::error::Code::ComputeBusy`. Its `io::ErrorKind` is `WouldBlock`.

## What happened

Every thread of the compute lane was busy and as many closures as `Builder::compute_backlog` allows (by default four per compute thread) were already waiting for one. The new closure was dropped without running. `giong::spawn_compute`, which never refuses, would have queued it behind the others.

## How to fix it

- Under overload this is the intended answer: shed the request (an HTTP server answers 503 with `Retry-After`) instead of queueing work that will finish too late to matter.
- If the lane is behind all the time, the machine needs more CPU for this work: give it more compute threads (`Builder::compute_threads`), fewer workers so those threads get CPUs of their own, or make each job cheaper.
- If short bursts are refused while the average load is fine, raise `Builder::compute_backlog` so a burst can wait.
- `Handle::lane_stats()` shows the compute lane's busy threads and queued closures.

[All error codes](README.md)
"#),
    (16, r#"# GIONG-E0016: this signal cannot be listened for

Raised by `giong::signal::listen`. In code: `giong::error::Code::SignalNotAllowed`.

## What happened

`listen` was given a signal that a program cannot, or should not, receive as a stream:

- `SIGKILL` and `SIGSTOP`: the kernel never lets a process catch them.
- `SIGSEGV`, `SIGBUS`, `SIGILL` and `SIGFPE`: they report a fault in the program itself (a bad memory access, an illegal instruction). Handling them later, on a worker, would let the faulting code run on.
- A number that is not a signal: 0, negative, or above `SIGRTMAX`.

## How to fix it

- Listen for the signals meant for programs to act on: `SignalKind::HANGUP` (reload the configuration), `SignalKind::USER1`/`USER2` (your own actions, such as a dump), `SignalKind::INTERRUPT`/`TERMINATE` (stop), `SignalKind::CHILD`, `SignalKind::WINDOW_CHANGE`, or a real-time signal from `SignalKind::from_raw(libc::SIGRTMIN() + n)`.
- To stop on `SIGINT` or `SIGTERM`, `Builder::shutdown_on_signals(true)` with `giong::shutdown_signal()` is usually all you need.

[All error codes](README.md)
"#),
    (17, r#"# GIONG-E0017: descriptors could not be passed

Raised by `send_with_fds`, `send_to_with_fds` and `recv_with_fds` of `giong::net::UnixStream` and `giong::net::UnixDatagram`. In code: `giong::error::Code::FdPassing`.

## What happened

One of these:

- **More than 253 descriptors for one message.** Linux passes at most 253 (`SCM_MAX_FD`, `giong::net::MAX_FDS`) per `sendmsg`. Nothing was sent.
- **Descriptors with an empty buffer.** Descriptors travel with the bytes of a message, and a stream socket sends nothing at all for an empty send, so they would be lost. Nothing was sent.
- **The kernel cut off the control data of a received message** (`MSG_CTRUNC`). The descriptors that did not fit were closed by the kernel before they arrived, and giong closed the ones that did, so the message is incomplete. giong leaves room for 253 descriptors and for credentials, so this happens only when the sender attached other control data as well, or the socket has options such as `SO_PASSCRED` turned on.

## How to fix it

- Send at most 253 descriptors per call; split a larger set over several messages.
- Send at least one byte with the descriptors, such as a message that says what they are.
- On a socket that receives descriptors, turn off other control data (`SO_PASSCRED`, `SO_TIMESTAMP` and similar), and have the sender attach only `SCM_RIGHTS`.

[All error codes](README.md)
"#),
    (18, r#"# GIONG-E0018: the inherited socket cannot be used that way

Raised by `giong::net::activated_sockets` and the methods of `giong::net::ActivatedSocket`. In code: `giong::error::Code::ActivatedSocket`.

## What happened

One of these:

- **The sockets were already taken.** systemd (or another socket manager speaking its protocol) hands a service its sockets as descriptors 3, 4, ... and says so in `LISTEN_FDS` and `LISTEN_PID`. `activated_sockets` takes ownership of them, so a second call would hand out the same descriptors twice; it fails instead.
- **The socket is not the kind asked for.** `tcp_listener` was called on a socket that is not a listening TCP socket (a UDP socket, a Unix socket, a TCP socket that is not listening), and likewise `unix_listener`, `udp_socket` and `unix_datagram`. The message says what the socket is.

## How to fix it

- Call `activated_sockets` once, early in `main`, and share the result (an `Arc<Vec<ActivatedSocket>>`) with the workers. Each worker then calls `tcp_listener()` (or the method for its kind) on the socket, which gives it its own descriptor.
- Match the method to the socket in the `.socket` unit: `ListenStream=` with an address or port is a TCP listener, `ListenStream=` with a path a Unix listener, `ListenDatagram=` with a port a UDP socket, with a path a Unix datagram socket. `FileDescriptorName=` names a socket, and `ActivatedSocket::name` returns that name, so pick sockets by name rather than by position.

[All error codes](README.md)
"#),
    (19, r#"# GIONG-E0019: cannot watch the child process

Raised by `giong::process::Command::spawn` and the methods of `giong::process::Child`. In code: `giong::error::Code::ChildProcess`.

## What happened

giong waits for a child process through a pidfd, a descriptor for the process that the kernel makes readable when it exits, so that waiting needs no thread and no `SIGCHLD` handler, and a signal can never reach another process that got the same process ID later. One of these went wrong:

- **The kernel refused the pidfd** (`pidfd_open`): Linux older than 5.3, or a seccomp profile that blocks the call. The child was started; giong killed and reaped it, since it could not have waited for it.
- **Someone else reaped the child.** Code in the same process called `waitpid(-1, ...)` or `wait()`, or set `SIGCHLD` to `SIG_IGN`, which makes the kernel reap children by itself. The exit status is gone.

## How to fix it

- Run on Linux 5.3 or newer, and allow `pidfd_open` and `pidfd_send_signal` in the seccomp profile (Docker's default profile allows both since Docker 20.10).
- Do not reap children that giong started: no `waitpid(-1, ...)`, no `wait()`, no `SIGCHLD` set to `SIG_IGN`, in your code or in a library you call. Listening for `SIGCHLD` with `giong::signal::listen` is fine: it does not reap.

[All error codes](README.md)
"#),
    (20, r#"# GIONG-E0020: a worker thread could not be started

Raised by the runtime, by `Runtime::run`. In code: `giong::error::Code::ThreadLimit`.

## What happened

giong runs each worker on a thread of its own, and starting one of them failed. The kernel says only `EAGAIN` ("Resource temporarily unavailable"), which nearly always means the process may not have more threads: every thread counts as a task against the PID limit of the process's cgroup (`pids.max`), and against `RLIMIT_NPROC` (`ulimit -u`), which is summed over all processes of the same user. Containers often set the first: `docker run --pids-limit`, the PID limit of a Kubernetes pod (`podPidsLimit` in the kubelet's settings), `TasksMax` in a systemd unit, and sandboxes that run code for AI agents. The message says which worker could not start and, where it can be read, the container's `pids.max`; the kernel's error is the `source()`, and its `io::ErrorKind` (`WouldBlock`) is kept.

The workers that had started are stopped again, and `run` returns this error; nothing has run.

## How to fix it

- Raise the limit: `--pids-limit` with `docker run` (`pids_limit` in Docker Compose), the kubelet's `podPidsLimit`, `TasksMax=` in the systemd unit, or `ulimit -u` in the shell that starts the service. Count one thread per worker, the program's own threads, and on the epoll driver up to 64 more for file operations.
- Or start fewer workers: `Builder::workers`. By default giong starts one per CPU the process may use, which on a large machine without a CPU limit can be more than a small PID limit allows.

[All error codes](README.md)
"#),
    (24, r#"# GIONG-E0024: the deadline passed

Raised by `giong::task::Scope::run` for a scope made with `Scope::with_deadline` or `Scope::with_timeout`, when the scope's `Cancelled` error becomes its error type (`io::Error` by default). The error kind is `TimedOut`. In code: `giong::error::Code::DeadlineExceeded`. A task in a `TaskGroup` whose inherited deadline passes ends with `JoinError::DeadlineExceeded` instead.

## What happened

The work ran under a deadline and did not finish before it. giong dropped the work, which cancels its I/O: on io_uring the kernel had already cancelled every operation that was waiting on a peer at the deadline (they carry it as a linked timeout), and on the other drivers the deadline's timer ended them. Code inside the work never runs after its deadline. Nested deadlines take the earlier one, so the deadline that passed may be an outer one: `giong::task::deadline()` tells which deadline is in force at any point.

## How to fix it

- Give the work more time if the deadline is too tight for it.
- Otherwise find the slow step: log `giong::task::remaining()` between the steps of the work, or look at the worker in `giong-mcp`. A peer that does not answer, a slow DNS lookup, or another task keeping the worker busy (one worker runs every task on its core) are the usual causes.
- Background work that must outlive the request should be started with `giong::spawn`, which does not inherit the deadline, rather than in the request's scope or task group.
- To limit the wait on one future only, without passing the deadline on to the work inside, use `giong::time::timeout` (`GIONG-E0007`).

[All error codes](README.md)
"#),
    (25, r#"# GIONG-E0025: the scope was cancelled

Raised by `giong::task::Scope::run` when `Scope::cancel` was called before the scope's body returned, once its `Cancelled` error becomes an `io::Error`. In code: `giong::error::Code::ScopeCancelled`.

## What happened

Some code called `cancel()` on the scope. Every child of the scope and the body were dropped at the next poll of `run`, which cancels their I/O. If the body had already returned its value when the scope was cancelled, `run` returns that value instead of this error.

## How to fix it

- Nothing, if the cancel was meant: match on `giong::error::code(&e) == Some(Code::ScopeCancelled)` and treat it as a normal end.
- Otherwise find the code that calls `Scope::cancel`. To end a scope because one child failed, return `Err` from that child instead: the scope then returns that error, which says more than this one.

[All error codes](README.md)
"#),
    (26, r#"# GIONG-E0026: the scope is already running

Raised by `giong::task::Scope::run`, as a panic. In code: `giong::error::Code::ScopeAlreadyRunning`.

## What happened

Two `run` futures of the same `Scope` were polled at the same time, for example both inside one `join`. A scope's children belong to one run, which polls them and decides when the scope ends, so a second concurrent run is a bug in the calling code and giong panics instead of returning an error. Running a scope again after a run has returned is fine.

## How to fix it

- Await one `run` of a scope at a time. To add work to a running scope, call `scope.spawn` from its body or from a child.
- For independent groups of work, make one `Scope` for each.

[All error codes](README.md)
"#),
    (27, r#"# GIONG-E0027: a worker was blocked

Reported by the hang guard (`Builder::hang_guard`), on stderr as one JSON line and in `Handle::hangs()`; giong-mcp's `overview` lists it under `hangs`. In code: `giong::error::Code::WorkerBlocked`. It is never returned as an error: the program keeps running.

```json
{"giong":"hang","code":"GIONG-E0027","worker":1,"blocked_ms":103,"task":"src/main.rs:40:9","cpu_ms":1,"syscall":"clock_nanosleep","fix":"a blocking call holds the worker: ...","docs":"..."}
{"giong":"hang-end","code":"GIONG-E0027","worker":1,"blocked_ms":2004,"task":"src/main.rs:40:9","cpu_ms":1}
```

## What happened

A worker stayed awake for the guard's threshold without finishing a turn of its event loop or polling another task. giong runs one thread per core and never moves a task to another thread, so while one task holds its worker, every other task and connection on that worker waits: their requests are late by as long as the stall lasts.

`task` is where the task that held the worker was spawned (`null` when the worker was between tasks, in its own code). On Linux, `cpu_ms` is the CPU time the worker's thread used during the stall and `syscall` the system call it was waiting in when the guard reported it. Together they tell the two causes apart:

- **A blocking call**: `cpu_ms` near zero, `syscall` set. `clock_nanosleep` or `nanosleep` is `std::thread::sleep`; `futex` is a `std::sync::Mutex`, `RwLock` or `Condvar`, a `std::sync::mpsc` receive, or a synchronous client waiting on a thread; `read`, `recvfrom`, `connect`, `poll` or `ppoll` is blocking network I/O (a synchronous HTTP or database client); `openat`, `read`, `pread64`, `fsync` on a file is `std::fs`. `restart_syscall` is one of the sleeps, polls or futex waits above that the kernel interrupted and resumed (after a stop, a signal without a handler, or io_uring's task work), which hides which one it was.
- **A computation without an await**: `cpu_ms` close to `blocked_ms`, no `syscall`. A long loop, a large parse or serialization, hashing a password, compressing a body.

## How to fix it

- Use giong's asynchronous form of a blocking call: `giong::time::sleep`, `giong::fs`, `giong::sync` channels, `giong::net`, and giong's HTTP, PostgreSQL, MySQL and Redis clients.
- Run a blocking call that has no asynchronous form with `giong::spawn_blocking(move || ...)`, and await its handle.
- Run a computation with `giong::spawn_compute(move || ...)`, which runs it on the compute lane at a lower priority than the workers; or, for a loop that must stay on the worker, call `giong::yield_now().await` every few hundred microseconds of work.
- When `task` names a line inside giong-http (`giong-http/src/server.rs`), the stall is in one of the request handlers that server runs: look for the calls above in the handlers and in the code they call. giong-mcp's `slow_requests` names the route when request tracing is on.
- When `task` is `null`, look for a slow `Drop` (a large structure freed at once, a blocking close) in the state of the tasks on that worker.
- A stall shorter than the threshold is not reported. Lower the threshold to find shorter ones, but not below a few milliseconds above what the machine's scheduler may leave a thread off its CPU (10 ms is the least it takes).

[All error codes](README.md)
"#),
    (28, r#"# GIONG-E0028: the system ran out of network buffers

Raised by `TcpStream` and `UnixStream` writes and connects (giong-tls streams included) on macOS. In code: `giong::error::Code::NetworkBuffersExhausted`. The error kind is `OutOfMemory`, and the kernel's `ENOBUFS` is the `source()`, so `raw_os_error()` stays reachable.

## What happened

When macOS has no network buffer for a send or a connect, the call fails at once with `ENOBUFS`, even though the socket itself has room. Linux makes the sender wait instead, so the same program sees no error there. Sockets that hold much data nobody reads bring it on; some virtual machines, such as GitHub's macOS runners, also get it in short bursts with buffers far from any limit.

giong makes macOS behave like Linux for a while: a stream write or connect that gets `ENOBUFS` is tried again after 1 ms, then 2, 4, 8, 16 and every 32 ms (each step varied by up to a quarter), and fails with this code only when buffers have stayed short for 2 seconds. The worker runs its other tasks in the meantime. A `time::timeout` shorter than that ends the wait first, with its own error, and dropping the future cancels it with nothing sent. A connect whose socket could not be made for want of buffers (`socket(2)` fails with `ENOBUFS` too) makes it again, and one whose handshake the shortage broke is tried again on a new socket, within the same 2 seconds.

A write hands macOS at most 64 KiB per call. macOS copies a longer send into 64 KiB chains of buffers and passes each on before it builds the next, so a send that runs out of buffers part-way fails with `ENOBUFS` although its first chains are queued; tried again from its start, those bytes went out twice ([#945](https://github.com/giong-run/Giong/issues/945)). A send of one chain is queued whole or not at all, so trying it again is safe. With `sysctl kern.ipc.sosendminchain` set to 0 (not the default) every buffer is a chain of its own, and a write that meets `ENOBUFS` fails with this code at once instead of waiting.

Calls that wait, then raise this code: `TcpStream` and `UnixStream` connects (including making their socket), writes and `send_file`, and giong-tls sends.

Calls that return the kernel's `ENOBUFS` as it is, with no code, as on Linux:

- datagram sends (`UdpSocket`), since a datagram may be dropped;
- accepts (`TcpListener::accept`, `UnixListener::accept`); try again after a short pause, as the giong-http server does;
- setup calls: the `bind` functions of `TcpListener`, `UdpSocket` and `UnixListener`, and `UnixStream::pair`.

## How to fix it

- Read from every connection promptly, and close the ones you no longer read from: each socket holds up to its receive buffer (`SO_RCVBUF`) of unread data.
- Cap the number of connections that can hold unread data at once (a semaphore around the work, or a lower connection limit on the server).
- Lower `SO_RCVBUF` and `SO_SNDBUF` if the program raised them.
- `netstat -m` shows how many requests for network buffers were denied. If the error comes with little in use, treat it as transient: try the operation again later, or on a new connection.

[All error codes](README.md)
"#),
    (29, r#"# GIONG-E0029: a task was stuck waiting for a lock

Reported by the wait guard (`Builder::wait_guard`), on stderr as one JSON line and in `Handle::stuck_waits()`; giong-mcp's `overview` lists it under `stuck_waits`. In code: `giong::error::Code::WaitStuck`. It is never returned as an error: the program keeps running.

```json
{"giong":"stuck-wait","code":"GIONG-E0029","cause":"not-polled","on":"Mutex::lock","waited_ms":5003,"worker":0,"task":"src/main.rs:40:9","waiters":1,"value":"my_app::Cache","holder":{"worker":0,"task":"src/main.rs:40:9","same_task":true},"fix":"...","docs":"..."}
{"giong":"stuck-wait-end","code":"GIONG-E0029","cause":"not-polled","on":"Mutex::lock","waited_ms":9120,"worker":0,"task":"src/main.rs:40:9"}
```

## What happened

A task has waited for the guard's threshold or longer for something in `giong::sync`: a `Mutex`, an `RwLock`, a `Semaphore` permit, or room in a bounded `mpsc` channel. `task` is where the task that has waited longest was spawned (for `own-task` and `circle`, the one that waits for itself), `on` the call it waits in, `value` the type the lock guards, and `waiters` how many tasks waited there when the line was written. `holder` is the task that took what they wait for, where that is known: not for an `RwLock` held by a guard, nor for a mutex taken outside a worker of this runtime, or one whose waiting futures their tasks no longer poll. A guard of `lock_owned`, or of a lock in a `static`, may have been given to another task since. A `task` of `null` is a task that has ended, or one whose worker did not answer.

`cause` says why the wait does not end. The first three seldom end by themselves, and are reported in place of the others as soon as they are seen:

- **`not-polled`**: the lock, the permit or the free slot was handed to a future that its task keeps but no longer polls (a *futurelock*). `holder` is that task, often the one that waits (`same_task`). It ends only if the task returns to that future or drops it.
- **`own-task`**: the task waits for a mutex it took itself.
- **`circle`**: tasks took a mutex each, and each waits for one another of them took.
- **`held`**: the lock has been held all this time: by another task, or by this one with an `RwLock` guard or the guard of `lock_owned`.
- **`busy`**: the lock changes hands, but the queue for it is long.

The guard knows tasks, not the branches of one. Under `join!`, in a `giong::task::Scope` or in a `FuturesUnordered`, one branch can hold the mutex another waits for (`own-task`, or a link of a `circle`) and still let it go.

A long wait for a permit or for room in a channel is ordinary (idle workers waiting for jobs, a slow receiver), so for those only `not-polled` is reported.

## How to fix it

- **`not-polled`**: look for a future that is started and then left while the task awaits something else. The usual one is a `select!` that polls `&mut future` and whose other arm awaits the same lock:

  ```rust,ignore
  let mut first = pin!(update(&lock)); // waits for the lock
  select! {
      _ = &mut first => {}
      _ = giong::time::sleep(d) => update(&lock).await, // `first` is next in line, and nobody polls it
  }
  ```

  Drop the future before awaiting anything else (`tokio::select!` does that with a future it is given by value), or give it a task of its own: `let mut first = giong::spawn(update(lock.clone()))`. The same happens to a `send` on a full bounded channel, and to futures kept in a `FuturesUnordered` or a stream while the loop's body awaits.
- **`own-task`**: drop the first guard before locking again, or pass the guard to the function that needs it. If the task gave the guard to another task, that task has the lock: treat it as `held`. Under `join!` or in a `Scope`, the branches are one task: a guard one branch keeps across a long await stops the others.
- **`circle`**: take the locks in the same order everywhere, or drop the first before waiting for the second.
- **`held`**: the holder awaits something slow with the guard alive. Copy out what it needs and drop the guard before that await. An `RwLock` has no upgrade: a task that keeps its read guard and awaits `write()` waits for itself.
- **`busy`**: hold the lock for less time, or split what it guards (a lock per key, one copy per worker).
- A program that means to hold a lock for longer than the threshold is reported as `held`: raise the threshold above that time.

[All error codes](README.md)
"#),
    (40, r#"# GIONG-E0040: the recording could not be written

In code: `giong::error::Code::RecordFailed`.

Raised by a runtime started with `Builder::record` or `GIONG_RECORD` (feature `unstable-record`) when it cannot create the recording's directory or file, as an error from `Builder::build`, `Builder::block_on` or `Runtime::run`. A write that fails once the runtime runs (the disk filled up) does not stop the service: it is printed once on standard error with this code when the worker ends.

## What happened

Each worker writes `<dir>/worker-<index>.giongrec`. The directory could not be created, the file could not be created, or writing it failed; the message has the operating system's error.

## How to fix it

- Point `GIONG_RECORD` (or `Builder::record`) at a directory the process may create and write.
- Leave room on the disk: a recording holds every byte the service receives.
- Under a sandbox, allow writes to that directory.

[All error codes](README.md)
"#),
    (41, r#"# GIONG-E0041: not a recording giong can read

In code: `giong::error::Code::RecordingInvalid`.

Raised by `Builder::replay`, `GIONG_REPLAY` and `giong::record::Recording::open` (feature `unstable-record`) when the file is not a recording, is damaged in its middle, or was written in a version of the format this giong does not read.

## What happened

A recording starts with `GIONGREC` and a format version, then a list of events. The message says which byte did not fit. A recording whose process died while writing ends with a torn event: that is not this error, the events before it are read.

## How to fix it

- Pass the `worker-<index>.giongrec` file that recording wrote, unchanged.
- Read it with the same giong version that wrote it: the format may change between releases while the feature is unstable.

[All error codes](README.md)
"#),
    (42, r#"# GIONG-E0042: the replay diverged from the recording

In code: `giong::error::Code::ReplayDiverged`.

Raised during a replay (`Builder::replay`, `GIONG_REPLAY`, feature `unstable-record`), as a panic.

## What happened

Replay answers each request the program makes (start an operation, poll a task, read the clock) with what the recording holds at that point. Here the program asked for something else: the message names the event, what the program asked for, and the events before it. From there on the run is no longer the recorded one, so replay stops.

## How to fix it

- Replay with the same binary that recorded, with the same files, environment and arguments.
- Read the time through giong (`giong::time`), not `std::time::Instant::now`, and draw randomness from inputs that are recorded; both make a run differ otherwise.
- Code that shares memory with other threads, or makes system calls itself (`getpeername`, `fstat`), can also make the run differ: replay cannot see those.

[All error codes](README.md)
"#),
    (43, r#"# GIONG-E0043: replay cannot recreate this recording

In code: `giong::error::Code::ReplayUnsupported`.

Raised during a replay (feature `unstable-record`), as a panic, or by the runtime's start when replay is asked for on Windows.

## What happened

Replay recreates what one worker does on its own. The recording holds something that came from elsewhere: work another thread sent to this worker (`Handle::spawn_on`, `Handle::spawn_balanced`), whose future replay does not have.

## How to fix it

- Record a runtime whose workers do not send work to each other, or replay a worker that received none.
- On Windows, record and replay are not available yet: use Linux or macOS.

[All error codes](README.md)
"#),
    (44, r#"# GIONG-E0044: replay reached the end of the recording

In code: `giong::error::Code::ReplayEnded`.

Raised during a replay (feature `unstable-record`), as a panic.

## What happened

The program asked for its next event and the recording has none: everything before was replayed exactly as recorded. The recorded process stopped there: it crashed, was killed, or was still running when the file was copied; or recording stopped early because the disk could not keep up (the message says which).

## How to fix it

- This is where the recorded run stopped: the program's state here is the recorded one's. Set a breakpoint, or install a panic hook that prints what you need, to look at it.
- To replay further, record for longer, or on a faster disk.

[All error codes](README.md)
"#),
    (50, r#"# GIONG-E0050: the sandbox cannot be applied here

Raised by the runtime when it starts (`Runtime::run`, `Builder::block_on`) with `Builder::sandbox(Sandbox::require())`. In code: `giong::error::Code::SandboxUnavailable`. The error's kind is `Unsupported`.

## What happened

`Sandbox::require()` asks for every layer of the sandbox, and this kernel or platform lacks at least one, so the runtime did not start: no task ran. The message names each missing layer and what the kernel said. The layers (see the `giong::sandbox` module documentation):

- **`RingRestrictions`**: each worker's io_uring ring is limited to the operations giong submits (`IORING_REGISTER_RESTRICTIONS`, every kernel giong's io_uring driver runs on). Missing only if the kernel refused the registration, which no known kernel does, or if the process was started by one that was restricted already and the kernel refused the filters that narrow its rings (see `TaskRestrictions`). A worker on the epoll driver has no ring and does not need it.
- **`TaskRestrictions`**: every ring a covered thread creates later is limited the same way. Needs Linux 7.0 (per-task io_uring restrictions). Without it, a compromised process could create a ring of its own that is not restricted, so `require` refuses to start. A process started by one that was restricted already keeps those restrictions and cannot replace them: filters then narrow them to this sandbox, on its new rings and on its workers', which needs `CONFIG_IO_URING_BPF` as below.
- **`OpenFilters`**: for `FileAccess::ReadOnly` only, classic BPF filters refuse opens for writing in the kernel. Needs Linux 7.0 built with `CONFIG_IO_URING_BPF` (Ubuntu's and Fedora's kernels are).
- On macOS and Windows there is no io_uring, so no layer can be applied.

## How to fix it

- Run on a kernel that has the layers: Linux 7.0 or newer.
- Or use `Sandbox::best_effort()`: it applies the layers this kernel has, says once on stderr which it could not, and `giong::sandbox::report()` tells what each worker got.
- For `OpenFilters` only: `FileAccess::ReadWrite` needs no filter (opens are allowed or refused whole), at the cost of allowing writes.

[All error codes](README.md)
"#),
    (51, r#"# GIONG-E0051: the sandbox refused the operation

Raised by `giong::fs` (`File::open`, `File::create`, `OpenOptions::open`, `read`, `write`, `metadata`, `symlink_metadata`, `read_dir`, `remove_file`, `remove_dir`, `create_dir`, `rename`, `Root::new` and the `Root` methods) inside a runtime started with `Builder::sandbox`. In code: `giong::error::Code::SandboxDenied`. The error's kind is `PermissionDenied`.

## What happened

The runtime's sandbox allows operations by path only as far as its `FileAccess` says, and this one needs more:

- `FileAccess::None` (the default of every `Sandbox`): no operation by path at all.
- `FileAccess::ReadOnly`: opening for reading and reading metadata; not opening for writing, creating or truncating, removing, renaming or creating directories.
- `FileAccess::ReadWrite`: every operation by path.

giong refused it before asking the kernel, so nothing was opened, created or changed. The message names the operation, the path and the `FileAccess` that would allow it. Operations on files that are already open (reading, writing, `sync_all`, `metadata` of an open `File`) are not limited, except that after `giong::sandbox::seal()` the kernel answers `EPERM` to a change of an open file's mode, owner, times or extended attributes without `FileAccess::ReadWrite`.

Where the kernel has the sandbox's layers, it refuses the same operations submitted to io_uring by anything else in the process, with `EACCES` (see `giong::sandbox`).

## How to fix it

- If the service needs this operation, allow it: `Sandbox::best_effort().files(FileAccess::ReadOnly)` (or `ReadWrite`) on `Builder::sandbox`. To find everything a service needs, run it once with `Sandbox::audit()`: nothing is refused, and each operation that would be is logged once on stderr as a JSON line with the path.
- Open what the service needs before the runtime starts (configuration, certificates), and keep the narrower sandbox.
- If the operation should not happen, find what asked for the path: this is the sandbox doing its job.

[All error codes](README.md)
"#),
    (52, r#"# GIONG-E0052: another sandbox is already applied

Raised by the runtime when it starts (`Runtime::run`, `Builder::block_on`) with `Builder::sandbox(Sandbox::require())`. In code: `giong::error::Code::SandboxConflict`. The error's kind is `InvalidInput`.

## What happened

Another runtime of this process already started with a sandbox that allows a different `FileAccess`, and restricted its threads with it. The kernel keeps the first per-task io_uring restriction a thread gets, for the life of the thread, and threads started from a restricted thread inherit it, so this runtime's threads could not be given its own. With `Sandbox::require()` the runtime does not start; with `Sandbox::best_effort()` it starts, and `giong::sandbox::report()` shows `TaskRestrictions` as unavailable.

## How to fix it

- Give every runtime of the process the same `Sandbox` (the widest `FileAccess` any of them needs).
- Or start the runtime that needs a different sandbox in a process of its own.

[All error codes](README.md)
"#),
    (53, r#"# GIONG-E0053: the grant refused the effect

Raised when work that runs under a capability grant (`Grant::scope`, feature `unstable-grants`) asks giong for an effect the grant does not allow: networking (resolving a name; connecting, binding and sending with TCP, UDP and Unix sockets; taking inherited sockets), files and directories, starting a process, and the sandbox of the process (`sandbox::seal`, `Builder::effects`). The companion crates raise it for effects of their own (giong-http's client for every request, giong-quic for a connection, a certificate file named in a database URL), and `giong::grant::check` for any effect it is asked about. In code: `giong::error::Code::GrantDenied`. The error's kind is `PermissionDenied`.

## What happened

The work that asked for the effect runs under a `Grant`, or in a task started from such work, and the grant does not allow it. giong refused it before anything happened: no name was resolved, no socket connected, no file opened, no process started. The message names the grant (its label), the effect and the target, and what the grant allows or why giong refused the effect anyway. A target is in double quotes if it has a space, a double quote, a backtick or anything but visible ASCII in it: whatever stands there somebody may have sent, and it is no part of the message.

Every grant in force must allow an effect: a grant inside another can only narrow what the outer one allows.

A granted host name does not lead everywhere, since whoever answers for it in DNS chooses where:

- To an address of a private network (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10`, `fc00::/7`, `fec0::/10`) it leads only if it was granted with `connect_private`, or if a rule names that address or a range around it.
- To a special address it does not lead at all: loopback, link-local (such as `169.254.169.254`, the cloud metadata service), multicast and reserved addresses, and clouds' metadata services that giong knows at other addresses. Only a rule that names the one address, with that port, gives it, or for loopback the host `localhost`. A range does not.

Of several answers those that are allowed are used, and the name is refused when there is none. That is how DNS rebinding and server-side request forgery are stopped. An IPv6 address that stands for an IPv4 one (NAT64, 6to4) is judged by that.

A request that giong-http sends through a proxy needs a rule for the host it asks for as well as the one for the proxy.

Some things are refused whatever the rules say, or although a rule names the target:

- **A path through a symbolic link** (in this version also one that stays inside the granted directory), and one that leaves the directory with `..`.
- **Removing or renaming the granted directory itself**, which changes the directory it is in.
- **Creating a file with the set-user-ID or set-group-ID bit** in its mode.
- **A command that sets a variable to a new value**, `PATH` and `LD_PRELOAD` like any other: it could make the granted program run something else. It may leave variables out.
- **A program without a path**, which would be looked up in `PATH`.
- **An abstract address of a Unix socket.**
- **On Windows every path**, as no rule for files or Unix sockets is taken there yet ([GIONG-E0059](E0059.md)).

A grant holds the directory of a rule open, and covers no other that takes its place: in this version giong's functions go on in the old one, wherever that is now. Two grants in force that hold different directories for one path, since it was replaced after the first was built, give nothing there.

`giong::grant::check` asks more of a path than giong's own functions do, since it does not open it: it is absolute, has no `..` in it, and the directory that a rule names is still the one that was there when the grant was built.

A grant that is built under another one cannot name a directory or a program that the outer one does not allow: `build` fails with this code, and does not say whether it exists.

The error of a companion crate carries this code where a grant is behind it (`giong::error::code`, `giong_code()`), and is not transient: trying again gives the same. `giong::grant::is_refusal` says so of any error, however it was wrapped, as long as it passes on its source.

- giong-web answers it with `500`.
- A gRPC call of giong-grpc fails with the status `INTERNAL`, and `Status::error_code()` is this code. It is not `UNAVAILABLE`, which asks for another try, nor `PERMISSION_DENIED`, which is about the rights of the caller.
- A step of a giong-durable workflow that fails with it is not tried again. What a step or a workflow failed with is kept in the journal as text, so `is_refusal` does not find a grant in it: ask inside the step.

A process has one sandbox, and the first to ask for it chooses it. So sealing it, and giving a runtime the first effect manifest of the process, are refused with this code whatever the grant allows.

## How to fix it

- If the work needs this effect, add the rule the message suggests where the grant is built, and to every grant around it. It is written as a line of the text that `GrantBuilder::rules` reads: `connect host:port`, `connect_private host:port`, `connect_unix /run/app.sock`, `listen 127.0.0.1:8080`, `files /srv/docs read-only` (or `read-write`), `run /usr/bin/convert`. In code it is the method of that name: `.connect("host:port")`, `.files("/srv/docs", Access::ReadOnly)`.
- If the message says that a name leads into a private network, and the name is one of yours, write `connect_private` in the place of `connect` for it. If the name is not yours, somebody has pointed it at a host inside.
- Give the rule as the program writes the target: `localhost:5432` is no rule for `127.0.0.1:5432`, nor the other way round, and `listen("0.0.0.0:8080")` does not allow listening on `127.0.0.1:8080`. (An address that a granted name led to is allowed for a while after the lookup, to all work under that grant. Do not count on it: whether it was looked up depends on what ran before.)
- For a path through a link, use the path it leads to (`std::fs::canonicalize`, outside the grant), and grant that directory if it is another one. Where the files themselves are links (a ConfigMap volume of Kubernetes, `/etc/ssl/certs`), open them outside the grant and hand them in.
- For a program, grant and start it by its absolute path, and set its variables for the whole service, or start it from code outside the grant.
- Seal the process outside every grant, and start the first runtime with `Builder::effects` there (feature `unstable-grants`).
- To find every rule a piece of work needs, build its grant with `.audit()` and run it once: nothing is refused, and each rule that is missing is one JSON line on stderr, `{"giong":"grant-audit","grant":"..","rule":"connect db.internal:5432","for":"resolve db.internal:5432"}`, with what needed it first. Where no rule would do, `rule` is `null` and `why` has the reason. With the feature `unstable-grants`, the same is in `giong::grant::decisions()`.
- **Read a rule before you add it.** It says what the work tried, which its input may have chosen, and not what the work needs.
- If the effect should not happen, find what asked for it: this is the grant doing its job (a prompt-injected tool, a request parameter steering a fetch, a dependency calling home).

How grants are put to use in a service: [grants](../guides/grants.md).

[All error codes](README.md)
"#),
    (54, r#"# GIONG-E0054: the grant refused the secret

Raised by `giong::grant::secret` and `SecretRef::reveal_to` (feature `unstable-grants`). In code: `giong::error::Code::SecretDenied`. The error's kind is `PermissionDenied`.

## What happened

Secrets reach work only through a capability grant, bound to destinations: `Grant::builder(..).secret(&secret, "api.example.com:443")`. One of these happened, and the secret was not revealed:

- the secret was asked for outside any grant, or a grant in force has no secret of that name (a grant inside another can use only the secrets both have);
- it was to be written to a connection whose destination it is not bound to;
- the connection was not made by giong by host name inside a grant (a stream made from an address, or from the standard library), so where it goes is not known;
- giong-http's client was to send it in a header of a request that goes through a proxy, or whose `Host` header names another host than the one it connects to.

## How to fix it

- If the destination should get the secret, bind it where the grant is built: `.secret(&secret, "host:port")` (several calls bind several destinations).
- Connect by name under the grant (`TcpStream::connect("host:port")` or a giong client) and pass that connection to `reveal_to`.
- If the request should not go there, find what sent it: a request carrying a key to an unexpected host is what this check exists to stop.

[All error codes](README.md)
"#),
    (55, r#"# GIONG-E0055: the hand-over receiver was refused

Raised by a giong-http server with `Server::handoff_path` (feature `unstable-handoff`, Linux) at its shutdown, when it checks the process it would hand its connections to. In code: `giong::error::Code::HandoffRefused`. The error's kind is `PermissionDenied`. The server prints it on stderr and counts it in `giong_http::handoff_stats()`; the shutdown goes on.

## What happened

A connection's hand-over state carries its TLS traffic keys, so before sending anything the old process checks the process that bound the hand-over path, through the kernel's record of the connected socket (`SO_PEERCRED`, then a pidfd, so that a reused process id cannot pass). One check failed, and nothing was sent:

- the process runs as another effective user than this one;
- it runs another executable file than this one (compared by device and inode of `/proc/<pid>/exe`), and `Server::handoff_allow_exe` does not name its file;
- it exited while it was being checked;
- it could not be checked: the kernel is older than Linux 5.3, or a seccomp profile (or a tool such as valgrind) refuses `pidfd_open` or `pidfd_send_signal`. The message names the call and its error.

On the receiving side, a process refuses a hand-over from another user with the same code.

The connections close as at any shutdown, and their clients connect again to the new process.

## How to fix it

- If the deploy installs the new build at another path than the running one (a versioned directory, a new store path), name the new executable in the old process: `Server::new().handoff_path(path).handoff_allow_exe("/srv/app/current/app")`. The check compares the file the path leads to when the old process shuts down, so a symlink that the deploy switches before stopping the old process works.
- Run both processes as the same user.
- If the message names a system call, allow `pidfd_open`, `pidfd_send_signal` and `getsockopt` in the service's seccomp profile, or run on Linux 5.3 or later.
- If neither applies, find what bound the hand-over path: keep it in a directory only the service's user can write (such as `$RUNTIME_DIRECTORY` under systemd).

[All error codes](README.md)
"#),
    (56, r#"# GIONG-E0056: the hand-over format is not understood

Raised by a giong-http server with `Server::handoff_path` (feature `unstable-handoff`, Linux) when it takes up connections an older process hands it. In code: `giong::error::Code::HandoffFormat`. The error's kind is `InvalidData`. The server prints it on stderr and counts it in `giong_http::handoff_stats()`.

## What happened

The older process sent a batch this build cannot read, and none of its connections were taken up:

- it was written in another version of the hand-over format, by a giong-http release that writes another one;
- its connections are of another kind than this accept loop serves: plain TCP to a `serve_tls` loop or TLS to a `serve` loop;
- it was malformed: a header missing, a length past the end, fewer descriptors than connections, or a batch over 32 MiB.

The old process gets no acknowledgement for the batch, and closes those connections (they are never served by both processes); their clients connect again.

## How to fix it

- Deploy builds whose giong-http writes the same hand-over format: the version is in the message. A deploy across a format change drops connections once, as a deploy without hand-over does.
- Give the old and the new process the same listeners in the same order, so that each accept loop hands its connections to one that serves the same kind. Give each listener of a service a hand-over path of its own, such as HTTP and HTTPS: servers of one kind that share a path take up each other's connections, without an error.
- A malformed batch from a process of the same build is a bug in giong: report it with the message.

[All error codes](README.md)
"#),
    (57, r#"# GIONG-E0057: the hand-over broke half way

Raised by a giong-http server with `Server::handoff_path` (feature `unstable-handoff`, Linux), on either side of a hand-over. In code: `giong::error::Code::HandoffBroken`. The error's kind is `BrokenPipe`. The server prints it on stderr and counts it in `giong_http::handoff_stats()`; the shutdown goes on.

## What happened

The old process sends its connections in batches and waits for the new process to acknowledge each batch once its connections run there. Before every batch was acknowledged the hand-over stopped:

- the new process closed the hand-over socket, exited or was killed;
- it acknowledged another number of connections than the batch held;
- on the receiving side, the old process closed the socket in the middle of a batch.

Connections of a batch that was not acknowledged are closed by the old process; the new process may have taken some of them up, so a client of one of those connections may see it close. A connection is never served by both processes. Batches acknowledged before the break are served by the new process as usual.

## How to fix it

- Stop the old process only once the new one is ready: the new process binds the hand-over path when its server starts, and must keep running while the old one hands over (about 10 to 70 ms for 5,000 connections).
- Look at the new process's stderr for why it closed the socket (another error code, or a crash).
- If the runtime's shutdown grace (`Builder::shutdown_grace`) is shorter than the hand-over, raise it.

[All error codes](README.md)
"#),
    (58, r#"# GIONG-E0058: a connection's hand-over state is not usable

Raised by giong-tls `TlsStream::attach` when a giong-http server with `Server::handoff_path` (feature `unstable-handoff`, Linux) takes up a TLS connection from an older process. In code: `giong::error::Code::HandoffState`. The error's kind is `InvalidData`. The server counts it in `giong_http::handoff_stats()` and closes that connection; the others of the batch go on.

## What happened

The record state that came with the connection (its keys, sequence numbers, suite, and the bytes received and not read yet) could not be rebuilt:

- it was cut short, or longer than it says;
- it was written in another version of the state format;
- it names a cipher suite or a side (client or server) this build does not have;
- the bytes received with it do not open with its keys.

The client of that connection sees it close and connects again.

## How to fix it

- Deploy builds of giong-tls that write the same state format: the version is in the message.
- Build the old and the new process with the same TLS features (a suite one has and the other lacks cannot be rebuilt).
- A state from a process of the same build that does not rebuild is a bug in giong: report it with the message.

[All error codes](README.md)
"#),
    (59, r#"# GIONG-E0059: a rule of the grant is not valid

Raised by `GrantBuilder::build` (`giong::grant`, feature `unstable-grants`), before any work runs under the grant. In code: `giong::error::Code::GrantInvalid`. The error's kind is `InvalidInput`.

## What happened

A rule of the grant, given to a method of the builder or as a line of a text (`GrantBuilder::rules`), is one that giong does not take: it is malformed, it could never match, or it would allow something else than it says. No grant was made. Nothing is skipped and nothing is guessed at, so that a rule never allows less, or more, than whoever reads it thinks.

The message has the label of the grant, the number of the line if the rule was in a text, the rule, one reason, and what to write in its place:

```text
GIONG-E0059: grant "plugin:docs": line 3, `connect 10.0.0.7/8:5432`: 10.0.0.7/8 says one address and a range. Fix: write `connect 10.0.0.7:5432` for the address, or `connect 10.0.0.0/8:5432` for the range.
```

One such rule is named. There may be others.

## How to fix it

Write what the message says. The rules, one a line in a text, or as the argument of the method with the same name:

| Rule | What it takes |
|---|---|
| `connect api.example.com:443` | a host with a port, or `*` for any port. `*.example.com:443` is every name beneath `example.com`. Also an address, `10.0.0.7:5432` or `[2001:db8::1]:443`, and a range, `10.0.0.0/8:5432` or `[fd00::/8]:443` |
| `connect_private db.internal:5432` | a name that may lead into a private network. No address |
| `connect_unix /run/app.sock` | the path of a Unix socket, which need not be there yet |
| `listen 0.0.0.0:8080` | one IP address with a port, or 0 for any free port. No name, and no `*` |
| `files /srv/docs read-only` | a directory that exists, and `read-only` or `read-write` |
| `run /usr/bin/convert` | the path of a program that exists, without arguments |

- **A port** is a number from 1 to 65535, without a sign or a zero before it.
- **A range** has nothing after its prefix (`10.0.0.0/8`, not `10.0.0.7/8`). It cannot hold loopback, link-local, multicast or reserved addresses: name the one address (`connect 127.0.0.1:5432`), or the host `localhost`. So there is none for every address, and there is no rule for every host: name the hosts.
- **An IPv6 address** is in brackets. An IPv4 one is written as such, not as `::ffff:10.0.0.7`.
- **A path** has one spelling: absolute, without an empty name, `.` or `..`, and without a slash at its end. `base.join(name)` with an empty `name` ends with a slash: check the name first, or the rule would be for all of `base`. There is no `~` and no variable.
- **A link** in the path of `files` or `connect_unix` is refused: write where it leads, which the message says (`/run/app.sock` for `/var/run/app.sock`, `/srv/app/releases/42` for `/srv/app/current`), and use that path in the work too. Under another grant the message does not say it. On the way to a program links are fine.
- **A file** is no directory: open it outside the grant and give the work the `File`, or grant the directory it is in, with everything in that.
- **Files of the kernel** are in no grant: `/`, `/proc`, `/sys`, `/dev` (but `/dev/shm`), and a directory on such a file system, or with one mounted in it (proc, sysfs, cgroups, the devices, message queues and others). They give the memory and the environment of this process, the disks, and the settings of the machine. Open the one file outside the grant.
- **On Windows** no rule for `files` or `connect_unix` is taken yet: the tests that try to get around one have not run there. Open the file, or connect, outside the grant, and give the work the `File` or the `UnixStream`.
- **Less beneath more** takes nothing away: `files /srv/docs/keys read-only` beside `files /srv/docs read-write`. Leave the line out, or grant the directories of `/srv/docs` one by one. The message names all such lines.
- **A socket or a program** beneath a read-write directory of the same grant is one that the work can replace with its own. Keep it in a directory that the work cannot write to.
- **A program** is a path: `run wc` would be looked up in `PATH`, which can change. The message has the path that it leads to now. And the path leads to the same file each time: not through `/proc`, `/sys` or `/dev`, also not by a link, as `/proc/self/fd/7` is what the work has open there. For the program that is running, take what `std::env::current_exe()` gives.
- **In a text** a path with a space, `#`, a quote or a backslash in it is in double quotes: `files "/srv/my docs" read-only`. In quotes `\\` is a backslash and `\"` a quote. All that is not visible ASCII is written as its bytes, `\xNN`: `"/srv/caf\xc3\xa9"`. `#` at the start of a line or after a space begins a comment, which may be in any language. Control characters, and characters that change the order in which a line is shown, are refused in comments too: someone may have put them there so that you read another rule than giong does.
- **A word far off to the right** is refused, since who looks at the line may not see it: at most 16 columns before a word, a tab counting 8. The message has the line to write. Before a comment there may be more.
- **A first word that giong does not know** may be a rule of a newer version: update giong. The label, audit mode and secrets are not in a text: set them where the grant is built.
- **More than 1024 rules** are refused: name the directory that the others are in, a range of addresses, or `*.` and the end of the names; or give each piece of the work a grant of its own. A rule that is given twice counts twice here.
- **A label** is not empty, and has no control character in it, nor one that breaks a line or changes the order in which it is shown.

`giong sandbox check` reads the same text, and answers a line that is no rule with [GIONG-E5028](E5028.md).

How grants are put to use in a service: [grants](../guides/grants.md).

[All error codes](README.md)
"#),
    (60, r#"# GIONG-E0060: a file is already at the Unix socket path

Raised by `UnixListener::bind` on Windows. In code: `giong::error::Code::UnixSocketInUse`. The error kind is `AddrInUse`, and Winsock's `WSAEADDRINUSE` is the `source()`.

## What happened

A Unix domain socket that listens is a file at its path. When the listener closes, the file stays, on Windows as on Unix, and a second bind to the same path fails while it is there. giong does not remove the file for you: another server may still be listening on it, and taking its path would leave that server unreachable.

## How to fix it

- If no server listens on the path any more (an earlier run of the same program, say), remove the file with `std::fs::remove_file` and bind again. A service usually does this at start-up, after making sure no other copy of itself runs.
- Otherwise pick another path, or stop the server that holds it.

[All error codes](README.md)
"#),
    (61, r#"# GIONG-E0061: Unix socket path too long

Raised by `UnixListener::bind` and `UnixStream::connect` on Windows. In code: `giong::error::Code::UnixPathTooLong`. The error kind is `InvalidInput`.

## What happened

Winsock keeps the path of a Unix domain socket in a fixed field of 108 bytes, in UTF-8 and ending with a NUL, so a path may be at most 107 bytes long. Characters outside ASCII take two to four bytes each. The path is not shortened for you, since a shorter path names another socket.

## How to fix it

- Use a shorter path: a relative one (it is resolved against the current directory), or a directory near the root of the drive, such as `C:\run\app.sock`.
- `UnixStream::pair` binds a short-lived socket in the temporary directory (`std::env::temp_dir()`); if that directory's path is very long, point the `TMP` environment variable at a shorter one.

[All error codes](README.md)
"#),
    (62, r#"# GIONG-E0062: no Unix domain sockets on this Windows

Raised by `UnixListener::bind`, `UnixStream::connect` and `UnixStream::pair` on Windows. In code: `giong::error::Code::UnixSocketsUnavailable`. The error kind is `Unsupported`, and Winsock's error (`WSAEAFNOSUPPORT` or similar) is in the message.

## What happened

Windows has had Unix domain stream sockets (`AF_UNIX`) since Windows 10 version 1803 and Windows Server 2019. On an older system, or one where the `afunix` driver is turned off, creating such a socket fails.

## How to fix it

- Run on Windows 10 version 1803 or later, or Windows Server 2019 or later, and check that `sc query afunix` shows the driver running.
- Otherwise talk over TCP on a loopback address (`127.0.0.1`) instead.

[All error codes](README.md)
"#),
    (80, r#"# GIONG-E0080: the budget is at its limit

Raised by `Budget::try_spawn`, `Budget::try_reserve` and `Budget::try_spawn_compute` in `giong::budget`, and by `giong::try_spawn_compute` inside a task of a budget. In code: `giong::error::Code::BudgetFull`. Its `io::ErrorKind` is `WouldBlock`.

## What happened

The budget (one tenant's share of the runtime) already holds as much as one of its `Limits` allows: tasks alive, bytes reserved, or compute closures queued and running; or other calls already wait for room in it. The message names the budget, the limit, what is in use and how many wait. The work was dropped without running. The waiting forms (`Budget::spawn`, `Budget::reserve`, `Budget::spawn_compute`) would have waited their turn instead.

## How to fix it

- Under overload this is the intended answer: the tenant has as much in progress as it may, so shed the request (an HTTP server answers 503 with `Retry-After`) rather than queue work for it. Other tenants are not affected.
- If the tenant's normal load needs more, raise its limits with `Budget::set_limits`.
- To wait for room instead of refusing, use the waiting form of the call, bounded with `giong::time::timeout`.
- `Budget::stats()` shows what each resource of the budget holds, its peak, and how many calls waited or were refused.

[All error codes](README.md)
"#),
    (81, r#"# GIONG-E0081: a reservation larger than the budget

Raised by `Budget::reserve` and `Budget::try_reserve` in `giong::budget`. In code: `giong::error::Code::BudgetTooSmall`. Its `io::ErrorKind` is `InvalidInput`.

## What happened

The reservation asked for more bytes than the budget's whole memory limit (`Limits::memory`). It could never be granted, however long it waited, so it failed at once instead of waiting forever.

## How to fix it

- Raise the budget's memory limit above the largest reservation its work makes (`Budget::set_limits`).
- Or reserve in parts: a request body can be reserved as it arrives, in chunks, with each chunk's reservation kept until the body is dropped.

[All error codes](README.md)
"#),
    (82, r#"# GIONG-E0082: refused near the memory limit

Sent by giong-http's servers when the runtime has a memory limit (`giong::Builder::memory_limit`) and 5% of it or less is left (the `Refuse` stage of `giong::observe::MemoryStage`). A new request gets `503 Service Unavailable` with `Retry-After: 1` and this code in its body over HTTP/1.1 (the connection stays open, unless the request's body was still to be read); over HTTP/2 its stream is reset with `REFUSED_STREAM`, over HTTP/3 with `H3_REQUEST_REJECTED`. A new connection is refused too: a plain connection gets the `503` and is closed, a TLS connection is closed before its handshake. In code: `giong::error::Code::MemoryLimitRefused`. The runtime says on stderr when it enters the stage:

```text
{"giong":"memory","code":"GIONG-E0082","stage":"refuse","was":"pause","limit":268435456,"used":256901120,"left_percent":4.3,"pressure_percent":2.1,"fix":"...","docs":"..."}
```

## What happened

The runtime reads, every few milliseconds, how much memory the process uses against its limit: in a cgroup, the cgroup's use less its inactive page cache (its working set, which container runtimes go by); for a limit given in bytes, also the process's own resident memory. With 20% of the limit left it gave back the memory its workers keep for reuse, with 10% left the servers stopped reading on connections holding part of a request, and with 5% left they refuse new work, so that the process keeps serving what it has instead of being killed with all of it. Requests already admitted are served to the end. Once 7% of the limit is free again and the stage has held 100 ms, the server admits new work again, a growing share of it over one second, so that the clients refused meanwhile do not take the memory back all at once.

Nothing was done for a refused request, so it is safe to send again, even when it is not idempotent.

## How to fix it

- If the client is yours: retry after the `Retry-After` delay, preferably at another instance.
- Find what holds the memory: `giong::Handle::memory` and giong-mcp's `overview` show the limit, the use and the stage; `overview` and `tasks` show what the workers hold.
- Lower what each connection may hold: `Server::max_buffered_request_bytes`, `max_body_size`, `max_connections`, the HTTP/2 stream limits.
- If the load is legitimate: raise the limit (the container's memory, or `memory_limit`), or run more instances.

[All error codes](README.md)
"#),
    (83, r#"# GIONG-E0083: a connection closed to stay under the memory limit

Raised by giong-http's servers when the runtime has a memory limit (`giong::Builder::memory_limit`), 2% of it or less is left and use is still rising (the `Cut` stage of `giong::observe::MemoryStage`). The server closed the connection that held the most bytes of requests it was still receiving, without an answer. It does so at most every 100 ms in the whole process, and never to a connection that holds nothing. In code: `giong::error::Code::MemoryLimitCut`. Each cut is one line on stderr:

```text
giong-http: GIONG-E0083 closed the connection from 203.0.113.9:51234, which held 8388608 bytes of request data, to stay under the memory limit (2.0% left); see docs/errors/E0083.md
```

## What happened

New work was already refused (`GIONG-E0082`) and the connections holding part of a request were no longer read, and memory still grew: the requests already admitted, or the handlers serving them, kept taking more. Closing the connection that held the most request bytes gives that memory back at once. The alternative is the kernel's out-of-memory killer, which ends the process and every connection with it.

## How to fix it

- If it happens under normal load, the limit is too low for what the service holds: raise it, or lower what each connection and request may hold (`Server::max_buffered_request_bytes`, `max_body_size`, `max_connections`).
- If a handler allocates much more than its request (a large query result, a whole file in memory), stream the result instead, or bound it with a `giong::budget::Budget`.
- giong-mcp's `overview` and `tasks` show the memory and where the workers' tasks were spawned.

[All error codes](README.md)
"#),
    (84, r#"# GIONG-E0084: no cgroup memory limit to keep

Raised by `giong::Builder::build` and `Builder::block_on` when `Builder::memory_limit(0)` asks for the memory limit of the process's cgroup, and the process has none: no `memory.max` or `memory.high` (cgroup v2) or `memory.limit_in_bytes` (v1) below "no limit" on its cgroup's path. In code: `giong::error::Code::MemoryLimitUnknown`. Its `io::ErrorKind` is `InvalidInput`.

## What happened

Without a limit there is nothing to keep the process under. macOS and Windows have no cgroups, so `memory_limit(0)` always fails there; on Linux the process runs outside a container or a service manager that limits its memory.

## How to fix it

- Pass the limit in bytes: `Builder::memory_limit(512 << 20)` keeps the process's own resident memory under 512 MiB.
- Or run the process in a cgroup with a memory limit: a container's `--memory` (Docker, Podman, Kubernetes `resources.limits.memory`), or systemd's `MemoryMax=`.

[All error codes](README.md)
"#),
    (90, r#"# GIONG-E0090: IPC message too large

Raised by `giong::ipc::Sender::send`. In code: `giong::error::Code::IpcMessageTooLarge`.

## What happened

The message is longer than the channel carries. A message may take at most a quarter of the channel's capacity (the capacity of one direction, chosen by `giong::ipc::connect`), less 8 bytes for its record head, so that it always fits in the ring even when it has to start again at the beginning. `Sender::max_message` says the limit. Nothing was sent.

## How to fix it

- Connect with a larger capacity: a channel of `1 << 22` bytes (4 MiB per direction) takes messages up to 1 MiB minus 8 bytes. The listener must allow it (`IpcListener::bind`'s limit).
- Or split large payloads into several messages, or send them another way (a file, a pipe) and send a short message that names them.

[All error codes](README.md)
"#),
    (91, r#"# GIONG-E0091: IPC channel memory corrupted

Raised by `giong::ipc::Sender::send` and `giong::ipc::Receiver::recv`. In code: `giong::error::Code::IpcCorrupted`.

## What happened

The other process wrote something into the channel's shared memory that breaks its rules: a read or write position out of range, or a message length that points past the data written. giong checks every position and length it reads from shared memory, so it stopped instead of reading or writing outside the channel. The message says which value was wrong. The channel cannot be trusted any more.

Causes: the other process writes into the mapping by its own means, runs a giong version with another channel layout under the same protocol version (a bug), or is hostile.

## How to fix it

- Drop both halves and connect again.
- Check that the other process uses `giong::ipc` of the same giong version and does not touch the shared memory itself.
- If both sides are unchanged giong code, report it with both versions: it is a bug.

[All error codes](README.md)
"#),
    (92, r#"# GIONG-E0092: IPC capacity out of range

Raised by `giong::ipc::connect`, `giong::ipc::IpcListener::bind` and `IpcListener::accept`. In code: `giong::error::Code::IpcCapacity`.

## What happened

An IPC channel's capacity (the bytes of one direction's ring) must be a power of two from 4096 to 2^30 (1 GiB), and at most the limit the listener was bound with. Either the number given is not such a power of two, or the connecting process asked for more than the listener allows; the listener then refuses the channel and keeps listening. Both processes map twice the capacity plus a page, so the limit bounds the memory a client can make the listener map.

## How to fix it

- Pass a power of two, such as `1 << 20` (1 MiB per direction).
- Connect with a capacity no larger than the listener's limit, or raise the limit in `IpcListener::bind`.

[All error codes](README.md)
"#),
    (93, r#"# GIONG-E0093: IPC handshake failed

Raised by `giong::ipc::connect` and `giong::ipc::IpcListener::accept`. In code: `giong::error::Code::IpcHandshake`.

## What happened

Setting up the channel over the Unix socket failed: the other end is not a giong IPC endpoint, speaks another protocol version, sent a malformed handshake, closed the connection during it, or passed shared memory that is not sealed against resizing, has the wrong size, or wake-up descriptors that are not eventfds. On the listener, it is also raised for a process that connected and sent no handshake within 5 seconds; its connection is closed. The message says which. On the listener, only this connection is refused: it keeps accepting, and runs handshakes apart (up to 64 at once), so one slow or silent client holds up no other.

## How to fix it

- Connect `giong::ipc::connect` to a socket bound with `giong::ipc::IpcListener::bind`, not to another kind of Unix socket.
- Run the same giong version (or at least the same IPC protocol version) on both sides.
- In a server loop, go on to the next `accept()` after this error rather than returning it: it concerns one client.

[All error codes](README.md)
"#),
    (94, r#"# GIONG-E0094: IPC peer process gone

Raised by `giong::ipc::Sender::send` and `giong::ipc::Receiver::recv`. In code: `giong::error::Code::IpcPeerGone`.

## What happened

The other process of the channel closed its end of the channel's Unix socket without dropping its halves first: it exited or crashed. `recv` returns every message the other process had sent before this error. `send` fails with it once it has seen the other process go, which it checks when the channel is full and it has to wait for room: while there is room, a message to a peer that is gone is written into the ring and `send` returns `Ok`, as a write to a socket whose peer has just died can.

A peer that drops its `Sender` normally ends the channel with `Ok(None)` from `recv` instead.

## How to fix it

- Treat it like a connection reset: drop both halves and connect again once the other process is back.
- Find out why the other process ended (its logs, exit status) if it was not expected to.

[All error codes](README.md)
"#),
    (95, r#"# GIONG-E0095: IPC receiver closed

Raised by `giong::ipc::Sender::send`. In code: `giong::error::Code::IpcReceiverClosed`.

## What happened

The other side dropped its `Receiver`, so nothing reads this direction of the channel any more. The message was not sent. Messages sent before the receiver was dropped may not have been read.

## How to fix it

- Stop sending on this channel and drop the `Sender`.
- If the other side should keep reading, find out why it dropped its receiver (it finished, or an error ended its loop).

[All error codes](README.md)
"#),
    (100, r#"# GIONG-E0100: invalid address

Raised by `giong::net`, when an address is given as a string, or when a host name is given to a function that takes an IP address. In code: `giong::error::Code::InvalidAddress`.

## What happened

One of these:

- An address string is not `"host:port"`: the port is missing, is not a number from 0 to 65535, or the string is empty.
- A host name, such as `"localhost:8080"`, was given to `TcpListener::bind`, `TcpListener::bind_balanced`, `UdpSocket::bind` or `UdpSocket::connect`. These functions are not `async`, so they cannot wait for a name to be looked up without blocking the worker, and a name like `localhost` can stand for `127.0.0.1`, `::1` or both, which a server should choose itself. They take IP addresses only. `TcpStream::connect` and `lookup_host` take host names.

## How to fix it

- To connect or look a name up (`TcpStream::connect`, `lookup_host`), write the host and the port: `"localhost:8080"`, `"10.0.0.5:5432"`, `"[::1]:443"` (brackets around an IPv6 address).
- To listen, write the IP address: `"127.0.0.1:8080"` for this machine only, `"0.0.0.0:8080"` for every IPv4 interface, `"[::]:8080"` for IPv6.
- To bind or connect a UDP socket to a name, resolve it first: `giong::net::lookup_host("example.com:53").await?` gives the addresses to pass.
- A URL is not an address: take the host and the port out of it first.

[All error codes](README.md)
"#),
    (101, r#"# GIONG-E0101: invalid host name

Raised by `giong::net` name resolution. In code: `giong::error::Code::InvalidHostName`.

## What happened

A host name has characters or a shape that DNS does not allow, so it was refused before any query was sent.

## How to fix it

- A name is labels of letters, digits, `-` and `_`, separated by dots; each label is 1 to 63 characters, the whole name at most 253.
- Spaces, empty labels (`a..b`) and non-ASCII characters are not allowed; an internationalized name must be given in its `xn--` form.

[All error codes](README.md)
"#),
    (102, r#"# GIONG-E0102: host not found

Raised by `giong::net` name resolution (`TcpStream::connect`, `lookup_host`, `Resolver`). In code: `giong::error::Code::HostNotFound`.

## What happened

The name has no address. giong looked in `/etc/hosts`, then asked the DNS servers in `/etc/resolv.conf` (with its `search` domains), and they answered that the name does not exist or has no `A` or `AAAA` record.

## How to fix it

- Check the spelling of the name.
- Check `/etc/hosts` and `/etc/resolv.conf`; in a container, check that it is attached to the network where the name is defined (a Docker Compose service; a Kubernetes Service in another namespace needs the namespace in its name).
- `getent hosts <name>` shows what the system resolver finds, for comparison.

[All error codes](README.md)
"#),
    (103, r#"# GIONG-E0103: no address to use

Raised by `giong::net` connect and bind. In code: `giong::error::Code::NoAddresses`.

## What happened

A connect or bind was given an empty list of addresses, so there was nothing to try.

## How to fix it

- Pass at least one address. To connect, a host name that resolves to one also works; `bind` takes IP addresses only ([GIONG-E0100](E0100.md)).

[All error codes](README.md)
"#),
    (104, r#"# GIONG-E0104: no DNS server configured

Raised by `giong::net` name resolution. In code: `giong::error::Code::NoDnsServer`.

## What happened

A name had to be looked up in DNS, but the resolver has no DNS server to ask: it was built with `ResolverConfig::nameservers` and an empty list. (An `/etc/resolv.conf` that is missing or has no `nameserver` line does not cause this: like glibc, giong then asks `127.0.0.1:53`, and if nothing answers there the error is [GIONG-E0108](E0108.md) or [GIONG-E0105](E0105.md).)

On Windows the DNS servers come from the network adapters, and Windows runs no server at `127.0.0.1:53`: when no adapter reports one (offline, or only link-local IPv6 servers, which giong leaves out), a lookup fails with this code at once rather than timing out there.

## How to fix it

- On Windows, give a network adapter a DNS server; `ipconfig /all` lists what each one has.

- Pass at least one server to `ResolverConfig::nameservers`, as in `SocketAddr::from(([10, 0, 0, 2], 53))`.
- Or use an IP address, or a name listed in `/etc/hosts`, which need no DNS.

[All error codes](README.md)
"#),
    (105, r#"# GIONG-E0105: DNS server did not answer

Raised by `giong::net` name resolution. In code: `giong::error::Code::DnsTimeout`.

## What happened

No DNS server answered in time, after trying each server in `/etc/resolv.conf` the configured number of times.

## How to fix it

- Check that the servers are reachable from here: a firewall, a VPN or a container network can drop DNS traffic (UDP and TCP port 53).
- `options timeout:N attempts:N` in `/etc/resolv.conf` (or `ResolverConfig::timeout` and `attempts`) give the servers longer.

[All error codes](README.md)
"#),
    (106, r#"# GIONG-E0106: DNS server failed

Raised by `giong::net` name resolution. In code: `giong::error::Code::DnsServerFailure`.

## What happened

A DNS server answered, but with an error such as `SERVFAIL` (it could not get an answer from upstream) or `REFUSED` (it will not answer this client). That is different from the name not existing (`GIONG-E0102`).

## How to fix it

- Try again: `SERVFAIL` is often temporary.
- Check the DNS server: its logs, and whether it allows queries from this machine.
- If the name is in a private zone, check that this server is the one that serves it.

[All error codes](README.md)
"#),
    (107, r#"# GIONG-E0107: malformed DNS answer

Raised by `giong::net` name resolution. In code: `giong::error::Code::DnsBadResponse`.

## What happened

A DNS server sent an answer giong cannot read, or closed a TCP connection before answering. Something between giong and the server may be changing or cutting the traffic.

## How to fix it

- Check the DNS server named in the message.
- Check for middleboxes that rewrite DNS or block TCP on port 53 (large answers are fetched over TCP).
- If the server is standard and the answer looks valid to `dig`, please report it at https://github.com/giong-run/Giong/issues.

[All error codes](README.md)
"#),
    (108, r#"# GIONG-E0108: cannot reach the DNS server

Raised by `giong::net` name resolution: `TcpStream::connect` with a host name, `giong::net::lookup_ip`, and everything built on them. In code: `giong::error::Code::DnsServerUnreachable`.

## What happened

A query could not reach the DNS server at all. Most often nothing listens at the server's address: the kernel answered the query with "connection refused" (`ECONNREFUSED`), as it does for a local address where no DNS server runs, such as `127.0.0.1:53` when `/etc/resolv.conf` has no `nameserver` line. The network may also have reported the server unreachable. The message names the server and the name looked up; the kernel's error is the `source()`.

Before giong 0.6.0 this came back as the kernel's bare "connection refused", so a failed `connect("db.internal:5432")` read as if the database had refused the connection.

## How to fix it

- Check `/etc/resolv.conf`: its `nameserver` lines must name a DNS server that runs. In a container, it is written by the container runtime from the network the container is attached to.
- Check that the server is reachable from here: a firewall must let UDP and TCP port 53 through, and a VPN or network policy may block it.
- Or use an IP address, or a name listed in `/etc/hosts`, which need no DNS.

[All error codes](README.md)
"#),
    (109, r#"# GIONG-E0109: buffer with no room

Raised by `giong::net::UdpSocket::read_from`. In code: `giong::error::Code::EmptyBuffer`.

## What happened

`read_from` was given a buffer whose capacity is zero, usually `Vec::new()` where `Vec::with_capacity(n)` was meant. `read_from` receives into the buffer's capacity, not its length. A datagram is received whole or not at all: received into no room, it would be taken off the socket and lost, so giong refuses before asking the kernel, and the datagram stays queued for the next read.

## How to fix it

- Pass a buffer with room for the largest datagram expected: `Vec::with_capacity(65_536)` holds any UDP datagram; `Vec::with_capacity(1_500)` holds one that fits an Ethernet frame. A longer datagram is cut off to the capacity.
- Or use `recv_from`, which receives into the runtime's buffer pool and needs no buffer of yours.

[All error codes](README.md)
"#),
    (110, r#"# GIONG-E0110: receive buffers too small for GRO

Raised by `giong::net::UdpSocket::set_gro` (feature `unstable-udp-offload`). In code: `giong::error::Code::RecvBufferTooSmall`.

## What happened

With generic receive offload the kernel hands over up to 64 KiB of datagrams from one sender as one. `recv_from` receives into the worker's pool buffers; a coalesced datagram longer than a buffer is cut off and the datagrams in the cut part are lost. The worker's buffers are smaller than 64 KiB plus the 132 bytes giong keeps in front of them, so giong refuses to turn GRO on.

## How to fix it

- Build the runtime with larger buffers, for example `Builder::new().recv_buffers(256, giong::net::GRO_RECV_BUFFER)`, before turning GRO on. Each buffer costs its size in memory for every buffer the worker has in use.
- Or leave GRO off: every datagram then arrives on its own.

[All error codes](README.md)
"#),
    (111, r#"# GIONG-E0111: receive option set after recv started

Raised by `giong::net::UdpSocket::set_gro` and `giong::net::UdpSocket::set_recv_ecn` (feature `unstable-udp-offload`). In code: `giong::error::Code::RecvAlreadyStarted`.

## What happened

These options change the layout of what the kernel writes for each received datagram. `recv_from` had already started a multishot receive with the old layout, so changing the option now would make datagrams already queued unreadable.

## How to fix it

- Set the options right after binding the socket, before the first `recv_from`.

[All error codes](README.md)
"#),
    (112, r#"# GIONG-E0112: TCP option out of range

Raised by `giong::net::TcpStream::set_keepalive` and `giong::net::TcpStream::set_user_timeout` (Linux). In code: `giong::error::Code::TcpOptionOutOfRange`.

## What happened

The value is one that not every kernel giong runs on takes, so giong refused it before asking the kernel, and the socket was left as it was:

- A `Keepalive` whose `idle` or `interval` comes to less than 1 second or more than 32,767 seconds once rounded up to whole seconds (Linux's `MAX_TCP_KEEPIDLE` and `MAX_TCP_KEEPINTVL`), or whose `retries` is 0 or more than 127 (`MAX_TCP_KEEPCNT`).
- A user timeout of zero, or longer than `u32::MAX` milliseconds (about 49 days). `None` is the way to ask for the kernel's default.

## How to fix it

- For keepalive, give an `idle` and an `interval` from 1 to 32,767 seconds and 1 to 127 `retries`. `idle: 30 s, interval: 10 s, retries: 3`, which the giong database clients use, notices a vanished peer after about a minute.
- To turn keepalive off, pass `None` to `set_keepalive`.
- For the user timeout, give from 1 ms to about 49 days, or `None` for the kernel's default. 30 to 120 seconds suits most services.

[All error codes](README.md)
"#),
    (200, r#"# GIONG-E0200: invalid path

Raised by `giong::fs`. In code: `giong::error::Code::InvalidPath`.

## What happened

A path contains a NUL byte. Linux paths are passed to the kernel as C strings, which end at the first NUL, so such a path cannot name any file.

## How to fix it

- Remove the NUL byte; it usually comes from unchecked input or a fixed-size buffer converted whole.

[All error codes](README.md)
"#),
    (201, r#"# GIONG-E0201: the file ended before the bytes to send

Raised by `giong::net::TcpStream::send_file`, and by the `send_file` of `giong-tls` and `giong-http` built on it. In code: `giong::error::Code::FileTooShort`.

## What happened

`send_file` was asked to send `len` bytes from `offset`, and the file ends before `offset + len`. The bytes the file had were sent; the peer received fewer than it was told to expect. This usually means the file was truncated or replaced between the moment its size was read and the moment it was sent, or the range was computed from the wrong file.

The connection is not closed, but whatever announced the length (an HTTP `Content-Length`, a length prefix) is now wrong, so the peer will wait for bytes that never come. Close the connection.

## How to fix it

- Take the length from the open file itself (`File::len`), not from a separate `metadata` call on the path, so that both describe the same file.
- If the file can change while it is served, write the new version to a temporary file and `rename` it over the old one: an open file keeps its old contents.
- Check `offset + len <= file.len()?` before calling `send_file` when the range comes from a request (an HTTP `Range` header).

[All error codes](README.md)
"#),
    (202, r#"# GIONG-E0202: file offset out of range

Raised by `giong::fs::File::read_at`, `write_at`, `write_all_at` and `allocate`. In code: `giong::error::Code::OffsetOutOfRange`.

## What happened

The offset is above `i64::MAX` (9,223,372,036,854,775,807), the largest file offset Linux has. Nothing was read or written. Such an offset is almost always the result of arithmetic that wrapped around, or of `u64::MAX` used as a marker. giong checks it before asking the kernel because io_uring reads an offset of `u64::MAX` as "the file's current position": without the check, the read or write would land wherever the descriptor's position happens to be, and only on the io_uring driver (the epoll driver's `pread`/`pwrite` would fail with `EINVAL`). For `write_all_at`, the offset of a later chunk (`offset` plus the bytes already written) can be the one out of range. For `allocate`, it is the end of the range (`offset` plus `len`).

## How to fix it

- Check the arithmetic that computed the offset: use `checked_add` and handle the overflow.
- A `giong::fs::File` has no cursor; every read and write names its offset. To append, open the file with `OpenOptions::new().append(true)`, and every write goes to the end whatever offset it names.

[All error codes](README.md)
"#),
    (203, r#"# GIONG-E0203: invalid combination of open options

Raised by `giong::fs::OpenOptions::open`. In code: `giong::error::Code::InvalidOpenOptions`.

## What happened

The options ask for something `open(2)` cannot do, so nothing was opened and the kernel was not asked. The message says which of these it is:

- none of `read`, `write` and `append` is set, so the file would be opened for nothing;
- `truncate`, `create` or `create_new` is set without `write` or `append`: emptying or creating a file needs write access;
- `append` and `truncate` are both set (without `create_new`).

These are the combinations the standard library's `std::fs::OpenOptions` refuses too. The kernel would answer most of them with a bare `EINVAL`, which does not say which option is wrong.

## How to fix it

- To read: `OpenOptions::new().read(true)`.
- To create or replace a file: `OpenOptions::new().write(true).create(true).truncate(true)` (what `File::create` does).
- To add to the end of a file, creating it if needed: `OpenOptions::new().append(true).create(true)`. To empty it first, open it with `.write(true).truncate(true)` and write in order instead of appending.

[All error codes](README.md)
"#),
    (204, r#"# GIONG-E0204: file too large to read into memory

Raised by `giong::fs::read`. In code: `giong::error::Code::FileTooLarge`. Kind: `OutOfMemory`.

## What happened

`fs::read` reads a whole file into one `Vec<u8>`, sized from the file's length. The allocator could not give that much memory, so nothing was read and nothing is kept. The process goes on: without this check, Rust aborts the whole process when an allocation fails.

The length can be far more than the file holds: a sparse file (a disk image, a database file, a core dump) reports the size it was given, not the blocks it uses. A path that a client chooses (an upload directory, a static file handler) can point at such a file.

## How to fix it

- Read the file in pieces with `File::read_at`, or stream it (`giong_http::FileBody` sends a file without loading it).
- Check `File::len` (or `fs::metadata(path).await?.len()`) first, and refuse files above a limit you choose.

[All error codes](README.md)
"#),
    (205, r#"# GIONG-E0205: the path leads outside the root

Raised by `giong::fs::Root` (`open`, `create`, `read`, `metadata`, `open_root`) and `giong::fs::OpenOptions::open_in`. In code: `giong::error::Code::OutsideRoot`. The error's kind is `PermissionDenied`.

## What happened

A `Root` opens paths beneath one directory and nowhere else. The path it was given could have led outside, so nothing was opened (and nothing was created or emptied). The message says which of these it was:

- **it is absolute** (`/etc/passwd`; on Windows also `C:\…`, `C:file`, `\\server\share` or `\file`): refused before the kernel is asked;
- **it has a `..` component**, even one that would come back inside (`css/../a.txt`): refused before the kernel is asked, so that the same path is accepted or refused on every platform;
- **it goes through a symbolic link** (on Windows also a junction), wherever the link points, inside the directory or out. Refusing every link, instead of checking where it leads, is what leaves nothing to race: a link checked first and opened second can be replaced in between. On Linux the kernel refuses it during the open (`openat2` with `RESOLVE_BENEATH` and `RESOLVE_NO_SYMLINKS`); `/proc`'s magic links, such as `/proc/self/fd/3` or `/proc/self/exe`, are links too;
- **it leads outside the directory**: the kernel (`EXDEV`), or on Windows the file's final path, says so. With the checks above this should not happen; it is kept as a last line.

A path that does not exist beneath the root is `NotFound`, as anywhere else, not this error.

## How to fix it

- If the path comes from a client (a URL, an upload's file name): this is the root doing its job. Answer `404 Not Found` (or `400`), and do not tell the client why.
- If it is your own path: make it relative to the root, without `..`: `root.open("css/site.css")`, not `root.open("/srv/public/css/site.css")` or `root.open("../shared/logo.png")`.
- To serve files from a directory that a link leads to, open a `Root` on that directory itself: `Root::new` follows links to reach the directory, and only what is beneath it is checked. A tree that needs links inside it (a release directory with `current -> releases/42`) can open its `Root` on the target.

[All error codes](README.md)
"#),
    (300, r#"# GIONG-E0300: invalid metric name, labels or buckets

Raised by `giong::metrics::Registry` as a panic, when the program asks for a metric. The panic points at the line. In code: `giong::error::Code::MetricsMisuse`.

## What happened

The program asked a registry for a counter, gauge or histogram that cannot be exported as written:

- the name is not a Prometheus name (letters, digits, `_` and `:`, not starting with a digit), or starts like the runtime's own families (`giong_worker_`, `process_`);
- a label name is not one (letters, digits and `_`, not starting with a digit or `__`), is given twice, or is `le` on a histogram;
- a histogram's buckets are empty, more than 64, not finite or not increasing, or its name ends in `_bucket`, `_count` or `_sum`;
- the name is already a family of another type, with other label names, or (for a histogram) with other buckets. A family has one type and one set of label names; only the label values differ between its series.

The message names the metric and what is wrong.

## How to fix it

- Follow Prometheus' naming: `orders_created_total` for a counter, `queue_length` for a gauge, `request_duration_seconds` for a histogram in seconds.
- Ask for a family always the same way: same type, same label names in the same order, same buckets. Keep the handles (`Counter`, `Gauge`, `Histogram`) instead of asking again on every use; they are cheap to clone.

[All error codes](README.md)
"#),
    (600, r#"# GIONG-E0600: the sandbox's self-proof found an open door

Raised by `giong::sandbox::seal()` in a runtime started with `Builder::sandbox(Sandbox::require())`. In code: `giong::error::Code::SandboxProofFailed`. The error's kind is `Other`.

## What happened

`seal()` applied the sandbox's last layers to every thread of the process (Landlock, then seccomp), then tried operations the sandbox forbids, to check that this kernel refuses them: by system call (running a program, creating an io_uring ring, reading the process's memory, new namespaces, an open, a removal and a change of an open file's mode beyond the sandbox's `FileAccess`, a socket and a pair of sockets beyond its `Network`) and on every worker's ring, inline and on io_uring's kernel workers (`IOSQE_ASYNC`): an open, a new socket. Each must fail with `EPERM` or `EACCES`. At least one did not, so the kernel does not enforce here what the sandbox says. The message names each operation that got through and what it got (`succeeded`, or an error other than a refusal, such as `ENOENT` or `EBADF`).

None of the attempts can do harm when it is not refused: they name a path that does not exist, a descriptor that is not open, `/dev/null`, and a directory such as `/dev`, which cannot be removed as a file; and they close any descriptor they get. The layers that were applied stay applied: a sealed process cannot be unsealed.

The usual cause is a kernel that lacks a layer the sandbox's settings rely on. For example, `FileAccess::ReadOnly` relies on io_uring's open filters (Linux 7.0) or on a Landlock domain for every thread (Landlock ABI 8, `LANDLOCK_RESTRICT_SELF_TSYNC`) to refuse an open for writing submitted to a worker's ring; a kernel with neither lets it through. `giong::sandbox::report()` says what each layer got.

## How to fix it

- Do not run the service on this machine as it is: return the error from `main`, so the process exits.
- Run on a kernel that has every layer the sandbox needs: Linux 7.0 or newer with Landlock enabled (it is in the default `lsm=` list of Ubuntu's, Fedora's and Debian's kernels).
- Or choose settings this kernel can enforce: `FileAccess::None` refuses opens on the rings themselves (io_uring restrictions, every kernel), where `ReadOnly` needs the filters.
- `Sandbox::best_effort()` seals the same way and reports the open doors once on stderr and in `giong::sandbox::report()` instead of failing.

[All error codes](README.md)
"#),
    (601, r#"# GIONG-E0601: there is no sandbox to seal

Raised by `giong::sandbox::seal()`. In code: `giong::error::Code::SandboxNotConfigured`. The error's kind is `InvalidInput`.

## What happened

`seal()` applies the last layers of the runtime's sandbox and proves them, but the runtime it was called in has no sandbox: it was started without `Builder::sandbox`, and `GIONG_SANDBOX` was not set. Nothing was applied.

## How to fix it

- Give the runtime a sandbox: `Builder::new().sandbox(Sandbox::require().files(...).network(...))`, then call `seal()` once start-up is done (listeners bound, files and pools opened).
- Or set `GIONG_SANDBOX` to `none`, `read-only` or `read-write` for a best-effort sandbox with that file access.

[All error codes](README.md)
"#),
    (700, r#"# GIONG-E0700: the durable journal could not be written or read

Raised by giong-durable, writing or reading the journal (its own file journal or PostgreSQL). In code: `giong::error::Code::DurableJournal`.

## What happened

The journal's database refused or lost a write or a read: the database is down or unreachable, its disk is full, or the journal's tables are missing.

What the workflows of the engine record is not lost by this: they stop where they are, and go on from the journal once it answers again. A call from outside a workflow (`Durable::start`, `send`, `status`) returns the error, and may or may not have been recorded. `Durable::call` waits for the journal instead, as the workflow it runs does: put a timeout around it where the caller must have an answer.

A journal whose tables were made by a newer version of giong-durable is refused with this error too, and left as it is.

For `FileJournal`: a write that failed is not retried on the open file, whose state is then unknown. The journal opens the file again and goes on by itself once that works (the disk has space again, say). When it cannot be opened in the first place: the file could not be written or synced (a full disk, an I/O error), the file is not a journal, another journal has it open, or the file is damaged before its last batch. That last one is a record that fails its check with later batches after it: those batches were written after the damaged one was acknowledged, so the journal refuses to open rather than drop acknowledged records, and leaves the file as it is.

## How to fix it

- Check that the journal's database is reachable and has space; for PostgreSQL, run `PgJournal::migrate` when the service starts.
- After a rollback to an older version: run the newer one in every process that shares the journal.
- Ask again: `start` and `call` with the same id and input do nothing twice, and neither does `send_once`.
- For a damaged journal file, restore it from a backup or a replica. To keep what can be read, copy the file and cut the copy at the byte the message names; the records after it are lost.

[All error codes](README.md)
"#),
    (701, r#"# GIONG-E0701: the workflow took another path than its journal

Raised by giong-durable, running a workflow again from its journal. In code: `giong::error::Code::DurableDivergence`.

## What happened

The workflow's code did not ask for the steps its journal holds: it asked for another step, or returned before it reached one it had recorded. It chose its steps from something other than its input and its earlier steps' values (the clock, a random number, a setting that changed), or its code changed while the workflow was running. The error names the step it asked for and the one the journal has.

An older release that takes over a workflow which a newer one ran past a change meets it too, while a deploy is under way: there the code is right, and the newer release goes on with the workflow once the older one is gone.

It is also raised when a step was dropped before it ended (inside a `select` or a timeout): nobody can say whether the step happened.

giong-durable stops the workflow rather than give it values recorded for another step. `Durable::stuck` lists it, and it is tried again when the process starts next.

## How to fix it

- Make the choice of steps depend only on the workflow's input and on values earlier steps returned; read the clock or draw random numbers inside a step, so that the value is recorded.
- Where a deploy changes a workflow's steps, branch on `Run::version`, so that workflows started by the old code keep their path.
- Await each step where it is made: limit the time inside the step's body. `Run::recv` and `Run::join` take a timeout of their own.
- A workflow that no code can finish any more is removed by hand: the README of giong-durable has the SQL under "Limits".

[All error codes](README.md)
"#),
    (702, r#"# GIONG-E0702: a recorded step value does not decode

Raised by giong-durable, reading a value back from the journal, or writing one. In code: `giong::error::Code::DurableDecode`.

## What happened

A value recorded in the journal cannot be read as the type the code now asks for: the type of a step, an input or an output changed since it was recorded, or a message was sent as another type than `Run::recv` asks for. The error names both types, and whose value it is: a step, an input, an output or a message.

`Durable::start` and `Durable::call` give it for an input of another type than the workflow's function takes. Nothing is started then, and the id stays free.

A workflow whose own steps or input do not read is stopped, and listed in `Durable::stuck` until the process starts next. A message of another type is received all the same: `Run::recv` returns this error, and the workflow decides what comes next.

A record that a newer version of giong-durable wrote, and this one does not know, is this error too.

It is also raised for a value that cannot be written: one over 256 MiB, or one serde refuses.

## How to fix it

- Keep a step's type for the workflows already running. To change it, give the changed step a new name, behind `Run::version`: a new name alone is another path (GIONG-E0701).
- Give a workflow an input of its type: `&1042i64` for a function that takes an `i64`, since a plain `&1042` is an `i32`.
- With `Json<T>`, give new fields `#[serde(default)]`, so that old values still read.
- Record a reference to large data (a file, an object's key) instead of the data.

[All error codes](README.md)
"#),
    (703, r#"# GIONG-E0703: a step failed after its last attempt

Raised by giong-durable, running `Run::step` or `Run::tx_step`. In code: `giong::error::Code::DurableStep`.

## What happened

Every attempt at the step failed, or one failed with a `Failure::permanent`. The failure is recorded: the step does not run again, and returns this error on every replay. The last failure's text is in the message.

The attempts of a transactional step were rolled back, with all they wrote.

## How to fix it

- Handle it in the workflow: compensate for earlier steps, take another way, or pass it on with `?`, which finishes the workflow as failed.
- For more attempts, or longer waits between them, use `Run::step_with` or `Run::tx_step_with` with a `Retry`; `Retry::new().attempts(u32::MAX)` has no end. Do not put a loop around the step instead: each turn is another step with another key, and a service that had acted, and whose answer was lost, acts again.

[All error codes](README.md)
"#),
    (705, r#"# GIONG-E0705: the workflow was already started

Raised by giong-durable, `Durable::start`, `Durable::call` or `Run::start`. In code: `giong::error::Code::DurableAlreadyStarted`.

## What happened

A workflow with this name and id is in the journal, running or finished, and was started with another input. (With the same input this is no error: the earlier start answers.)

## How to fix it

- Give each piece of work an id of its own: an order's number, a request's idempotency key.
- If it is the same work, start it with the same input, byte for byte: leave out what differs between two requests for the same thing, such as a time.
- An id can be used again once its workflow has finished and is forgotten (`Builder::forget_after`). Do not call `Durable::forget` for the sake of one id: it deletes every workflow that finished before the age it is given, and with them what protects their ids from being started twice.
- Inputs are compared as they are recorded. A `HashMap` in a `Json<T>` is written in another order each time: use a `BTreeMap`.
- A field that new code adds to a `Json` input is written too, and makes the request another one than before the deploy: give it `#[serde(default, skip_serializing_if = "Option::is_none")]`.

[All error codes](README.md)
"#),
    (706, r#"# GIONG-E0706: another execution of the workflow recorded this step

Raised by giong-durable, recording a step or sending a message for a workflow. In code: `giong::error::Code::DurableConflict`.

## What happened

Two executions of the same workflow ran at once, and the other one recorded this step first, or has the workflow now. That happens when a worker stopped answering for longer than its lease, another worker took its workflows over, and the first came back in the middle of a step. The journal keeps the first record. A message, the end of the workflow and a transactional step it takes only from the worker that has the workflow: a transactional step of the other one is rolled back with its writes, and the message is still there. What the other one still sends is not stored: the workflow may have gone on without it where it runs now.

The engine handles this by itself: the second execution stops, and the workflow goes on where its lease is.

## How to fix it

- Nothing, if it is rare.
- If it is not, workers lose their lease while they still run: look for what blocks them (a long computation belongs on `giong::blocking`), or give the engine a longer `Builder::lease`.

[All error codes](README.md)
"#),
    (707, r#"# GIONG-E0707: a request step got no response

Raised by giong-durable, running `Run::http`. In code: `giong::error::Code::DurableRequest`.

## What happened

No attempt at the request got a response (a refused connection, a timeout, a TLS failure), or the request could not be made at all. That is recorded: the step does not run again, and returns this error on every replay. The server may still have received a request and acted on it.

A response with any status is not this error: it is the step's result. One that says "not now" (408, 425, 429, 500, 502, 503, 504) is tried again first, and is the result if the last attempt gets it too.

## How to fix it

- Handle it in the workflow, as for GIONG-E0703. To learn whether the server acted, ask it for the piece of work by a name of your own: put the order's number, say, in the request.
- For more attempts, use `Run::http_with` with a `Retry`.

[All error codes](README.md)
"#),
    (708, r#"# GIONG-E0708: the workflow failed

Raised by giong-durable, `Durable::call`, `Durable::output` or `Run::join`. In code: `giong::error::Code::DurableWorkflowFailed`.

## What happened

The workflow finished, with a failure: its code returned an error. The message has the failure's text. It is recorded, so asking for the same id again returns the same failure and runs nothing.

## How to fix it

- Fix what the message names. To do the work again, start it with another id: this one stands for this outcome until the workflow is forgotten (`Builder::forget_after`).
- If the workflow should have tried longer, give the step that failed a longer `Retry`.

[All error codes](README.md)
"#),
    (709, r#"# GIONG-E0709: no running workflow has that id

Raised by giong-durable, `Durable::send`, `Durable::send_once` or `Run::send`. In code: `giong::error::Code::DurableNotRunning`.

## What happened

A message is stored for a running workflow, and this one was never started, or has finished. Nothing was stored.

`Durable::call` returns it, with another text, if the workflow finished on another worker and was forgotten before the call read its output.

## How to fix it

- Send after `Durable::start` returned: the workflow is there from then on.
- Check the workflow's name and id; `Durable::status` says where it stands.
- For a call: keep finished workflows for longer than a call may wait (`Builder::forget_after`, the age given to `Durable::forget`).

[All error codes](README.md)
"#),
    (710, r#"# GIONG-E0710: no workflow is registered under that name

Raised by giong-durable, `Durable::start`, `Durable::call` or `Run::start`. In code: `giong::error::Code::DurableUnknownWorkflow`.

## What happened

The engine has no code for the workflow's name, so it cannot run it. Nothing was started.

## How to fix it

- Register it with `Builder::workflow` before `Builder::open`, in every process that starts it.
- To send a message to a workflow that other processes run, or to read its output, no registration is needed: `send`, `status` and `output` work with any name.

[All error codes](README.md)
"#),
    (711, r#"# GIONG-E0711: a workflow's name or id, or a topic, is not valid

Raised by giong-durable, `Builder::open`, or a call with a workflow's id. In code: `giong::error::Code::DurableConfig`.

## What happened

A workflow's name and id together are its key in the journal, as `name/id`. The name was empty or had a `/` or a NUL byte in it, the id was empty or had a NUL byte in it, the two were longer than 511 bytes together, or two workflows were registered under one name.

A message's topic, and the key it is sent once for, have at most 512 bytes each and no NUL byte.

## How to fix it

- Use a short name without a `/`, and register each name once.
- For an id that may be long, use a hash of it.

[All error codes](README.md)
"#),
    (712, r#"# GIONG-E0712: the durable engine was shut down

Raised by giong-durable, any call that starts or waits for a workflow. In code: `giong::error::Code::DurableClosed`.

## What happened

`Durable::shutdown` was called on this engine. It begins no step and starts nothing any more, and calls that waited for a workflow end with this error. The unfinished workflows are in the journal: another process that shares it takes them over within a second (`Builder::poll`), or this one goes on with them when it starts next.

## How to fix it

- Stop taking requests before `Durable::shutdown`.
- A caller that got this error can ask again, with the same id, another process or this one after its restart.

[All error codes](README.md)
"#),
    (713, r#"# GIONG-E0713: a workflow panicked

Raised by giong-durable, running a workflow. In code: `giong::error::Code::DurablePanicked`.

## What happened

The workflow's code panicked. The step it was in recorded nothing; the steps before it are recorded. A panic is a bug, and would come again at once, so the engine does not try the workflow again by itself: `Durable::stuck` lists it, calls for it get this error on every worker, and it is tried again when the process starts next.

If a `Durable::call` ran the code and it panicked before its first step, nothing is in the journal: the call gets the error, and the id is as free as before.

## How to fix it

- Fix the panic and deploy: the workflow goes on after its last recorded step.
- For a failure that is expected, return a `Failure` instead.

[All error codes](README.md)
"#),
    (1101, r#"# GIONG-E1101: invalid HTTP request

Raised by giong-http's client, before anything is sent. In code: `giong::error::Code::HttpClientRequest`.

## What happened

The request could not be sent as written: the URL is not an absolute `http` or `https` URL, a header name or value is not valid, the method is not a token, or a header that frames the message was set by hand. The message names the part. Nothing was sent.

## How to fix it

- Write the URL whole: `https://host[:port]/path?query`. Percent-encode spaces and other bytes that are not visible ASCII (`%20` for a space); give a non-ASCII host name in its `xn--` form.
- User names and passwords in the URL are not sent: set an `Authorization` header instead.
- `Content-Length`, `Transfer-Encoding`, `Connection`, `Upgrade` and `TE` are set by the client from the body and the connection; leave them out.
- A header value cannot contain a line break: that would let it start a header of its own.

[All error codes](README.md)
"#),
    (1102, r#"# GIONG-E1102: cannot connect to the HTTP server

Raised by giong-http's client, opening a connection. In code: `giong::error::Code::HttpClientConnect`.

## What happened

Opening the connection failed: the host name did not resolve, the TCP connection was refused or did not answer, the TLS handshake failed (the certificate was not valid for the host, or not issued by a trusted authority), or it all took longer than the connect timeout (10 seconds by default). The cause is in the message, with the code of the network or TLS error that caused it.

## How to fix it

- Check the host and the port, and that the server is reachable from here (`curl -v` from the same machine or container shows the same thing).
- For certificate errors, see the TLS code in the message (`GIONG-E2004`): the certificate must name the host in the URL. A private authority is trusted with `ClientBuilder::tls(TlsConnector::with_root_pem(..))`.
- On a machine without certificate authorities installed (a `FROM scratch` image), install `ca-certificates` or pass `TlsConnector::with_webpki_roots()` (giong-tls's `webpki-roots` feature).
- In a process sealed with `giong::sandbox::seal`, make the first client before the seal, which then reads the machine's certificate authorities for all of them (`GIONG-E2001`).
- If the server is far away or slow to accept, raise `ClientBuilder::connect_timeout`.
- Through a proxy, the message names the proxy when it is the proxy that cannot be reached: check its address, or leave the host out with `Proxy::no_proxy`.
- It is transient (`Error::is_transient`): retrying after a pause can work.

[All error codes](README.md)
"#),
    (1103, r#"# GIONG-E1103: HTTP request timed out

Raised by giong-http's client, any request. In code: `giong::error::Code::HttpClientTimeout`.

## What happened

The request did not finish within its timeout (30 seconds by default). The timeout covers the whole request: waiting for a free connection, connecting, sending, reading the whole response, and following redirects. The request was dropped, and the connection it used was closed.

Two client calls that send no request raise it too. `Client::preconnect` did not open its connection within the client's timeout. `Client::ping_idle_http2` sent a PING on an idle HTTP/2 connection and the server did not acknowledge it within the deadline given; the message says how many connections were probed and how many were closed for it. Such a connection may have died silently (a NAT or load balancer dropped it), so it was closed at once and takes no more requests.

## How to fix it

- If the server is known to be slow, raise the timeout for that request (`RequestBuilder::timeout`) or for the client (`ClientBuilder::timeout`).
- If many requests wait for a connection to the same host, raise `ClientBuilder::max_connections_per_host` (16 by default).
- After `Client::ping_idle_http2`: nothing needs fixing, the next request opens a new connection; call `Client::preconnect` to open it now. If a healthy server can take longer to answer than the deadline you gave (a few round trips), give a longer one.
- Otherwise find out why the server is slow; the error is transient, but a retry adds load to a server that is already behind.

[All error codes](README.md)
"#),
    (1104, r#"# GIONG-E1104: HTTP response too large

Raised by giong-http's client, reading a response. In code: `giong::error::Code::HttpClientTooLarge`.

## What happened

The response was larger than the client accepts: its body over `ClientBuilder::max_response_size` (16 MiB by default), or its head (status line and headers) over `ClientBuilder::max_head_size` (64 KiB). The connection was closed rather than read to the end.

## How to fix it

- If such responses are expected, raise the limit on the client that fetches them.
- For an API that can return very large results, ask for less at a time (pagination, a narrower query).

[All error codes](README.md)
"#),
    (1105, r#"# GIONG-E1105: redirect not followed

Raised by giong-http's client, following redirects. In code: `giong::error::Code::HttpClientRedirect`.

## What happened

A redirect was not followed: there were more than `ClientBuilder::redirects` of them (10 by default), it pointed from an `https` URL to an `http` one, or its `Location` was not a valid URL. The message has the redirect's target.

## How to fix it

- A redirect loop is a server problem; the message shows where it pointed last.
- A redirect from HTTPS to HTTP would send the request, and its credentials, in clear text: fix the server, or request the `http` URL directly if that is really wanted.
- To handle redirects yourself, build the client with `redirects(0)`: 3xx responses are then returned as they are.

[All error codes](README.md)
"#),
    (1106, r#"# GIONG-E1106: connection closed before the response

Raised by giong-http's client, sending a request or reading a response. In code: `giong::error::Code::HttpClientClosed`.

## What happened

The connection closed, or failed, before the whole response arrived. On a connection that had carried requests before, this usually means the server closed it as the request was sent; an idempotent request (GET, HEAD, PUT, DELETE, OPTIONS) is then sent once more on a new connection by itself, so this error means that failed too, or that the request was a POST or PATCH, which the server may have processed.

Over HTTP/2 the same error covers a stream the server reset (`RST_STREAM`; the message names its error code, such as `INTERNAL_ERROR` or `CANCEL`) and a connection the server closed with GOAWAY. A request the server says it did not process (`REFUSED_STREAM`, or a stream beyond the last one a GOAWAY names) is sent again by itself, whatever its method, up to five times in a row.

`Client::ping_idle_http2` raises it when an idle HTTP/2 connection ended while it was being probed (the server said GOAWAY or closed it). The connection left the pool; the next request opens a new one.

## How to fix it

- Retry if the request is safe to repeat (`Error::is_transient` is true).
- If it happens often on idle connections, lower `ClientBuilder::idle_timeout` below the server's (or its load balancer's) keep-alive timeout.
- If it happens in the middle of a response, look at the server's logs: it may have crashed or hit its own limit.
- If the message says the server closed the connection **without a TLS close_notify**: the response had no length and was meant to end where the connection ends, but over HTTPS only a `close_notify` alert proves that the server ended it, so the client refuses a body that may have been cut short by someone on the network path (a truncation attack). Make the server send `Content-Length` or chunked responses, or close its TLS connections properly.

[All error codes](README.md)
"#),
    (1107, r#"# GIONG-E1107: malformed HTTP response

Raised by giong-http's client, reading a response. In code: `giong::error::Code::HttpClientProtocol`.

## What happened

The server sent something that is not a valid HTTP/1.1 response, or one this client refuses because it could be read in two ways: two different `Content-Length` headers, lines that end in a bare line feed, folded header lines, a malformed chunked body, a `Transfer-Encoding` other than chunked (such as gzip), or a switch to another protocol. The connection was closed and is not used again.

Over HTTP/2 the server broke a rule of RFC 9113 instead. On one stream (a response head with an uppercase or connection-specific field such as `connection`, no `:status`, a body longer or shorter than its `content-length`, more data than the stream's flow-control window allowed), the stream is reset and the connection goes on carrying the other requests. On the whole connection (a frame that is malformed or out of place, a header block that does not decode, more data than the connection's window allowed, `SETTINGS_ENABLE_PUSH` or a `PUSH_PROMISE` from the server), the client sends a GOAWAY and every request on the connection fails.

## How to fix it

- Check that the URL points at an HTTP server, on the right port and scheme (`https` for a TLS port).
- A proxy or server sending ambiguous framing is a bug there; the message says which rule was broken.
- `Transfer-Encoding: gzip` is not read (the client decompresses `Content-Encoding: gzip` and `deflate` only): make the server use `Content-Encoding`.
- Over HTTP/2, the message names the rule. A server that gets HTTP/2 wrong can be spoken to over HTTP/1.1 with `ClientBuilder::http2(false)` until it is fixed.

[All error codes](README.md)
"#),
    (1108, r#"# GIONG-E1108: HTTP error status

Raised by giong-http's client, `Response::error_for_status`. In code: `giong::error::Code::HttpClientStatus`.

## What happened

The response has a 4xx (client error) or 5xx (server error) status, and the program asked for that to be an error. The message has the status and the start of the body, where APIs usually say what was wrong; `Error::status` has the code.

## How to fix it

- Read the body in the message: for 400 and 422 it usually names the field that was refused.
- 401 and 403: check the credentials and their scope.
- 429, 502, 503 and 504 are transient (`Error::is_transient`): retry after a pause, honouring the `Retry-After` header if the response has one.

[All error codes](README.md)
"#),
    (1109, r#"# GIONG-E1109: cannot decode the response body

Raised by giong-http's client, reading a body. In code: `giong::error::Code::HttpClientDecode`.

## What happened

The body could not be read the way it was asked for: `Response::text` found bytes that are not UTF-8, or a body the server compressed (`Content-Encoding: gzip` or `deflate`) could not be decompressed: the compressed data is damaged, fails its checksum, or ends before it should (a response cut short).

## How to fix it

- For text: read it as bytes with `Response::body`, and decode it with the character set its `Content-Type` names.
- For a compressed body: the server sent damaged data, or the connection was cut. Retrying can help if it was cut. To see the bytes as they came, send the request with its own `Accept-Encoding` header, or build the client with `ClientBuilder::decompress(false)`.
- Encodings the client does not decode (`br`, `zstd`) are never an error: the body comes as it was sent, with its `Content-Encoding` header.

[All error codes](README.md)
"#),
    (1110, r#"# GIONG-E1110: the HTTP proxy refused the request

Raised by giong-http's client, through a proxy. In code: `giong::error::Code::HttpClientProxy`.

## What happened

The proxy given with `ClientBuilder::proxy` (or read by `Proxy::from_env`) would not open a tunnel to an `https` server, or to the server of a WebSocket (`ws://` or `wss://`): it asked for credentials (407), its rules do not allow the host or port (403), it could not reach the server (502, 504), or it answered with something that is not HTTP. `Error::status` has the proxy's status, if it sent one. A proxy that cannot be reached at all is `GIONG-E1102` instead. For an `http` URL the proxy's answer, 407 included, is the response.

## How to fix it

- 407: put the user name and password in the proxy's URL, `http://user:password@proxy:3128` (with `%40` for an `@` in either). They are sent only to the proxy, never to the server.
- 403: the proxy's own rules refuse the destination. If the host should be reached without the proxy (a service in the same cluster, say), add it to `Proxy::no_proxy` or `NO_PROXY`: `.svc.cluster.local, 10.0.0.0/8`.
- 502 or 504: the proxy could not reach the server; this one is transient (`Error::is_transient`). Check the host from the proxy's side.
- An answer that is not HTTP: the proxy URL points at something else (a SOCKS proxy, or the wrong port). Only `http://` proxies are supported.

[All error codes](README.md)
"#),
    (1111, r#"# GIONG-E1111: request body too large

Raised by giong-http's server, to a handler reading a request body as a stream. In code: `giong::error::Code::HttpBodyTooLarge`.

## What happened

The handler's `Handler::stream_body` returned `Some(limit)`, and the body grew past `limit` bytes. A body that announces a longer `Content-Length` never gets this far: the server answers `413 Content Too Large` without calling the handler. So this is a chunked body, whose length is not known in advance, or a limit passed to `BodyStream::read_to_end`. The connection closes after the response, since the rest of the body is not read.

## How to fix it

- Answer `413 Content Too Large`. In giong-web, `?` on the error does that.
- If bodies this large are expected, raise the limit `stream_body` returns (or `Router::stream_bodies` in giong-web), or the one given to `read_to_end`.

[All error codes](README.md)
"#),
    (1112, r#"# GIONG-E1112: request body cut short

Raised by giong-http's server, to a handler reading a request body as a stream. In code: `giong::error::Code::HttpBodyIncomplete`.

## What happened

The body ended before its end. Either the client closed the connection, cancelled the request (an HTTP/2 or HTTP/3 client resets its stream) or sent nothing for the server's `request_timeout` (each piece of a streamed body gets that long, counted from the one before; the whole body has no deadline), or sent it slower on average than `Server::min_body_rate` asks once its grace period was over (the message then names `min_body_rate`), or the handler had already returned its response, so the connection stopped reading the body. The second happens to a `BodyStream` kept past the response, in a task of its own for example.

## How to fix it

- A client that went away or stalled: nothing to fix on the server. The client may retry. For clients on slow links, raise `Server::request_timeout`, or lower `Server::min_body_rate` (or lengthen its grace) when the message names it.
- A stream read after the response: read the body to its end before returning the response, or stop reading it once the response is returned.

[All error codes](README.md)
"#),
    (1113, r#"# GIONG-E1113: malformed request body

Raised by giong-http's server, to a handler reading a request body as a stream. In code: `giong::error::Code::HttpBodyMalformed`.

## What happened

The request body uses `Transfer-Encoding: chunked`, and its framing is broken: a chunk size that is not hexadecimal, a chunk not followed by CRLF, a line longer than 4 KiB, or more than 16 KiB of chunk extensions in all. The pieces before the broken framing were delivered. The connection closes after the response.

Over HTTP/2 and HTTP/3 the client broke a rule of the request's stream instead: a body longer or shorter than its `content-length`, a frame that does not belong there, or, over HTTP/2, more data than the flow-control window allowed. The server resets the stream; the connection goes on, unless the fault was one of the whole connection.

## How to fix it

- Answer `400 Bad Request`. In giong-web, `?` on the error does that.
- The client (or a proxy in between) sent an invalid body. Check what it sends with `curl -v` or a packet capture.

[All error codes](README.md)
"#),
    (1114, r#"# GIONG-E1114: response body not sent

Raised by giong-http's server, to the code producing a streamed response body. In code: `giong::error::Code::HttpBodyNotSent`.

## What happened

`BodySender::send` was called, but nothing more of the body will reach the client: the client went away (closed the connection, or did not read for the server's `write_timeout`), or the response never had a body to send (an answer to `HEAD`, or status 204 or 304), so the server dropped it. A client that goes away is noticed at the next write.

## How to fix it

- Stop producing the body. Nothing is wrong on the server; this is how a producer learns that its client is gone.
- An event stream (`text/event-stream`) that is quiet for long stretches can send a comment line (`: keep-alive`) every 15 to 30 seconds, so a client that went away is noticed then instead of at the next event.

[All error codes](README.md)
"#),
    (1115, r#"# GIONG-E1115: HTTP/2 protocol error

Sent by giong-http's server to an HTTP/2 client, in the debug data of the GOAWAY frame that closes the connection. In code: `giong::error::Code::Http2Protocol`.

## What happened

The client broke a rule of HTTP/2 (RFC 9113) that leaves the whole connection in doubt, so the server closed it. The GOAWAY carries the error code the RFC asks for (`PROTOCOL_ERROR`, `FRAME_SIZE_ERROR`, `FLOW_CONTROL_ERROR`, `COMPRESSION_ERROR` or `STREAM_CLOSED`) and, after this code, the rule that was broken, for example:

```text
GIONG-E1115: DATA on a stream that was never opened
GIONG-E1115: a header block was interrupted by another frame
GIONG-E1115: the connection did not start with the HTTP/2 preface
```

Requests already being answered are cut off. A mistake that only concerns one stream (a malformed request, a body longer than its `content-length`) resets that stream instead, and the connection goes on.

## How to fix it

- The client, or a proxy in between, has a bug. Read the rule in the debug data, then look at the frames it sends: `nghttp -nv https://host/` or `curl -v --http2` for a request of your own, a packet capture with TLS keys (`SSLKEYLOGFILE`) otherwise.
- A client that speaks HTTP/1.1 to a port where it should speak HTTP/2, or the other way round, is answered as HTTP/1.1 on a plain port and through ALPN over TLS, so it should not land here. Over plain TCP, HTTP/2 needs prior knowledge (`curl --http2-prior-knowledge`); the `Upgrade: h2c` handshake is not supported.

[All error codes](README.md)
"#),
    (1116, r#"# GIONG-E1116: too many HTTP/2 streams reset

Sent by giong-http's server to an HTTP/2 client, in the debug data of the GOAWAY frame (`ENHANCE_YOUR_CALM`) that closes the connection. In code: `giong::error::Code::Http2TooManyResets`.

## What happened

The client cancelled (`RST_STREAM`) more streams before their answer than the server allows in a short time, or had that many refused or reset by the server. Opening a stream and cancelling it at once makes the server start work that nobody waits for; done in a loop, this is the "rapid reset" attack (CVE-2023-44487). The server allows `Server::max_stream_resets` a second and twice that at once; unless set, that is `max_concurrent_streams` a second (at least 50), so 100 a second and 200 at once with the defaults.

The server also drops the handler of a cancelled stream at once, so a cancelled request costs little; the limit keeps the cost per connection bounded.

## How to fix it

- If the client is yours: cancel fewer requests, or open new streams more slowly after cancelling. Browsers and well-known HTTP/2 libraries stay far below the limit.
- A client that keeps opening streams beyond `SETTINGS_MAX_CONCURRENT_STREAMS` has them refused, which counts too: make it respect the limit the server announces (`Server::max_concurrent_streams`, default 100).
- If the client is a proxy of yours that ends streams by cancelling them, raise `Server::max_stream_resets` on that listener above the requests a second one connection of the proxy carries. Envoy ends every stream to an external processor (`ext_proc`) with `RST_STREAM`, however the request went, so a gRPC service it calls that way sees one reset per request.
- Otherwise the client is misbehaving or attacking, and closing the connection is the intended outcome.

[All error codes](README.md)
"#),
    (1117, r#"# GIONG-E1117: too many HTTP/2 control frames

Sent by giong-http's server to an HTTP/2 client, in the debug data of the GOAWAY frame (`ENHANCE_YOUR_CALM`) that closes the connection. In code: `giong::error::Code::Http2Flood`.

## What happened

The client sent more frames that do no work than the server allows in a short time: PING, SETTINGS and their acknowledgements, PRIORITY, empty DATA or CONTINUATION frames, WINDOW_UPDATE frames when nothing waits to be sent, other frames for streams already closed, header blocks for streams the server ignores, and frame types the server does not know. Each costs the server some work and buys the client nothing, so a stream of them is a flood (the "ping flood", "settings flood", "empty frames" and CONTINUATION attacks). The server allows a burst of 1,000 such frames and then 500 per second.

WINDOW_UPDATE frames that answer data are not counted: a client that reads an answer gives window back as the DATA frames arrive, often when the rest of the answer is already sent or its stream closed. Ten WINDOW_UPDATE frames for each DATA frame the server sent are free (Go's `net/http` sends up to eight: one for the stream and one for the connection for every 4 KiB it reads); only those beyond that count. (0.5.0 counted them all, and closed connections of clients that only read fast.)

## How to fix it

- If the client is yours: send keep-alive PINGs every few seconds at most, and SETTINGS only when something changes. Send WINDOW_UPDATE as data is consumed, a few KiB at a time or more, not on a timer and not a byte at a time.
- Otherwise the client is misbehaving or attacking, and closing the connection is the intended outcome.

[All error codes](README.md)
"#),
    (1118, r#"# GIONG-E1118: HTTP/2 header block too large

Sent by giong-http's server to an HTTP/2 client, in the debug data of the GOAWAY frame (`ENHANCE_YOUR_CALM`) that closes the connection. In code: `giong::error::Code::Http2HeadersTooLarge`.

## What happened

A header block (a HEADERS frame and the CONTINUATION frames after it) grew past the larger of the server's `max_head_size` and 16 KiB before it ended. The server must keep a block until its end to decode it, so a block that does not end is the CONTINUATION flood. The connection closes, since the HPACK state of the connection depends on the block that was cut off.

A header block within that size whose fields decode to more than `max_head_size` (which the server announces as `SETTINGS_MAX_HEADER_LIST_SIZE`) is not this error: that request gets `431 Request Header Fields Too Large` and the connection goes on.

## How to fix it

- Send smaller headers: large cookies and long custom headers are the usual cause. Or raise `Server::max_head_size` (default 64 KiB) if such headers are expected.
- A client that never ends its header block is misbehaving or attacking, and closing the connection is the intended outcome.

[All error codes](README.md)
"#),
    (1119, r#"# GIONG-E1119: invalid HTTP response

Raised by giong-http's `Response::try_header`, `Response::try_new` and `SetCookie::try_new`, for a response a handler builds that cannot be sent as written. In code: `giong::error::Code::HttpInvalidResponse`.

## What happened

One of these:

- A header name is not a token: it is empty, or has a space, a colon or another character a header name cannot have.
- A header value has a line break or another control character (a tab is allowed). A line break in a value would end the header and start another one of the client's choosing, which is how response splitting works.
- A cookie's name is not a token, or its value has a space, a `"`, `,`, `;` or `\`, a control character or one that is not ASCII: a `;` would start an attribute of the client's choosing. Or the two are longer than 4,096 bytes, and browsers would drop the cookie without a word.
- A status is outside `200..=599`. Interim responses (1xx) are sent by the server itself.

The message names the header and where the bad byte is, without repeating the value.

## How to fix it

- Check values that come from the request or from outside the program (a redirect target from a query parameter, a file name for `Content-Disposition`, a status from a backend) before putting them in a response, and answer `400 Bad Request` when they are not valid. `try_header` and `try_new` do the check: answer with your own error when they fail.
- For a cookie, encode the value (base64url, hexadecimal), or better keep the data on the server and send a random id.
- For a status passed on from another service, map what is outside `200..=599` to `502 Bad Gateway`.
- `Response::header`, `Response::new` and `SetCookie::new` panic on the same input: keep them for names, values and statuses written in the code.

[All error codes](README.md)
"#),
    (1120, r#"# GIONG-E1120: request refused: the server's memory budget for requests is full

Sent by giong-http's server in the body of a `503 Service Unavailable` (with `Retry-After: 1` and `Connection: close`) over HTTP/1.1; over HTTP/2 the request's stream is reset with `REFUSED_STREAM` (over HTTP/3 with `H3_REQUEST_REJECTED`), which carries no text. In code: `giong::error::Code::HttpServerBusy`. Each worker also says on stderr, at most once a minute, how many requests it refused:

```text
giong-http: GIONG-E1120 refused 37 request(s) on this worker: the requests it receives already hold 33554432 bytes, its max_buffered_request_bytes; see docs/errors/E1120.md
```

## What happened

The server receives a request in full (head and body) before calling its handler, unless the handler reads the body as a stream. The requests one worker is receiving share a budget, `Server::max_buffered_request_bytes`: by default 64 MiB per worker, or a quarter of the process's cgroup memory limit divided among the workers if that is less (32 MiB for one worker in a 128 MiB container). The request would have taken the worker past it, so the server refused it without calling the handler, and without reading its body if its `Content-Length` already did not fit.

Bytes count as they arrive and until the request is dropped by its handler. Over HTTP/1.1 the first 4 KiB of each request do not count, so small requests keep being served while large uploads fill the budget; over HTTP/2 and HTTP/3 the first 4 KiB of each request's head, as decoded, do not count, and the rest does (1.6.26 and earlier did not count heads there at all: a client that named one 4 KiB field sixteen times on each of a connection's hundred streams, sixteen bytes a stream, made the server hold 6.4 MiB per connection outside the budget). Without the budget, a few hundred clients sending large bodies slowly could make the process run out of memory (in a container: be killed by the kernel's OOM killer) and take every other client with it.

A request larger than the whole budget gets `413 Content Too Large` instead, since retrying it cannot help.

## How to fix it

- If the client is yours: retry after the `Retry-After` delay. HTTP/2 clients retry refused streams by themselves; giong-http's own client does.
- If many legitimate uploads arrive at once and the machine has the memory: raise `Server::max_buffered_request_bytes`. Size it so that the workers times this limit, plus what the connections cost on their own, fits the container's memory limit with room for the rest of the program (see "Sizing memory" in `docs/DEPLOYMENT.md`).
- For large uploads, read the body as it arrives instead of in full: return a limit from `Handler::stream_body` (giong-web: `Router::stream_bodies`) and write the pieces to a file or another service as they come. Such bodies hold one piece at a time and do not count against the budget.
- Lower `Server::max_body_size` if requests that large are not expected: the same budget then holds more requests.
- If the requests are an attack (many connections sending bodies slowly, or many streams with heads just under `max_head_size`), the refusals are the intended outcome: the server stays up and keeps answering other requests. Lower `request_timeout` to free the budget sooner, and rate-limit at the load balancer.

[All error codes](README.md)
"#),
    (1121, r#"# GIONG-E1121: connection refused: the server is low on memory

Sent by giong-http's server in the body of a `503 Service Unavailable` (with `Retry-After: 1` and `Connection: close`) to a new connection without TLS; a new TLS connection is closed before its handshake instead, since nothing can be said to it before. In code: `giong::error::Code::HttpServerLowMemory`. Each worker also says on stderr, at most once a minute, how many connections it refused:

```text
giong-http: GIONG-E1121 refused 812 connection(s) on this worker: less than 51 MiB of memory is left to the process, its min_free_memory; see docs/errors/E1121.md
```

## What happened

Before it takes on a new connection, the server checks how much memory is left to the process: the smaller of what its cgroup allows (a container's memory limit, systemd's `MemoryMax`: `memory.max`, or `memory.high` if lower, less what the cgroup uses apart from page cache the kernel can reclaim) and what the machine has (`MemAvailable`; on macOS, which has no cgroups, its free and inactive pages). Less than `Server::min_free_memory` was left, so the server accepted the connection and closed it at once. The connections it already had are served as before, and new ones are taken on again as soon as memory is freed.

Every connection costs memory even while idle (about 1.2 KiB over HTTP/1.1, 2.5 KiB over HTTP/2, 5.0 KiB over HTTPS, 6.2 KiB over HTTP/2 with TLS, and about 4 KiB of kernel socket memory, which a cgroup v2 limit counts). Without this check, enough connections fill the memory the process may use and the kernel's out-of-memory killer ends it, with every connection it holds. The default reserve is a tenth of the memory limit (of the machine's memory without a cgroup limit), at least 16 MiB and at most 256 MiB.

## How to fix it

- If the client is yours: retry after the `Retry-After` delay, preferably at another instance.
- If the connections are legitimate: the server needs more memory for them. Raise the container's memory limit, or run more instances behind the load balancer. Lowering `Server::max_connections` makes the server stop accepting before memory runs low (new clients then wait in the listen queue instead of being refused); see "Sizing memory" in `docs/DEPLOYMENT.md`.
- If memory is held by something other than connections (a cache, a large handler), find and bound it: the refusals only protect the process, they do not free memory.
- If the program allocates large amounts outside its connections and those allocations must still find room, raise `Server::min_free_memory`. `0` turns the check off, which brings back the out-of-memory kill.
- If the connections are an attack (many idle connections), the refusals are the intended outcome: the server stays up and keeps serving its other clients. Lower `idle_timeout` to free memory sooner, and rate-limit connections at the load balancer.

[All error codes](README.md)
"#),
    (1122, r#"# GIONG-E1122: invalid HTTP trailer field

Raised by giong-http's `Trailers::field`, for a trailer field that cannot be sent as written. In code: `giong::error::Code::HttpInvalidTrailer`.

## What happened

One of these:

- The field name is not a token: it is empty, or has a space, a colon or another character a field name cannot have.
- The field is one that means nothing after a body, because it describes the framing, routing, credentials or connection of the message: `content-length`, `transfer-encoding`, `content-encoding`, `content-type`, `content-range`, `trailer`, `te`, `host`, `connection`, `keep-alive`, `proxy-connection`, `upgrade`, `authorization`, `proxy-authorization`, `cookie`, `set-cookie`, `cache-control`, `expect`, `max-forwards`, `range`.
- The value has a line break or another control character (a tab is allowed). A line break in a value would end the field and start another one.

The message names the field and where the bad byte is, without repeating the value.

## How to fix it

- Send a field about the message itself as a header, before the body.
- Encode a value that can hold any byte before putting it in a trailer field: percent-encoding for text (as gRPC does for `grpc-message`), base64 for binary data.
- Check values that come from outside the program, and end the body without the field (or abort it) when they are not valid.

[All error codes](README.md)
"#),
    (1123, r#"# GIONG-E1123: connection not accepted: the server is out of file descriptors

Said on stderr by giong-http's server, at most once a minute on each worker, when it could not accept a new connection because the process holds as many open files as it may. In code: `giong::error::Code::HttpServerOutOfFiles`.

```text
giong-http: GIONG-E1123 could not accept 37 connection(s) on this worker: Too many open files (os error 24) (open files: 1024, hard limit 1024); new clients wait in the listen queue until a connection closes. Raise the hard limit on open files (docker run --ulimit nofile=, LimitNOFILE= in systemd) or lower max_connections; see docs/errors/E1123.md
```

## What happened

Every connection is a file descriptor, and so is every open file, socket and pipe of the process. `accept` failed with `EMFILE`: the process holds as many as its soft `RLIMIT_NOFILE` (`ulimit -n`) allows. Or, rarer, with `ENFILE`: the whole system holds as many as `fs.file-max` allows. The server keeps serving the connections it has and tries again 50 ms later; new clients wait in the listen queue, and those that wait longer than their own timeout give up. Nothing else reports it: the clients see a connection that never answers.

On Linux, giong raises the soft limit to the hard one when a runtime is built (`Builder::raise_open_files_limit`), so the limit that was reached is the hard one, or a soft one the program set after that. containerd starts containers at 1,024 soft and 524,288 hard, which giong raises past; a hard limit of 1,024 (`docker run --ulimit nofile=1024:1024`, `LimitNOFILE=1024`) stays.

## How to fix it

- If the server should hold more connections: raise the hard limit where the process starts: `docker run --ulimit nofile=65536:65536`, `ulimits` in Docker Compose, `LimitNOFILE=65536` in a systemd unit, `/etc/security/limits.conf` for a login shell. In Kubernetes the container runtime sets it for every container on the node.
- If the program lowered its own soft limit, or turned off `raise_open_files_limit`, raise the soft limit or leave it to giong.
- To stop accepting before the limit, lower `Server::max_connections` (per worker) so that the workers' connections and the program's other files fit under it: new clients then wait in the listen queue by design, and the program's own files (database connections, log files) still open.
- If the descriptors are not connections (a leak: files or sockets the program opens and never closes), find them: `ls -l /proc/<pid>/fd`, or giong-mcp's `overview`, which warns when four fifths of the limit are open.
- `ENFILE`: the machine as a whole is out of file descriptors; raise `fs.file-max`, or find the process that holds them.

[All error codes](README.md)
"#),
    (1124, r#"# GIONG-E1124: connection refused: the client's address has too many connections open

Sent by giong-http's server in the body of a `429 Too Many Requests` (with `Retry-After: 1` and `Connection: close`) to a new connection without TLS; a new TLS connection is closed before its handshake instead, since nothing can be said to it before. In code: `giong::error::Code::HttpServerAddressLimit`. Each worker also says on stderr, at most once a minute, how many connections it refused and the last address refused:

```text
giong-http: GIONG-E1124 refused 3120 connection(s) on this worker from addresses that had 64 open, its max_connections_per_ip, the last from 203.0.113.7; see docs/errors/E1124.md
```

## What happened

The server was given `Server::max_connections_per_ip`, and a client that already had that many connections open on the worker opened another. An IPv4 address counts as one client, and so does an IPv6 /64 network (an IPv4 address mapped into IPv6 counts as that IPv4 address). The connection was refused before an idle connection was asked to make room for it; the client's other connections, and every other client, are served as before. Like `max_connections`, the limit applies to each `serve` call, normally one per worker.

Without the limit, one client can take every place under `max_connections`: a connection that has not sent a request is never closed to make room for a new client, since its client would not retry a request lost on it, so connections that send nothing keep new clients waiting in the listen queue until `idle_timeout` (or `first_request_timeout`) closes them.

## How to fix it

- If the client is yours: it opens more connections than it needs. Reuse connections (HTTP keep-alive, one HTTP/2 connection), or bound its pool.
- If many people share the address (carrier-grade NAT, an office, a VPN exit): raise the limit. A browser opens up to 6 HTTP/1.1 connections to a host, and one over HTTP/2.
- If every connection comes from a load balancer or a reverse proxy: the limit counts the proxy, not the clients behind it. Turn it off (`max_connections_per_ip(0)`) and limit clients at the proxy, or set it above what the proxy opens.
- If the connections are an attack, the refusals are the intended outcome. `Server::first_request_timeout` frees the places of connections that send nothing sooner; block the address at the firewall or the load balancer if it keeps coming.

[All error codes](README.md)
"#),
    (1125, r#"# GIONG-E1125: invalid WebSocket handshake

Sent by giong-http's `websocket::upgrade` in the body of the answer to a request that asked for a WebSocket and cannot have one. In code: `giong::error::Code::WebSocketHandshake`.

| Answer | Why |
|---|---|
| `400 Bad Request` | not a `GET`, not HTTP/1.1, a body, no `Upgrade: websocket` or `Connection: Upgrade`, or a `Sec-WebSocket-Key` that is not 16 bytes in base64 |
| `426 Upgrade Required` (with `Sec-WebSocket-Version: 13`) | a `Sec-WebSocket-Version` other than 13 |
| `403 Forbidden` | an `Origin` the endpoint does not allow |

## What happened

RFC 6455 (section 4.2.1) lists what an opening handshake must hold, and the request missed one of them. The `403` is giong's own rule: by default a WebSocket endpoint takes only browsers on a page of its own host (the `Origin`'s host and port are the request's `Host`), because a browser sends the user's cookies with a WebSocket request from any site, and a page on another site could otherwise talk to the endpoint as the user (cross-site WebSocket hijacking). Requests without an `Origin` (programs, not browsers) are allowed.

## How to fix it

- `403` and the page is yours, on another origin: list it with `websocket::Config::allow_origin("https://app.example.com")`. Use `any_origin()` only for an endpoint that does not rely on cookies or other ambient credentials.
- `400` from a client of yours: send `GET` over HTTP/1.1 with `Upgrade: websocket`, `Connection: Upgrade`, `Sec-WebSocket-Version: 13` and a fresh random 16-byte key in base64, as every WebSocket library does. A proxy in between must pass `Upgrade` and `Connection` on (nginx: `proxy_http_version 1.1` and `proxy_set_header Upgrade $http_upgrade; proxy_set_header Connection "upgrade";`).
- `426`: the client speaks an old draft of the protocol; upgrade it.
- Check `websocket::is_upgrade(&req)` first to serve ordinary requests on the same path.

[All error codes](README.md)
"#),
    (1126, r#"# GIONG-E1126: WebSocket protocol error

Returned by `WebSocket::recv` (giong-http). In code: `giong::error::Code::WebSocketProtocol`. giong sent close code 1002 and the connection ended; the message names the rule broken.

## What happened

The peer sent something RFC 6455 forbids: a reserved bit set without an extension that defines it, a reserved opcode, a frame from a client without a mask (or from a server with one), a control frame (close, ping, pong) that is fragmented or over 125 bytes, a continuation frame with no message to continue or a new message before the last one ended, a 64-bit length with its top bit set, or a close frame whose code may not be sent or whose payload is one byte.

## How to fix it

- If the peer is your own code writing frames by hand, compare what it sends with RFC 6455 section 5; using a WebSocket library is simpler.
- If the peer is a library, a proxy between the two may be rewriting the stream: connect directly to check.
- Nothing to fix on the server: a peer that breaks the protocol is closed, as the RFC asks.

[All error codes](README.md)
"#),
    (1127, r#"# GIONG-E1127: WebSocket text is not valid UTF-8

Returned by `WebSocket::recv` (giong-http). In code: `giong::error::Code::WebSocketInvalidUtf8`. giong sent close code 1007 and the connection ended.

## What happened

A text message, or the reason in a close frame, was not valid UTF-8. RFC 6455 requires both to be UTF-8 and a peer to fail the connection when they are not. giong checks text as it arrives, so a message is refused at the first frame that cannot become valid UTF-8, without waiting for the rest of it.

## How to fix it

- Send bytes that are not text as binary messages (`Message::Binary`, `ws.send(&bytes[..])`).
- If the text comes from a file or a database, decode it to UTF-8 before sending it.

[All error codes](README.md)
"#),
    (1128, r#"# GIONG-E1128: WebSocket message too large

Returned by `WebSocket::recv` (giong-http). In code: `giong::error::Code::WebSocketTooLarge`. giong sent close code 1009 and the connection ended.

## What happened

A message was larger than `websocket::Config::max_message_size` (1 MiB by default), counting every frame of a fragmented message and, with permessage-deflate, its size once decompressed. giong refuses it as soon as a frame header shows it would pass the limit, before the bytes arrive, so a peer cannot make the server hold more than the limit.

## How to fix it

- If messages this large are expected, raise the limit: `Config::new().max_message_size(16 << 20)`. Each connection may then hold up to that much while a message arrives.
- Otherwise the peer sends more than the protocol between the two allows: split large payloads into several messages, or send them over HTTP instead.

[All error codes](README.md)
"#),
    (1129, r#"# GIONG-E1129: WebSocket closed

Returned by `WebSocket::send`, `send_frame`, `queue` and `close` (giong-http). In code: `giong::error::Code::WebSocketClosed`.

## What happened

The connection cannot send anything more: a close frame was sent or received, the connection failed (a write error, or a task dropped in the middle of writing a frame), or the `on_open` future returned and the connection was closed. A clone of the `WebSocket` kept elsewhere, such as in a list of subscribers, sees this once its connection is gone.

## How to fix it

- Remove closed connections from shared lists: check `ws.is_closed()`, or drop the connection when `send` or `queue` fails.
- Do not drop a `send` future part-way (for instance under a `timeout`): what was written of the frame is then unknown, and nothing more can follow it. Bound the queue with `max_queued_bytes` and use `queue` instead.

[All error codes](README.md)
"#),
    (1130, r#"# GIONG-E1130: WebSocket closed without a close frame

Returned by `WebSocket::recv` (giong-http). In code: `giong::error::Code::WebSocketAbnormalClose`. RFC 6455 calls this close code 1006; it is never sent on the wire.

## What happened

The peer's side of the connection ended without the closing handshake: the user closed a tab or lost the network, the client crashed, or a proxy or load balancer in between dropped the connection (often after its own idle timeout).

## How to fix it

- Usually nothing: treat it as the peer going away, and clean up as for a normal close.
- If it happens to connections that should stay open, look at the proxies in between: their idle timeouts must be longer than the time between messages, or let giong's pings (sent after half of `Config::idle_timeout`) keep the connection busy.
- If the client is yours, close with `ws.close(...)` (or the library's close) before exiting.

[All error codes](README.md)
"#),
    (1131, r#"# GIONG-E1131: WebSocket peer stopped answering

Returned by `WebSocket::recv` (giong-http). In code: `giong::error::Code::WebSocketTimeout`. giong sent close code 1001 and the connection ended.

## What happened

Nothing arrived from the peer for `websocket::Config::idle_timeout` (120 s by default). giong sends a ping after half of it; a peer that is still there answers with a pong automatically, so the timeout means the peer is gone, frozen or behind a network that lost the connection without telling either side.

## How to fix it

- Raise the timeout if peers legitimately go quiet for longer and cannot answer pings in time (`Config::new().idle_timeout(Duration::from_secs(600))`).
- If the client is yours, make sure it answers pings (every WebSocket library does unless told not to) and that its event loop is not blocked.

[All error codes](README.md)
"#),
    (1132, r#"# GIONG-E1132: cannot decompress WebSocket message

Returned by `WebSocket::recv` (giong-http). In code: `giong::error::Code::WebSocketCompression`. giong sent close code 1007 and the connection ended.

## What happened

The peer agreed to permessage-deflate (RFC 7692) and sent a message marked compressed whose payload is not valid deflate data, or whose data refers back past what the agreed window holds.

## How to fix it

- If the client is yours, check its permessage-deflate settings: a client that keeps its compression window from one message to the next must not have agreed to `client_no_context_takeover` (which giong asks for with `Compression::Shared`).
- To rule compression out, turn it off: `Config::new().compression(Compression::Off)` (the default).

[All error codes](README.md)
"#),
    (1133, r#"# GIONG-E1133: WebSocket send queue full

Returned by `WebSocket::queue` (giong-http). In code: `giong::error::Code::WebSocketQueueFull`. The frame was not queued; the connection stays open.

## What happened

The connection already had `websocket::Config::max_queued_bytes` (1 MiB by default) waiting to be written: its peer reads slower than frames are queued for it (a slow network, a busy or stalled client). `queue` never waits, so it refuses instead of letting one slow peer hold unbounded memory.

## How to fix it

- For broadcast data where the latest value is what matters, drop the frame for this peer; it catches up with the next ones.
- For data every peer must get, close slow peers (`ws.close(CloseCode::TRY_AGAIN_LATER, "too slow")`) and let them reconnect and resynchronise, or use `send`, which waits for room.
- Raise `max_queued_bytes` for bursts that are larger than the default but bounded.

[All error codes](README.md)
"#),
    (1134, r#"# GIONG-E1134: WebSocket upgrade refused

Returned by `Client::websocket(...).connect()` (giong-http's client). In code: `giong::error::Code::WebSocketConnect`. The error's kind is `ErrorKind::WebSocket`, and `status()` gives the server's status when there was one.

## What happened

The server did not open the WebSocket: it answered with another status than `101 Switching Protocols` (for instance `403` for an `Origin` it does not allow, `404` for a path with no WebSocket, `426` for a version it does not speak), or with a `101` that does not complete the handshake: no `Upgrade: websocket` or `Connection: Upgrade`, a `Sec-WebSocket-Accept` that does not match the key sent, or a subprotocol or extension that was not offered.

## How to fix it

- Check the URL (`ws://` or `wss://`, the path) and the status in the error.
- `403` from a giong server: the server allows only its own origin; send no `Origin` header, or have the server list yours with `Config::allow_origin`.
- A `101` that does not complete the handshake usually comes from a proxy or a server that does not speak RFC 6455; connect directly to check.

[All error codes](README.md)
"#),
    (1135, r#"# GIONG-E1135: the server is overloaded

Sent by giong-http's server when `Server::max_queue_delay` is set and a worker refuses a request because work waits too long for it. Over HTTP/1.1 the request gets `503 Service Unavailable` with `Retry-After: 1` and this code in its body (the connection stays open, unless the request's body was still to be read); over HTTP/2 the stream is reset with `REFUSED_STREAM`, over HTTP/3 with `H3_REQUEST_REJECTED`. While a worker refuses requests, it refuses the same share of new connections at once: a plain connection gets the `503` and is closed, a TLS connection is closed before its handshake. In code: `giong::error::Code::HttpServerOverloaded`. Each worker also says on stderr, at most once a minute, how many requests it refused:

```text
giong-http: GIONG-E1135 refused 3120 request(s) on this worker: the time ready work waits for it (84 ms) stayed above max_queue_delay (20 ms), and it admits 35% of new requests; see docs/errors/E1135.md
```

## What happened

Each worker serves its connections in turns. With more work than it can do, ready work waits behind the rest and every request gets later, long before a fixed limit such as `max_connections` trips. With `max_queue_delay` set, the worker measures that wait with a timer that should fire every few milliseconds: how late the timer runs, or, if longer, how long the worker has gone without running out of work (requests can also wait in the kernel, where no timer sees them, and they wait no longer than the worker has been busy). The wait stayed above `max_queue_delay` for 100 ms, so the worker now admits only part of the new requests, and cuts the share faster the longer the wait. Requests it admitted are served to the end. While the wait is below `max_queue_delay` again, it admits more, and all of them within half a second.

Refusing early keeps the requests it does serve within their deadline, instead of answering all of them too late. Nothing was done for a refused request, so it is safe to send again, even when it is not idempotent.

giong-mcp's `sources` tool shows, for each worker, the wait it measured, its target, the share it admits and how many it refused (`giong-http overload control`).

## How to fix it

- If the client is yours: retry after the `Retry-After` delay, preferably at another instance. An HTTP/2 or HTTP/3 client can retry a refused stream at once on another connection.
- If the load is legitimate: the server needs more capacity. Run more workers (`giong::Builder::workers`) or more instances behind the load balancer.
- If one worker refuses while the others are idle: its connections are unevenly spread, or one task holds it. `Builder::hang_guard` reports a task that blocks its worker (`GIONG-E0027`); move blocking calls to `giong::spawn_blocking` and long computations to `giong::spawn_compute`.
- If requests are refused at a load the server should take: `max_queue_delay` is shorter than one normal turn of the worker's ready tasks. Raise it (10 to 50 ms suits most APIs), keeping it below the clients' timeout.
- `Duration::ZERO` turns it off: requests then wait as long as it takes, and past the clients' timeouts the server works on answers nobody waits for.

[All error codes](README.md)
"#),
    (1201, r#"# GIONG-E1201: invalid route pattern

Raised by giong-web as a panic, when a route is added to a `Router` (`get`, `post`, `route`, `nest`...). The panic points at the line that added it. In code: `giong::error::Code::WebInvalidRoute`.

## What happened

The pattern is not one the router understands. The message quotes the pattern and says what is wrong with it: it does not start with `/`, it has an empty segment (`//`), a segment mixes text and a parameter (`/files/{name}.json`), a parameter name is not letters, digits and `_`, a name appears twice, a catch-all is not the last segment, a segment has characters that a path cannot hold unencoded, or a segment is `:` followed by a parameter name (`/hello/:name`), the way other routers write a parameter: giong-web would match it as plain text, so it refuses it. A `:` anywhere else in a segment (`/a:b`, `/:`, `/:1`) is plain text. `nest` also refuses a prefix that ends with `/` or with a catch-all.

## How to fix it

- Write each segment as plain text, one parameter `{name}`, or, last, one catch-all `{*name}`: `/users/{id}`, `/files/{*path}`.
- Write a parameter in braces, not after a colon: `/hello/{name}`, not `/hello/:name`. The message gives the pattern written that way.
- Write text as it is, not percent-encoded: `/café` cannot be a route, `/cafe` can. The router decodes `%XX` in the request's path before comparing.
- To match a file extension, take the whole segment as a parameter (`/files/{name}`) and check the ending in the handler.
- Give nested routers a prefix without a trailing slash: `nest("/api", router)`. The nested router's `/` route then answers `/api`.
- A pattern has at most 16 parameters.

[All error codes](README.md)
"#),
    (1202, r#"# GIONG-E1202: route added twice

Raised by giong-web as a panic, when a route is added to a `Router` that already has one with the same method and pattern. In code: `giong::error::Code::WebDuplicateRoute`.

## What happened

Two routes would answer exactly the same requests: same method, and the same pattern once parameter names are left out (`/users/{id}` and `/users/{name}` are the same). The message names both and where the first one was added. It also happens when `nest` brings in a route that the outer router has already.

## How to fix it

- Remove one of the two routes, or give them different paths.
- Different parameter names at the same place do not make different routes: the router cannot tell `{id}` from `{name}` in a path. Use one route and read the parameter as one type, or use different text before it (`/users/by-id/{id}`, `/users/by-name/{name}`).
- Routes that differ only in the method are fine: `get("/users", ...)` and `post("/users", ...)`.

[All error codes](README.md)
"#),
    (1203, r#"# GIONG-E1203: no route for the path

Raised by giong-web for a request whose path matches no route: answered with `404 Not Found`. In code: `giong::error::Code::WebNoRoute`.

## What happened

No route's pattern matches the request's path, whatever the method. Paths are matched exactly: a trailing slash makes a different path, case matters, and the query string is not part of the path. When the same path with or without a trailing slash has a route, the detail says so (`did you mean /users?`).

## How to fix it

- For the client: check the path against the service's routes, including the trailing slash and the version prefix (`/api/v1/...`).
- For the service: make sure the route is added to the router that is built and served, with the prefix you expect if it sits in a nested router.

[All error codes](README.md)
"#),
    (1204, r#"# GIONG-E1204: method not allowed

Raised by giong-web for a request whose path has routes but none for its method: answered with `405 Method Not Allowed`. In code: `giong::error::Code::WebMethodNotAllowed`.

## What happened

The path matches at least one route, but none of them is for the request's method. The response's `Allow` header lists the methods the path does take; `HEAD` is answered by a `GET` route and `OPTIONS` by the router itself, so they are always listed where they apply.

## How to fix it

- For the client: use one of the methods in `Allow`.
- For the service: add a route for the method, such as `.put("/users/{id}", update)`.

[All error codes](README.md)
"#),
    (1205, r#"# GIONG-E1205: invalid path or query parameter

Raised by giong-web's `Req::param`, `Req::query_param` and `Req::query`: answered with `400 Bad Request`. In code: `giong::error::Code::WebBadParameter`.

## What happened

A path or query parameter could not be read as the type the handler asked for, a required query parameter is missing, or the value is not valid percent-encoded UTF-8. The detail names the parameter, quotes the value (cut at 64 characters) and says what was expected, such as ``path parameter `id`: cannot read "abc" (invalid digit found in string); expected an unsigned integer``.

## How to fix it

- For the client: send the parameter in the form the detail asks for. Percent-encode reserved characters in values (`%20` or `+` for a space in a query string, `%2F` for a `/` inside a path parameter).
- For the service: an `Option` field or `query_param` returning `None` makes a parameter optional; use `unwrap_or` for a default. With `Req::query`, a key given twice is an error, and lists are not supported.

[All error codes](README.md)
"#),
    (1206, r#"# GIONG-E1206: the route has no such parameter

Raised by giong-web's `Req::param`: answered with `500 Internal Server Error`. The client gets only the code; the server's log has the route and the name. In code: `giong::error::Code::WebNoSuchParameter`.

## What happened

The handler asked for a path parameter that the route which matched does not have: usually a misspelt name (`req.param("idd")` for `/users/{id}`), or a handler shared by several routes that do not all have the parameter. This is a bug in the service, not in the request.

## How to fix it

- Use one of the names in braces in the route's pattern. The log line names the pattern.
- A handler used by several routes can check `req.route()` before asking, or take the value from the query string instead.

[All error codes](README.md)
"#),
    (1207, r#"# GIONG-E1207: unreadable request body

Raised by giong-web's `Req::json` and `Req::form` (feature `serde`): answered with `400 Bad Request` for a body that is not valid JSON, or a form that is not valid percent-encoding, and `422 Unprocessable Content` for one of the wrong shape. In code: `giong::error::Code::WebBadBody`.

## What happened

The body could not be turned into the type the handler expects. The detail quotes serde_json with the line and column: a syntax error or a body cut short (`400`), or a missing field, an unknown variant, a string where a number belongs (`422`). For a form it names the field.

## How to fix it

- For the client: send JSON that matches the API's schema: every required field, each with its type. An empty body is not valid JSON; send `{}` for an object with only optional fields. In a form, write a `%` as `%25`, a `&` as `%26` and a `+` as `%2B`; each field appears once.
- For the service: make fields that may be absent `Option`, or give them `#[serde(default)]` (a checkbox that is not checked is not sent at all). A form whose fields may repeat is read as `Vec<(String, String)>`. Bodies larger than the server's `max_body_size` (1 MiB by default) are refused with `413` before the handler runs.

[All error codes](README.md)
"#),
    (1208, r#"# GIONG-E1208: unsupported Content-Type

Raised by giong-web's `Req::json`, `Req::form` (feature `serde`) and `Req::multipart`: answered with `415 Unsupported Media Type`. In code: `giong::error::Code::WebUnsupportedMediaType`.

## What happened

The handler reads the body as JSON, but the request's `Content-Type` is not a JSON type, or it has none. `application/json`, with or without parameters such as `charset=utf-8`, and `application/*+json` types (such as `application/merge-patch+json`) are accepted.

Likewise `Req::form` takes only `application/x-www-form-urlencoded`, what an HTML form sends, and `Req::multipart` only `multipart/form-data`, what a form with files sends. The detail says which one was expected.

## How to fix it

- For the client: send `Content-Type: application/json` with a JSON body. Some tools default to `application/x-www-form-urlencoded` (`curl -d`): add `-H 'Content-Type: application/json'`, or use `curl --json`.
- For an HTML form with a file input: write `<form method="post" enctype="multipart/form-data">` and read it with `Req::multipart`; without the `enctype` the browser sends only the file's name, for `Req::form`.

[All error codes](README.md)
"#),
    (1209, r#"# GIONG-E1209: no response in time

Raised by giong-web's `Timeout` middleware: answered with `503 Service Unavailable`. In code: `giong::error::Code::WebTimeout`.

## What happened

The handler, with the middleware after `Timeout`, did not produce a response within the limit given to `Timeout::new`. Its future was dropped, so nothing in the service waits any longer, but work it had sent elsewhere may still run to its end: a statement sent to PostgreSQL or MySQL, a command sent to Redis, a request another service has already received. The detail gives the limit.

## How to fix it

- For the client: try again later, with a backoff.
- For the service: find what the handler waits for, such as a slow query, a pool with no free connection, or an upstream API; the log line of the request shows the route and the time. Give the dependencies their own, shorter timeouts so that their errors are clearer than this one, and raise the limit only for routes that really need longer (with a nested router and its own `Timeout`).

[All error codes](README.md)
"#),
    (1210, r#"# GIONG-E1210: the handler failed

Raised by giong-web when a handler or middleware returns an error that is not meant for the client (any error turned into `giong_web::Error` with `?`, or `Error::internal`): answered with `500 Internal Server Error`. In code: `giong::error::Code::WebInternal`.

## What happened

The handler failed for a reason of its own: a bug, a query error, a file that is missing. The client gets this code and a generic detail; the cause is written to the log, in the `Logger` middleware's line for the request, or, without a logger, in an `error` line on standard error. Both carry the request id when the `RequestId` middleware runs.

## How to fix it

- For the client: report the failure with the request id from the response (`X-Request-Id` and the body's `request_id`).
- For the service: find the request's line in the log by its id and read `error.cause`. Errors the client can do something about deserve their own status and code, such as `Error::not_found("user_not_found", ...)` or `Error::conflict(...)`, instead of becoming a `500`.

[All error codes](README.md)
"#),
    (1211, r#"# GIONG-E1211: a service the handler needs is unavailable

Raised by giong-web when a handler returns, with `?`, an error that means a dependency is unreachable or overloaded, or calls `Error::unavailable`: answered with `503 Service Unavailable` and `Retry-After: 1`. In code: `giong::error::Code::WebUnavailable`.

## What happened

A database, cache or other HTTP service the handler needs did not answer in time or could not be reached: giong's codes for a failed connection, a closed connection, a pool with no free connection, or a timeout (`GIONG-E1102`, `E1103`, `E3002`, `E3008`, `E3009`, `E3102`, `E3108`, `E3109`, `E3202`, `E3208`, `E3209`, `E3211`, `E3213`). The same request may well work moments later, so the client is told to retry. The cause goes to the log, never to the client.

## How to fix it

- For the client: retry after the time in `Retry-After`, with a backoff.
- For the service: the log's `error.cause` names the dependency and its own code, whose page says what to do: check that it runs and is reachable, and size its pool for the load.

[All error codes](README.md)
"#),
    (1212, r#"# GIONG-E1212: cross-origin request refused

Raised by giong-web's `Cors` middleware for a CORS preflight request: answered with `403 Forbidden`. In code: `giong::error::Code::WebCorsRejected`.

## What happened

A browser asked, with an `OPTIONS` preflight, whether a page from another origin may send a request, and the answer is no: the page's origin is not allowed, or the method, or one of the headers it wants to send. The detail says which. Browsers do not show this response to the page, only in the developer tools, and then block the request.

## How to fix it

- For the service: add the page's origin with `Cors::allow_origin` (exactly as the browser sends it: scheme, host and port, no path), the method with `allow_methods`, and the header with `allow_headers` (`content-type` for JSON bodies, `authorization` for bearer tokens).
- For a public API without cookies, `Cors::allow_any_origin()` allows every origin.

[All error codes](README.md)
"#),
    (1213, r#"# GIONG-E1213: invalid giong-web setting

Raised by giong-web as a panic, when a middleware is built with settings that cannot work: `Cors`, `Compression`, `Timeout`, `RequestId`. The panic points at the line. `files::Dir` raises it as the logged cause of a `500` when its directory cannot be opened. In code: `giong::error::Code::WebConfig`.

## What happened

A setting is out of range or contradicts another, so the middleware could never behave as written: `Cors` allowing every origin with credentials (browsers refuse it, and it would let any site act as the signed-in user), an origin with a path or a trailing slash, the `null` origin; a compression level outside 1 to 9; a zero timeout; a header name that is not one. The message names the setting.

## How to fix it

- For `files::Dir`: create the directory, or give `Dir::new` the right path. One that is not absolute starts at the directory the program runs in, which for a service is often `/`.
- Follow the message's fix. For CORS with cookies, list the origins with `allow_origin` instead of `allow_any_origin`.
- Write origins as the browser sends them: `https://app.example.com`, `http://localhost:5173`.

[All error codes](README.md)
"#),
    (1214, r#"# GIONG-E1214: malformed multipart/form-data body

Raised by giong-web's `Req::multipart`, answered with `400 Bad Request`. In code: `giong::error::Code::WebBadMultipart`.

## What happened

The request said it carries a form (`Content-Type: multipart/form-data`), but the body is not one that RFC 7578 allows:

- the `boundary` parameter is missing, empty, longer than 70 characters or has characters a boundary cannot have;
- the body has no boundary in its first 8 KiB, or ends before the closing boundary (`--boundary--`), often because the upload was cut short;
- a part has no `Content-Disposition: form-data; name="..."` header, has two of them, or has header lines that do not parse (folded lines, no `:`, control characters, not UTF-8);
- a boundary inside the body is followed by something other than a line break or `--`, which happens when the boundary also occurs in the data;
- a field read with `Field::text` is not UTF-8.

The detail says which.

## How to fix it

- On the client, let the HTTP library build the form (browsers, `FormData`, curl's `-F`, giong-http's client with a multipart body): it picks a boundary that does not occur in the data and writes every header a part needs.
- Send the whole body: a proxy or client that stops early leaves the form without its closing boundary.
- Read file parts with `Field::chunk` or `Field::bytes`, not `Field::text`.

[All error codes](README.md)
"#),
    (1215, r#"# GIONG-E1215: multipart/form-data body over its limits

Raised by giong-web's `Req::multipart`, answered with `413 Content Too Large`. In code: `giong::error::Code::WebMultipartTooLarge`.

## What happened

A form passed one of the limits of `MultipartLimits`, which keep an upload from holding a worker's memory or time without end:

- more parts than `max_parts` (1,000 by default);
- a field without a file name larger than `max_field_bytes` (1 MiB by default);
- a file larger than `max_file_bytes` (by default only the route's body limit applies);
- more than `max_header_bytes` (8 KiB) or 16 header fields in one part.

The detail names the limit. The whole body is also bounded by the route's limit: the server's `max_body_size`, or `Router::stream_bodies(max)` on a streaming route (`GIONG-E1111` past it).

## How to fix it

- If the form is meant to be that large, raise the limit for the route: `req.multipart_with(MultipartLimits::new().max_file_bytes(500 << 20))`, and serve the route from a router with `stream_bodies` so the upload is read as it arrives instead of held in memory.
- Otherwise the client sent more than the service accepts; tell its users the limit.

[All error codes](README.md)
"#),
    (1216, r#"# GIONG-E1216: too many requests

Raised by giong-web's `RateLimit` middleware, answered with `429 Too Many Requests`. In code: `giong::error::Code::WebRateLimited`.

## What happened

The client sent more requests than the route's rate limit allows: more than its burst at once, or more than `requests` per `per` over time. The response says when to come back and where the client stands:

- `Retry-After`: whole seconds until the next request would pass;
- `RateLimit-Policy: "<name>";q=<requests>;w=<seconds>`: the policy;
- `RateLimit: "<name>";a=0;w=<seconds>`: nothing left for now.

The two `RateLimit` fields are those of the IETF draft draft-ietf-httpapi-ratelimit-headers-12. Every response to a counted request carries `RateLimit` with what is left, so a client can slow down before it is refused.

## How to fix it

- As a client: wait `Retry-After` seconds before the next request, and spread requests out by watching `a` in `RateLimit`.
- As the service: if real clients hit the limit, raise `requests` or `burst` (`RateLimit::per_ip("api", 100, Duration::from_secs(60)).burst(20)`). Behind a proxy or load balancer, every request comes from the proxy's address and all clients share one limit: count by a header the proxy sets with `RateLimit::per_key` instead of `per_ip`.

[All error codes](README.md)
"#),
    (1217, r#"# GIONG-E1217: missing or invalid bearer token

Raised by giong-web's `Jwt` middleware and `Req::claims` (feature `jwt`), answered with `401 Unauthorized` and `WWW-Authenticate: Bearer`. In code: `giong::error::Code::WebUnauthorized`.

## What happened

The route needs a JSON Web Token in `Authorization: Bearer <token>`, and the request had none, or one that did not pass. The detail says which check failed:

- no token: `WWW-Authenticate: Bearer`, with no error code (RFC 6750);
- a token that is not a signed JWT, is over 8 KiB, or has `crit` header extensions;
- no key for the token's `alg` (or for its `kid`): the key decides the algorithm, so `alg: none` and a token signed with HMAC using a public key are refused here;
- a signature that does not match;
- no `exp`, or one that has passed; an `nbf` or `iat` in the future (each give or take the leeway, 60 s by default);
- another `iss` than `Jwt::issuer`; an `aud` that does not name `Jwt::audience`, or an `aud` when no audience is set;
- from `Req::claims`: no verified token on this request (no `Jwt` on the route, or `Jwt::optional` and no token sent), or claims that do not fit the type asked for.

Every refusal but the first carries `WWW-Authenticate: Bearer error="invalid_token"`.

## How to fix it

- As a client: get a fresh token from the issuer and send it as `Authorization: Bearer <token>`. An expired token is refused however good its signature.
- As the service: check that `JwtKeys` holds the issuer's current keys (its JWK Set, or the public key in PEM), that `issuer` and `audience` are spelled as the tokens spell them, and that the machine's clock is right. A handler that reads claims a token may lack should make those fields `Option` or `#[serde(default)]`.

[All error codes](README.md)
"#),
    (1218, r#"# GIONG-E1218: rate limit table full: requests passed uncounted

Written to standard error by giong-web's `RateLimit` middleware, as a JSON line with `"event":"rate_limit_table_full"`, at most once a minute per table. In code: `giong::error::Code::WebRateLimitTableFull`. No request fails with it.

## What happened

A `RateLimit` table holds at most `max_keys` keys (100,000 by default), so that its memory is bounded. A request with a new key (a client address, an API key) found the table full. Keys whose bucket had emptied were dropped first, but none had, so the request passed without being counted. The line's `uncounted` field says how many requests passed this way since the last line.

The table fails open on purpose: refusing new keys instead would let a flood of addresses lock out every client the table does not know yet.

## How to fix it

- If that many clients are real, raise the bound: `RateLimit::per_ip("api", 100, Duration::from_secs(60)).max_keys(1_000_000)`. Each key costs 16 bytes plus the hash table's spare room, about 25 bytes in all.
- If not, something is sending from many addresses or with many keys at once: limit it before the service (a firewall, a load balancer), or count by a key the client cannot choose freely, such as an authenticated user with `RateLimit::per_key`.
- A shorter window (`per`) also helps: keys empty sooner and are dropped sooner.

[All error codes](README.md)
"#),
    (1219, r#"# GIONG-E1219: cannot export traces to the collector

Written to standard error by giong-web's `Otlp` middleware (feature `otlp`), as a JSON line with `"event":"otlp"`, at most once a minute for the process. In code: `giong::error::Code::WebOtlpExport`. No request fails with it.

## What happened

A worker's exporter could not deliver a batch of spans to the OpenTelemetry collector: the connection failed or timed out (10 s by default, `OTEL_EXPORTER_OTLP_TIMEOUT`), or the collector answered with a status other than `2xx`. The message names the collector's URL and the cause, such as giong-http's `GIONG-E1102` for a refused connection.

The batch is dropped, not retried: the exporter never holds memory or slows requests for a collector that is away. With `Otlp::metrics`, `giong_otlp_export_failures_total` and `giong_otlp_spans_dropped_total` count what was lost.

The message can also be that a request ended outside a giong runtime, such as one that was dropped after `giong::block_on` had returned. No worker is there to send its span, which is dropped and counted too.

## How to fix it

- Check that the collector runs and listens for OTLP over HTTP at the URL in the message (port 4318 by default; 4317 is OTLP over gRPC, which giong-web does not speak).
- A `401` or `403`: set the header the collector or vendor wants, with `Otlp::header("authorization", ..)` or `OTEL_EXPORTER_OTLP_HEADERS`.
- A `413`: lower the batch size, `OTEL_BSP_MAX_EXPORT_BATCH_SIZE`.
- A request that ended outside a runtime: call `App::handle` inside it, and drop a request that is not finished there too, not after it.
- If traces are not wanted, unset `OTEL_EXPORTER_OTLP_ENDPOINT` so that `Otlp::from_env` returns `None`.

[All error codes](README.md)
"#),
    (1220, r#"# GIONG-E1220: invalid key for checking tokens

Raised by giong-web's `JwtKeys` (feature `jwt`) when a key is added: `ed25519_pem`, `ec_pem`, `rsa_pem` and `jwks` return it as an error. In code: `giong::error::Code::WebJwtKey`.

## What happened

The key given cannot be used to check tokens. The message says why:

- the text holds no PEM block, or not a public one: a `PRIVATE KEY` or a `CERTIFICATE` was given where the public key belongs;
- the PEM holds another kind of key than the method is for (`ec_pem` given an RSA key);
- a kind of key giong-web does not check tokens with: EC keys on curves other than P-256 and P-384 (`ES512` is not supported);
- an RSA key under 2,048 bits;
- a JWK Set that is not JSON or has no `"keys"` array, a key in it that is malformed (a coordinate of the wrong length, an `"oct"` key without an HMAC `"alg"` or under 32 bytes), an `"alg"` that does not fit its key, or no key that can be used at all.

## How to fix it

- Give the issuer's public key: `openssl pkey -in key.pem -pubout` writes it from a private key, and identity providers publish theirs as a JWK Set at the `jwks_uri` of their `/.well-known/openid-configuration`.
- Use the method for the key's kind, or `jwks` for a set of keys of any kinds.
- Replace keys that are too weak: RSA of 2,048 bits or more, HMAC secrets of 32 random bytes or more.

[All error codes](README.md)
"#),
    (1221, r#"# GIONG-E1221: invalid OpenTelemetry setting

Written to standard error by giong-web's `Otlp::from_env` (feature `otlp`), as a JSON line with `"event":"otlp"`, when an `OTEL_*` environment variable it reads does not parse. In code: `giong::error::Code::WebOtlpConfig`.

## What happened

The message names the variable. Depending on which one:

- a number (`OTEL_BSP_SCHEDULE_DELAY`, `OTEL_EXPORTER_OTLP_TIMEOUT`, ...) or `OTEL_TRACES_SAMPLER_ARG` that does not parse, or an unknown `OTEL_TRACES_SAMPLER`: its default is used;
- a pair in `OTEL_RESOURCE_ATTRIBUTES` or `OTEL_EXPORTER_OTLP_HEADERS` that is not `name=value`, or a header that is not valid: it is left out;
- an endpoint that is not an `http` or `https` URL, or a protocol other than `http/protobuf`: `from_env` returns `None` and no traces are exported.

## How to fix it

Correct the variable as the OpenTelemetry specification describes it (<https://opentelemetry.io/docs/specs/otel/configuration/sdk-environment-variables/>). giong-web speaks OTLP over HTTP with protobuf only: set `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf` or leave it unset, and point the endpoint at the collector's HTTP port (4318 by default).

[All error codes](README.md)
"#),
    (1222, r#"# GIONG-E1222: no such file

Raised by giong-web's `files`: answered with `404 Not Found`. In code: `giong::error::Code::WebNoSuchFile`.

## What happened

There is no file to answer with. The client learns no more than that; the error in the request's log line has the cause:

- the file does not exist, or the program may not read it;
- the path has a `..`, is absolute, or goes through a symbolic link (`GIONG-E0205`), which `files::Dir` refuses wherever it leads;
- its name, or a directory's on the way, starts with a `.`, such as `.env` or `.git`;
- it is a directory without an `index.html`, or no regular file.

## How to fix it

- For links: put the files themselves in the directory, or make the path given to `Dir::new` the link; that one is followed.
- For names that start with a `.`: `Dir::hidden(true)` serves them. Look first at what the directory holds.
- For a single-page application whose router handles the path: `Dir::fallback("index.html")`.

[All error codes](README.md)
"#),
    (1223, r#"# GIONG-E1223: the range is past the end of the file

Raised by giong-web's `files`: answered with `416 Range Not Satisfiable`. In code: `giong::error::Code::WebRangeNotSatisfiable`.

## What happened

The request's `Range` starts at or after the end of the file. `Content-Range: bytes */<length>` in the answer says how long the file is. A download tool gets this when it asks for the rest of a file it already has all of (`curl -C -`), or when the file has become shorter.

## How to fix it

- For the client: compare the length it has with the one in `Content-Range`. The same: the download is complete. Otherwise get the file again without `Range`.
- Send `If-Range` with the `ETag` of the first answer: if the file has changed, the whole new one comes instead of a part that does not fit.

[All error codes](README.md)
"#),
    (1224, r#"# GIONG-E1224: the file has changed

Raised by giong-web's `files`: answered with `412 Precondition Failed`. In code: `giong::error::Code::WebFileChanged`.

## What happened

The request asks for one version of the file, by its `ETag` in `If-Match` or by its date in `If-Unmodified-Since`, and the file is another by now. Download managers that fetch a file in parts send these so that no part comes from another version.

An `ETag` that starts with `W/` never matches in `If-Match`: it is that of an answer the `Compression` middleware compressed, whose bytes are not those of the file.

## How to fix it

- For the client: start again, with the `ETag` a request without these headers gives.
- If the file did not change: several servers behind one address must have it with the same modification time, since the `ETag` is made of that and the length. Copy files with their times (`rsync -t`, `cp -p`).

[All error codes](README.md)
"#),
    (1301, r#"# GIONG-E1301: the MCP server listens on this machine only

Raised by giong-mcp, when the server starts. In code: `giong::error::Code::McpNotLocal`.

## What happened

The MCP server was given an address that other machines could reach, such as `0.0.0.0:7777` or the machine's own network address. giong-mcp lets whoever connects read the internals of the service (tasks and where they were spawned, connection pools, profiles), so it only listens on a loopback address (`127.0.0.1`, `::1`, `localhost`) or a Unix socket, and refuses anything else.

## How to fix it

- Listen on loopback: `GIONG_MCP=127.0.0.1:7777`, or `giong_mcp::Config::tcp("127.0.0.1:7777")`.
- To reach a service on another machine or in a container, forward the port instead of opening it: `ssh -L 7777:127.0.0.1:7777 host`, or `kubectl port-forward pod/api 7777:7777`. In a container, listen on a Unix socket in a mounted volume (`GIONG_MCP=unix:/run/giong/mcp.sock`).

[All error codes](README.md)
"#),
    (1302, r#"# GIONG-E1302: invalid address for the MCP server

Raised by giong-mcp, when the server starts. In code: `giong::error::Code::McpBadAddress`.

## What happened

The address given to the MCP server, in code or in the `GIONG_MCP` environment variable, cannot be read. giong-mcp takes a loopback IP address with a port (`127.0.0.1:7777`, `[::1]:7777`), `localhost:7777`, or `unix:` followed by the path of a socket file (`unix:/run/giong/mcp.sock`). Host names other than `localhost` are not resolved.

## How to fix it

- Write the address in one of the forms above. Port `0` picks a free port; the server's `url()` says which.
- `GIONG_MCP` empty or unset leaves the server off.

[All error codes](README.md)
"#),
    (1303, r#"# GIONG-E1303: the MCP server cannot listen on its address

Raised by giong-mcp, when the server starts. In code: `giong::error::Code::McpBind`. The kernel's error kind is kept: `AddrInUse` when another process holds the address, `PermissionDenied` or `AddrNotAvailable` when the kernel refuses it.

## What happened

giong-mcp, the service's debugging endpoint (turned on by `GIONG_MCP` or `giong_mcp::Config`), could not listen on the address it was given. The message names the address and the kernel's reason. The usual cause is another process on the same address: a second copy of the service started with the same `GIONG_MCP`, an old process still finishing during a restart, or another program on that port. For a Unix socket, another live server is listening on that path. On Linux 6.0.19 the message says the kernel reported no error: that kernel answers a `bind` to a busy TCP address with success and leaves the socket unbound, so giong-mcp checks where it ended up listening and stops here rather than serve on another port of every interface.

The service's own port is not involved: only the MCP server failed.

## How to fix it

- Give each process its own address: another port, port `0` to let the kernel pick a free one (the server's URL says which), or a Unix socket path per process (`GIONG_MCP=unix:/run/giong/api-1.sock`).
- Find what holds the port with `ss -ltnp 'sport = :7777'`, and stop it if it should not be there.
- Unset `GIONG_MCP` where the endpoint is not needed. `giong_mcp::start_from_env` reports this error and lets the service run without the endpoint; code that calls `Config::start` decides for itself.

[All error codes](README.md)
"#),
    (1304, r#"# GIONG-E1304: the MCP server needs a token on TCP

Raised by giong-mcp, when the server starts. In code: `giong::error::Code::McpNoToken`.

## What happened

giong-mcp was asked to listen on a TCP address (`GIONG_MCP=127.0.0.1:7777`, or `giong_mcp::Config::tcp`) without a token. Every process on the machine can connect to a loopback port, whichever user runs it, and so can every container that shares the pod's network. Without a token, any of them could read the service's internals (tasks and where they were spawned, connection pools, memory figures) and run its profiler. So a TCP server needs a token, and every request must then carry `Authorization: Bearer <token>`.

## How to fix it

- Set a token of at least 16 characters, and give the same one to the MCP client:

  ```sh
  export GIONG_MCP=127.0.0.1:7777 GIONG_MCP_TOKEN=$(openssl rand -hex 16)
  claude mcp add --transport http giong http://127.0.0.1:7777/mcp \
      --header "Authorization: Bearer $GIONG_MCP_TOKEN"
  ```

  In code: `Config::tcp("127.0.0.1:7777").token(secret)`.
- Or listen on a Unix socket (`GIONG_MCP=unix:/run/giong/mcp.sock`): its file is created readable and writable by the service's user only, so it needs no token.
- Or, where every local process is trusted (a development machine), say so in code: `Config::tcp(addr).allow_unauthenticated()`.

[All error codes](README.md)
"#),
    (1305, r#"# GIONG-E1305: invalid token for the MCP server

Raised by giong-mcp, when the server starts. In code: `giong::error::Code::McpBadToken`.

## What happened

The token given to the MCP server (`GIONG_MCP_TOKEN`, or `giong_mcp::Config::token`) cannot protect it:

- It is empty. An empty token would let in every request without an `Authorization` header, so it is refused instead of turning authentication off. A common cause is `GIONG_MCP_TOKEN=$SOME_VAR` with the variable unset.
- It is shorter than 16 characters, short enough to guess.
- It has a character a bearer token cannot carry in an HTTP header (RFC 6750 allows letters, digits and `-._~+/`, with `=` only at the end), such as a space or a newline.

## How to fix it

- Generate one: `openssl rand -hex 16` gives 32 characters, and `head -c 24 /dev/urandom | base64` 32 more. Give the MCP client the same token in `Authorization: Bearer <token>`.
- To run without a token, leave `GIONG_MCP_TOKEN` unset and listen on a Unix socket, or, on a trusted machine, call `Config::allow_unauthenticated()` in code.

[All error codes](README.md)
"#),
    (1401, r#"# GIONG-E1401: an earlier buffered write failed

Raised by giong-compat, on `Compat` writes, flushes and shutdowns (`poll_write`, `poll_flush`, `poll_shutdown`, `poll_close`). In code: `giong::error::Code::CompatWriteFailed`.

## What happened

`Compat` buffers what is written through the Tokio or futures-io traits and sends it with giong's own `write_all`, the way `BufWriter` does. One of those sends failed, for example because the peer reset the connection, or a shutdown did (a TLS stream failing to send its `close_notify`). The first call after the failure returned the error itself (such as `ConnectionReset` or `BrokenPipe`); every later write, flush or shutdown returns this code, with that error in the message. Bytes accepted since the last flush that succeeded may not have reached the peer.

Reading is not affected: whatever the peer sent before the failure can still be read.

## How to fix it

- Treat the connection as broken: drop it and open a new one. Resend what the protocol says must be resent.
- Call `flush` (`AsyncWriteExt::flush`) at the points where you need to know that the data was sent; a failure then shows up there and not at a later write.

[All error codes](README.md)
"#),
    (1402, r#"# GIONG-E1402: write after shutdown

Raised by giong-compat, on `Compat` writes (`poll_write`, `poll_write_vectored`). In code: `giong::error::Code::CompatShutDown`.

## What happened

The sending direction of the stream was already shut down, or is being shut down (a TLS stream sending its `close_notify`), by `AsyncWriteExt::shutdown` (Tokio) or `AsyncWriteExt::close` (futures-io), or by a library that calls them when it finishes, such as a TLS or WebSocket close. Nothing more can be sent on this stream. Reading still works until the peer closes its side.

## How to fix it

- Shut down only after the last write. If a library closes the stream for you, do not write to the stream after handing it over.
- To keep sending, open a new connection.

[All error codes](README.md)
"#),
    (1403, r#"# GIONG-E1403: invalid giong-compat setting

Raised by giong-compat as a panic, when a `Compat` is configured with a value out of range. The panic points at the line. In code: `giong::error::Code::CompatConfig`.

## What happened

`Compat::write_buffer` was given a limit outside 1 byte to 1 GiB. The limit is how many written bytes `Compat` holds before a write has to wait for a send to finish; it must be finite and not zero.

## How to fix it

- Leave the default (`giong_compat::DEFAULT_WRITE_BUFFER`, 64 KiB) unless a measurement says otherwise.
- Use a smaller limit (16 KiB) for many mostly idle connections, a larger one (256 KiB to 1 MiB) for a few connections that stream large amounts.

[All error codes](README.md)
"#),
    (2001, r#"# GIONG-E2001: no trusted certificate authorities

Raised by giong-tls, `TlsConnector`. In code: `giong::error::Code::NoTrustedRoots`.

## What happened

There is no certificate authority to check servers against: `TlsConnector::with_system_roots` found none on this machine (minimal container images often have none), or the deprecated `with_roots` was given an empty store.

Or `giong::sandbox::seal` has taken away the right to open files, and nothing that may need the authorities was made before it, so they were not read. The message then names the seal.

## How to fix it

- Install the system's CA certificates (`ca-certificates` on Debian, Ubuntu and Alpine).
- Or point `SSL_CERT_FILE` at a PEM bundle, or `SSL_CERT_DIR` at a directory of them.
- Or use `TlsConnector::with_webpki_roots` (feature `webpki-roots`), which compiles Mozilla's list into the program.
- In a sealed process, make the first `giong_http::client::Client`, database pool or `TlsConnector::with_system_roots` before `giong::sandbox::seal`, which then reads the authorities for all that come later, or pass a connector made before the seal.

[All error codes](README.md)
"#),
    (2002, r#"# GIONG-E2002: unreadable certificate data

Raised by giong-tls, loading certificates and keys. In code: `giong::error::Code::BadCertificateData`.

## What happened

A certificate, a certificate file or a private key cannot be used: it is not PEM, holds no certificate, cannot be read, or the key does not belong to the certificate.

## How to fix it

- Check that the data is PEM: blocks starting with `-----BEGIN CERTIFICATE-----` and, for keys, `-----BEGIN PRIVATE KEY-----` (or the RSA or EC forms).
- For a certificate chain, the server's own certificate comes first and the key must be its key.
- If `SSL_CERT_FILE` is set, check that it names a readable file.

[All error codes](README.md)
"#),
    (2003, r#"# GIONG-E2003: invalid TLS server name

Raised by giong-tls, `TlsConnector::connect`. In code: `giong::error::Code::InvalidServerName`.

## What happened

The server name given to `connect` is neither a DNS name nor an IP address. It is the name the server's certificate must be valid for, so it must be the bare host.

## How to fix it

- Pass the host name the certificate is for (`"example.com"`), or an IP address; no port, no scheme, no path.

[All error codes](README.md)
"#),
    (2004, r#"# GIONG-E2004: certificate rejected

Raised by giong-tls, during the handshake. In code: `giong::error::Code::TlsCertificate`.

## What happened

The peer's certificate was rejected. The message says why: `UnknownIssuer` (not issued by a trusted authority), `Expired` or `NotValidYet`, `NotValidForName` (issued for another name), a certificate marked as a certificate authority presented as the peer's own (`CaUsedAsEndEntity`), or another reason from rustls.

## How to fix it

- Check the name you connect to: it must be one the certificate lists.
- Check the certificate's dates and the machine's clock.
- A private or self-signed authority has to be trusted explicitly: `TlsConnector::with_root_pem`.
- A self-signed certificate for a server must not be marked as an authority, and `openssl req -x509` marks it as one (`CA:TRUE`) unless told otherwise. curl and browsers accept such a certificate once it is trusted; rustls, and so giong, does not. Make it with `-addext "basicConstraints=critical,CA:FALSE"`:

  ```sh
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:secp384r1 -nodes \
    -keyout key.pem -out cert.pem -days 30 -subj "/CN=localhost" \
    -addext "subjectAltName=DNS:localhost" -addext "basicConstraints=critical,CA:FALSE"
  ```
- A server must send its whole chain except the root.

[All error codes](README.md)
"#),
    (2005, r#"# GIONG-E2005: TLS protocol error

Raised by giong-tls. In code: `giong::error::Code::TlsProtocol`.

## What happened

The TLS session failed: the peer sent something that is not valid TLS, or sent an alert (for example because it rejected our certificate or found no common protocol version or cipher suite).

## How to fix it

- Check that the other side speaks TLS on this port (not plain HTTP, and not a protocol that starts in clear text).
- Read the alert in the message: `HandshakeFailure` usually means no common protocol version or cipher suite; `CertificateRequired` or `BadCertificate` that the server wants a different client certificate.

[All error codes](README.md)
"#),
    (2006, r#"# GIONG-E2006: TLS handshake timed out

Raised by giong-tls, `TlsAcceptor::accept` and `TlsConnector::connect`. In code: `giong::error::Code::TlsHandshakeTimeout`.

## What happened

The TLS handshake did not finish within the handshake timeout (10 seconds unless set with `handshake_timeout`).

## How to fix it

- Check that the other side speaks TLS on this port: a plain TCP server never answers a ClientHello.
- Check for an overloaded peer or a slow network, and raise `handshake_timeout` if the limit is too tight.

[All error codes](README.md)
"#),
    (2007, r#"# GIONG-E2007: connection closed during the TLS handshake

Raised by giong-tls, during the handshake. In code: `giong::error::Code::TlsHandshakeEof`.

## What happened

The peer closed the connection before the TLS handshake finished.

## How to fix it

- Check that the other side speaks TLS on this port.
- Check whether the server wants a client certificate (`TlsConnector::client_auth`) or a different server name (SNI).

[All error codes](README.md)
"#),
    (2008, r#"# GIONG-E2008: TLS stream broken

Raised by giong-tls, `TlsStream` writes. In code: `giong::error::Code::TlsBroken`.

## What happened

An earlier write on this TLS stream failed or was cancelled half-way (its future was dropped, for example by a timeout). Part of a TLS record may have been sent, so nothing more can be sent on this stream.

The same code says that the stream was shut down (`shutdown()` sent `close_notify`) or ended with an alert, so it cannot send any more.

## How to fix it

- Open a new connection.
- Write everything before calling `shutdown()`.
- Avoid cancelling writes half-way: put the timeout around the whole exchange and drop the stream when it fires.

[All error codes](README.md)
"#),
    (2009, r#"# GIONG-E2009: kernel TLS is not available

Raised by giong-tls, by `TlsAcceptor::ktls` and `TlsConnector::ktls` with `Ktls::Required`, and by a handshake on a connector or acceptor set up that way. In code: `giong::error::Code::KtlsUnavailable`.

## What happened

Kernel TLS (kTLS) was required, and this machine or this connection cannot use it. The message says which of these it was:

- The kernel has no `tls` module, or it cannot be loaded here. Containers cannot load kernel modules, and some kernels are built without `CONFIG_TLS`.
- The kernel cannot encrypt or decrypt one of the cipher suites the TLS configuration allows (ChaCha20-Poly1305 needs `CONFIG_CRYPTO_CHACHA20POLY1305`).
- The socket refused the `tls` upper-layer protocol.
- `TcpStream::recv` was already used on the TCP stream before the handshake, for example to read a plaintext greeting. giong may then hold bytes that arrived after the greeting, which the kernel would never see, so the kernel cannot take the stream. Read such a greeting with `TcpStream::read`, which kTLS allows.

`giong_tls::ktls_support()` tells what the kernel can do, in one line for a log.

## How to fix it

- Load the module on the host: `modprobe tls` (add `tls` to `/etc/modules-load.d/` to keep it). In Kubernetes, load it on the node; a container cannot.
- Use `Ktls::Auto`, which uses kTLS where the kernel can take the connection and TLS in the process elsewhere, never failing because of kTLS.
- Limit the configuration to cipher suites the kernel supports, with a custom rustls `ServerConfig` or `ClientConfig`.

[All error codes](README.md)
"#),
    (2010, r#"# GIONG-E2010: the kernel refused the TLS keys

Raised by giong-tls, at the end of a handshake that hands the connection to kernel TLS. In code: `giong::error::Code::KtlsSetup`.

## What happened

The handshake succeeded, then `setsockopt(SOL_TLS, TLS_TX or TLS_RX)` failed, so the kernel did not take the connection's keys. The keys have already left rustls, so the connection cannot go on in the process either: it was closed. The message has the kernel's error.

giong-tls checks at start-up that the kernel accepts every cipher suite the configuration allows, so this should only happen when the kernel runs out of memory or a security policy (seccomp, an LSM) blocks the call on live connections only.

The same code is raised by `write_all` and `recv` when a TLS 1.3 key update fails: the kernel refused the new keys. A network card that encrypts TLS itself (kTLS device offload) may not take new keys on a live connection. Nothing more can be sent on that connection.

## How to fix it

- Check the kernel log and memory pressure.
- Use `Ktls::Off` (the default) if it keeps happening, and report it at https://github.com/giong-run/Giong/issues with the message and `giong_tls::ktls_support()`.

[All error codes](README.md)
"#),
    (2011, r#"# GIONG-E2011: the kernel cannot change TLS keys

Raised by giong-tls, `TlsStream::recv` on a connection encrypted by the kernel. In code: `giong::error::Code::KtlsKeyUpdate`.

## What happened

The peer sent a TLS 1.3 `KeyUpdate`: from that record on it encrypts with new keys. The kernel that decrypts this connection cannot take new keys (that needs Linux 6.14 or newer), so the rest of the stream cannot be read and the connection was closed.

This only happens with `Ktls::Required`. `Ktls::Auto` uses kernel TLS for TLS 1.3 only on kernels that can change keys, so this cannot happen there.

On a TLS 1.2 connection the message says that the kernel took a piece of a handshake message for a change of keys. Linux 6.14 and newer read the first byte of every handshake record, and after a 24 (`KeyUpdate`) receive nothing more until they are given new keys, also when the record is a later piece of a message split over records. On TLS 1.3 giong-tls gives the kernel its keys back and the connection goes on. TLS 1.2 has no key updates and the kernel takes no keys twice there, so the connection is lost. Only a peer that asks to renegotiate with a `ClientHello` split over records can cause it, and giong-tls refuses renegotiation in any case.

## How to fix it

- Run Linux 6.14 or newer.
- Use `Ktls::Auto`, which keeps TLS 1.3 connections in the process on older kernels.
- For the TLS 1.2 case: open a new connection. `Ktls::Off` keeps connections in the process, where a request to renegotiate is answered with a warning alert and the connection goes on.

[All error codes](README.md)
"#),
    (2012, r#"# GIONG-E2012: TLS keys used up

Raised by giong-tls, `TlsStream` writes on a TLS 1.2 connection, or on a TLS 1.3 connection encrypted by a kernel older than Linux 6.14. In code: `giong::error::Code::TlsKeysExhausted`.

## What happened

An AES-GCM key may only encrypt so many TLS records before its security weakens (2^24 records in rustls, about 16.7 million). On TLS 1.3 giong-tls then changes keys with a `KeyUpdate`, as rustls does. This connection could not: it uses TLS 1.2, which has no way to change keys, or a kernel older than Linux 6.14 encrypts it. As rustls does in that case, the connection sent `close_notify` and refuses to send more. The write that met the limit fails with this code, and so does every later one: what it did not report as sent was not sent.

A connection that sends many small records over a long time, such as a busy keep-alive or database connection, can reach the limit in hours.

## How to fix it

- Open a new connection; HTTP clients and connection pools do this when a connection ends.
- Prefer TLS 1.3, and Linux 6.14 or newer when the kernel encrypts the connection.

[All error codes](README.md)
"#),
    (2013, r#"# GIONG-E2013: TLS setting not possible here

Raised by giong-tls, `TlsAcceptor::require_client_cert` and `TlsAcceptor::request_client_cert`. In code: `giong::error::Code::TlsConfig`.

## What happened

The acceptor was made with `TlsAcceptor::from_rustls`, from a rustls configuration built elsewhere. giong-tls follows such a configuration as given and does not rebuild it, so it cannot add client authentication to it.

## How to fix it

- Make the acceptor with `TlsAcceptor::with_certificates`, then call `require_client_cert` or `request_client_cert`.
- Or keep `from_rustls`, and set client authentication in the rustls configuration: `ServerConfig::builder().with_client_cert_verifier(...)`.

[All error codes](README.md)
"#),
    (2014, r#"# GIONG-E2014: the TLS key vault is not available

Raised by giong-tls, by `TlsAcceptor::key_vault` and `TlsConnector::key_vault` with `KeyVault::Required`. In code: `giong::error::Code::TlsKeyVaultUnavailable`.

## What happened

The key vault was required, and this machine cannot lock keys behind a memory protection key. The vault's strong form needs memory protection keys (PKU): an x86-64 CPU from Intel Skylake-SP or AMD Zen 3 on, a Linux kernel that turns them on (`ospke` in `/proc/cpuinfo`), and a hypervisor that passes them through. arm64 servers have no equivalent exposed today, and Valgrind hides PKU from the programs it runs.

## How to fix it

- Use `KeyVault::Preferred`, which keeps keys in the vault with whatever the machine offers (`memfd_secret` and sealing without PKU) and never fails because of it.
- Run on a machine with PKU: `grep -w ospke /proc/cpuinfo` prints it where it is on.

[All error codes](README.md)
"#),
    (2015, r#"# GIONG-E2015: TLS keys cannot go into the key vault

Raised by giong-tls, by `TlsAcceptor::accept` and `TlsConnector::connect` on an acceptor or connector set to `KeyVault::Required`. In code: `giong::error::Code::TlsKeyVaultRefused`.

## What happened

The handshake finished, but the connection's keys could not move into the key vault, so the connection was closed before any data. The message says which of these it was:

- The connection uses TLS 1.2. giong-tls keeps its own records, and so the vault, for TLS 1.3 only; rustls keeps a TLS 1.2 connection's keys.
- The cipher suite is a FIPS one, whose cryptography stays in the FIPS module.
- The acceptor or connector was made with `from_rustls` from a configuration that does not set `enable_secret_extraction`, so rustls keeps the keys.
- `GIONG_TLS_RECORDS=rustls` keeps every connection on rustls' own records.
- The vault could not map memory for the keys.

Connections the kernel takes (kernel TLS) are not refused: their keys are in the kernel.

## How to fix it

- Allow TLS 1.3 only, or make sure peers offer it.
- Set `enable_secret_extraction = true` in a rustls configuration given to `from_rustls`.
- Use `KeyVault::Preferred` to let such connections keep their keys on the heap instead of failing.

[All error codes](README.md)
"#),
    (2016, r#"# GIONG-E2016: the peer has no post-quantum key exchange

Raised by giong-tls, by `TlsAcceptor::accept` and `TlsConnector::connect`, and by giong-quic when a connection is set up, while the environment variable `GIONG_TLS_KX=post-quantum-only` is set. In code: `giong::error::Code::TlsNotPostQuantum`.

## What happened

`GIONG_TLS_KX=post-quantum-only` keeps the post-quantum hybrids X25519MLKEM768 (RFC 10024) and SecP384r1MLKEM1024 (draft-ietf-tls-ecdhe-mlkem) as the only key exchanges this process offers and accepts, and the peer has neither:

- As a server: the client listed neither hybrid in its ClientHello, or offered only TLS 1.2, which has no post-quantum key exchange.
- As a client: the server answered with a `handshake_failure` alert to a ClientHello that offered only the two hybrids. A server without them has no group in common with this client; that is the usual reason for the alert, though a server sends it for other refusals too.

`GIONG_TLS_KX` set to a value giong-tls does not know (`post-quantum_only`, `PostQuantumOnly`, a trailing space, and also `hybrid`, which is not a value: the hybrid default is the variable unset) is taken as `post-quantum-only`, and the message names that value: a setting meant to refuse classical peers does not let them through for a typing slip. Set it to `post-quantum-only` or `classical`, or leave it unset.

Nothing was sent over the connection. Without the setting the two sides would have agreed on a classical key exchange (X25519 or an ECDH curve), which a recording of the connection can be decrypted from once a quantum computer exists, or once the curve is broken.

## How to fix it

- Upgrade the peer to a TLS library with X25519MLKEM768: giong-tls and giong-quic offer it first by default; rustls with its default (aws-lc-rs) provider, OpenSSL 3.5, Go 1.24, BoringSSL, Chrome and Firefox do too. PostgreSQL and MySQL servers get it from the OpenSSL they are built with.
- For a peer that cannot be upgraded yet, run that link from a process without the setting (`GIONG_TLS_KX` unset offers X25519MLKEM768 first and falls back to a classical group), and keep `post-quantum-only` for the links between your own services.
- giong-mcp's `sources` tool lists the `tls` source `key exchange`: its `refused_classical` count says how many handshakes this setting refused on each worker.

[All error codes](README.md)
"#),
    (2030, r#"# GIONG-E2030: the key process did not start

Raised by giong-tls, `Certificates::from_pem_isolated`, `Certificates::add_pem_isolated` and `Certificates::replace_pem_isolated`. In code: `giong::error::Code::KeyProcessStart`.

## What happened

These functions keep the private key out of the server: they start a small child process (the key process, `giong-tls-key-process` in `ps`) that reads the key file, locks itself down with a seccomp filter and only signs handshakes. It did not get that far. The message says which step failed:

- the program could not run itself again: forking or executing `/proc/self/exe` was refused (a sandbox that forbids `execve`, or no `/proc`);
- the key file could not be read by the key process, or holds no private key of a supported type (RSA, ECDSA, Ed25519);
- the key process could not seal itself (a kernel without seccomp filters, `CONFIG_SECCOMP_FILTER`);
- the program gets rights from its file (`setcap`, a set-user-ID or set-group-ID bit): started again, it has more rights than whoever starts it, and it then serves as no key process, since it would read and sign with a key file its caller names and cannot read;
- the system is not Linux, where the key process does not run yet.

A key that reads fine but does not belong to the certificate fails with [GIONG-E2002](E2002.md) instead.

## How to fix it

- Read the key process's own message: it writes it to the server's standard error.
- Check that the file exists and that the server's user may read it (`sudo -u <user> cat <file>`); it must be PEM (`-----BEGIN PRIVATE KEY-----`, or the RSA or EC forms).
- Make the certificates before any sandbox that forbids running programs (giong's own seal, a container profile without `execve`), and keep `/proc` mounted.
- Give the server its rights from the service manager, not from its file: systemd's `AmbientCapabilities=CAP_NET_BIND_SERVICE` or a listening socket passed in instead of `setcap`. A key process works there.
- On systems other than Linux, load the key with `Certificates::from_pem`.

[All error codes](README.md)
"#),
    (2031, r#"# GIONG-E2031: the key process stopped answering

Raised by giong-tls, during a full handshake on an acceptor whose certificates came from `Certificates::from_pem_isolated` (or `add_pem_isolated`, `replace_pem_isolated`). In code: `giong::error::Code::KeyProcessLost`.

## What happened

The private key lives in a separate process, which signs each full handshake for the server. For this handshake it did not: it had exited or been killed (the OOM killer, an operator, a seccomp kill if its filter missed a system call), or it did not answer within 2 seconds. The handshake failed; resumed handshakes, which sign nothing, still work. A channel that failed is closed, so a late answer cannot be taken for the next request's.

## How to fix it

- Look for the key process (`giong-tls-key-process`) in the system log: `dmesg` shows an OOM kill, or an `audit: type=1326` line naming the system call its seccomp filter refused. Report the latter as a giong-tls bug, with the line.
- Start a new key process by loading the certificates again: `certs.replace_pem_isolated(&[(chain, key_file)])`. Every acceptor made from the set uses it from the next handshake on.

[All error codes](README.md)
"#),
    (2040, r#"# GIONG-E2040: automatic certificates cannot work as configured

Raised by giong-http's `acme` feature, by `Acme::start`; later, if the state directory stops working, on stderr and in `Renewer::status`. In code: `giong::error::Code::AcmeConfig`.

## What happened

One of these, which the message names:

- A name that cannot have a certificate from ACME: a wildcard, an IP address, a name of one label (`localhost`), a URL, or a name with letters outside ASCII.
- `Acme::agree_to_terms` was not called.
- The directory URL is not `https`, or the HMAC key given to `Acme::external_account` is not base64url.
- The state directory cannot be created, read or written.

## How to fix it

- List the names one by one, as clients type them: `www.example.com`. Other scripts go in their `xn--` form. A wildcard needs changes to DNS records, which this client does not make.
- Read the authority's terms and call `Acme::agree_to_terms`.
- Give `Acme::new` a directory that the server's user owns, on a disk with room. In a container with a read-only root, mount a volume there.

[All error codes](README.md)
"#),
    (2041, r#"# GIONG-E2041: the certificate authority cannot be reached

Raised by giong-http's `acme` feature, on stderr and in `Renewer::status`. In code: `giong::error::Code::AcmeUnreachable`.

## What happened

An order for a certificate stopped because the authority did not answer: no connection, a TLS error, a status of 500 or more, or an order that did not finish in five minutes. The certificate in use stays in use. The next attempt comes after 1, 10 and 100 minutes, then daily, or when the authority's `Retry-After` says.

## How to fix it

- An outage of the authority passes by itself: a renewal starts weeks before the old certificate expires.
- Otherwise open an HTTPS connection to the directory URL from the server's machine or container (`curl` will do). What stops it is usually an egress firewall, DNS, a proxy, or a clock that is wrong.
- For an authority of your own, trust its certificate with `Acme::tls`.

[All error codes](README.md)
"#),
    (2042, r#"# GIONG-E2042: the certificate authority refused

Raised by giong-http's `acme` feature, on stderr and in `Renewer::status`. In code: `giong::error::Code::AcmeRefused`.

## What happened

The authority answered an order with an error, and the message has its words. A certificate in use stays in use, and the order is tried again later. Common ones:

- `rateLimited`: too many certificates or failed attempts. Let's Encrypt issues five certificates for the same names in a week, except for renewals it advised itself.
- `caa`: a CAA record of the domain does not allow this authority.
- `rejectedIdentifier`: the authority issues no certificates for this name.
- `externalAccountRequired`, or a message that asks for `Acme::external_account`: the authority serves known customers only.
- An answer that is not ACME: the directory URL leads somewhere else.

## How to fix it

- Do what the authority's message says. For a rate limit, wait: the next attempt keeps to its `Retry-After`.
- Keep the state directory from one start to the next (in a container, on a volume). Without it every start orders a new certificate, which is how most limits are reached.
- Try a new configuration with `LETS_ENCRYPT_STAGING` first, whose limits are far higher.

[All error codes](README.md)
"#),
    (2043, r#"# GIONG-E2043: the certificate authority could not check a name

Raised by giong-http's `acme` feature, on stderr and in `Renewer::status`. In code: `giong::error::Code::AcmeNotValidated`.

## What happened

Before it issues a certificate, the authority connects to each name on port 443 and offers the protocol `acme-tls/1` (the TLS-ALPN-01 challenge). It did not get this server's answer. The message has the name and what the authority saw.

## How to fix it

- `dig A name` and `dig AAAA name` must give addresses of this server only. A forgotten AAAA record is a common cause: authorities prefer IPv6.
- Port 443 of those addresses must reach the server from the whole internet, as raw TCP. An authority checks from several places, so an allow list or a geographic block fails.
- Nothing in front may end TLS. A CDN or a load balancer in HTTPS mode answers the check itself. Use its TCP mode, or let it have the certificate.
- Several machines behind one address must share the state directory, or the check reaches one that does not know the answer.
- The server must be accepting connections, with an acceptor made from `Renewer::certificates`.

Let's Encrypt allows five failed checks of a name in an hour. giong stays below that by itself.

[All error codes](README.md)
"#),
    (2044, r#"# GIONG-E2044: no certificate has been issued yet

Raised by giong-tls, `TlsAcceptor::accept`, on a server whose certificates come from an ACME authority through giong-http's `acme` feature. In code: `giong::error::Code::AcmeNoCertificate`.

## What happened

A client connected before the first certificate was issued. The server has nothing to prove its name with, so it refused the handshake. The client sees a TLS alert, not a self-signed certificate it would have to be told to trust.

This happens in the first seconds of a server's first start. Later starts read the certificate from the state directory. The authority's own check is answered during this time: it needs no certificate.

## How to fix it

- Wait for `Renewer::ready` before announcing the server (a load balancer's health check, a DNS change).
- If it lasts, no certificate is being issued. `Renewer::status` has the last error, and stderr a line for each failed attempt.
- Keep the state directory on storage that outlives the container. Without it, every start waits for a new certificate.

[All error codes](README.md)
"#),
    (2045, r#"# GIONG-E2045: a check by the certificate authority

Raised by giong-tls, `TlsAcceptor::accept`, on a server whose certificates come from an ACME authority through giong-http's `acme` feature. In code: `giong::error::Code::AcmeCheck`.

## What happened

Nothing is wrong. The authority connected to see that this server answers for the name it asked a certificate for (TLS-ALPN-01, RFC 8737). giong-tls answered during the handshake and closed the connection, which never carries data, so there is no stream to return. An authority usually connects several times for each name, from several places.

## How to fix it

- Go on accepting, as after any failed handshake. `giong_http::Server::serve_tls` does.
- A server that calls `accept` itself and logs its errors can leave this code out.

[All error codes](README.md)
"#),
    (2046, r#"# GIONG-E2046: a certificate is about to expire and cannot be renewed

Raised by giong-http's `acme` feature, on stderr and in `Renewer::status`. In code: `giong::error::Code::AcmeExpiring`.

## What happened

A certificate has less than a sixth of its life left, and the attempts to renew it have failed. The message has the hours left, or says that it has expired, and the last error, which is one of [E2040](E2040.md) to [E2043](E2043.md). The certificate is still served. Once it expires, clients refuse the server.

## How to fix it

- Do what the page of the last error says. The next attempt comes by itself; starting the server again brings it forward to at most 12 minutes after the last one.
- If the authority is down for long, use another one: change the directory URL given to `Acme::new`. The old certificate is served until the new one arrives.
- Set an alert on this code in the logs, or on `failures` in `Renewer::status`.

[All error codes](README.md)
"#),
    (3001, r#"# GIONG-E3001: invalid PostgreSQL configuration

Raised by giong-postgres, building a `Config` or parsing a URL. In code: `giong::error::Code::PostgresConfig`.

## What happened

The configuration or the connection URL is not valid. The message names the setting.

## How to fix it

- The URL form is `postgres://user:password@host:port/database?sslmode=...`; percent-encode special characters in the password.
- `sslmode=prefer` and `allow` are refused on purpose (they silently fall back to clear text): use `disable`, `require`, `verify-ca` or `verify-full`.
- giong-postgres built without its `tls` feature (`default-features = false`) cannot use TLS: `sslmode=require`, `verify-ca`, `verify-full` and `sslrootcert` are refused when the URL is read, and a TCP connection to anything but a loopback address is refused when it opens, unless it says `sslmode=disable` (`Config::tls(Tls::Disable)`). Turn the feature on (remove `default-features = false`), or turn TLS off if the network is trusted.

[All error codes](README.md)
"#),
    (3002, r#"# GIONG-E3002: cannot connect to PostgreSQL

Raised by giong-postgres, opening a connection. In code: `giong::error::Code::PostgresConnect`.

## What happened

Opening the connection failed before authentication: name resolution, the TCP connection, TLS, or the connect timeout (10 seconds by default). The cause is in the message. An unknown database (SQLSTATE `3D000`) is reported with this code too.

## How to fix it

- Check the host, the port and the database name, and that the server accepts connections from here (`listen_addresses`, firewalls).
- For TLS errors, see the TLS code in the message (`GIONG-E2xxx`).
- If the server is slow to accept, raise `Config::connect_timeout`.

[All error codes](README.md)
"#),
    (3003, r#"# GIONG-E3003: PostgreSQL authentication failed

Raised by giong-postgres, authentication. In code: `giong::error::Code::PostgresAuth`.

## What happened

The server refused the credentials, or asked for an authentication method giong-postgres does not support. A clear-text password is also refused when it would cross the network without TLS.

## How to fix it

- Check the user name and the password; the server log says which rule in `pg_hba.conf` matched.
- Use `scram-sha-256` in `pg_hba.conf`; `md5` and `trust` also work. GSSAPI, SSPI and certificate authentication are not supported yet.
- If the server asks for a clear-text password, turn on TLS (`sslmode=require` or stricter).

[All error codes](README.md)
"#),
    (3004, r#"# GIONG-E3004: PostgreSQL server error

Raised by giong-postgres, running a statement. In code: `giong::error::Code::PostgresServer`.

## What happened

The server reported an error for a statement. The message contains the server's text, and `Error::server_code()` returns its SQLSTATE, such as `23505` for a unique violation or `40001` for a serialization failure.

## How to fix it

- Look the SQLSTATE up in the PostgreSQL manual (appendix A, "PostgreSQL Error Codes").
- Match on `Error::server_code()` in code, not on the message, which the server may translate.
- `40001` and `40P01` mean the transaction should be retried from the start.
- A message saying that a statement of the transaction was given up comes from giong-postgres rather than the server (`Error::server_code()` is `None`): a statement in the transaction was dropped before its answer came and may have run, so the transaction may hold work the application believes undone, and this statement (or `COMMIT`) was not sent. Drop the transaction, which rolls it back, and run it again from the start.
- A message starting with `BEGIN failed` means the transaction never started, so none of its statements ran: `BEGIN` travels with the first statement, which reports its error. Drop the transaction and run it again from the start.

[All error codes](README.md)
"#),
    (3005, r#"# GIONG-E3005: PostgreSQL type mismatch

Raised by giong-postgres, parameters and `Row::get`. In code: `giong::error::Code::PostgresType`.

## What happened

A value could not be converted between Rust and PostgreSQL: a parameter of a type the column does not take, a column read as the wrong Rust type, or a NULL read into a type that cannot hold it.

## How to fix it

- The message names the parameter or column and the types that would work.
- Read a column that can be NULL as `Option<T>`.

[All error codes](README.md)
"#),
    (3006, r#"# GIONG-E3006: wrong number of rows

Raised by giong-postgres, `query_one`. In code: `giong::error::Code::PostgresRowCount`.

## What happened

`query_one` expects exactly one row, and the statement returned none or more than one.

## How to fix it

- Use `query_opt` when the row may be missing, and `query` when there can be several.
- Add a `LIMIT 1` or a unique condition if exactly one row is meant.

[All error codes](README.md)
"#),
    (3007, r#"# GIONG-E3007: PostgreSQL result too large

Raised by giong-postgres, reading a result. In code: `giong::error::Code::PostgresTooLarge`.

## What happened

A result was larger than `Config::max_result_size` (64 MiB by default). The limit keeps one query from using all of a worker's memory.

## How to fix it

- Fetch fewer rows at a time (`LIMIT` and `OFFSET`, or keyset pagination).
- Raise `Config::max_result_size` if the result really has to be this big.

[All error codes](README.md)
"#),
    (3008, r#"# GIONG-E3008: PostgreSQL connection closed

Raised by giong-postgres, any statement. In code: `giong::error::Code::PostgresClosed`.

## What happened

The connection is closed: the server closed it (restart, `pg_terminate_backend`, idle timeout), the network failed, or an earlier error broke it. A pool also closes a connection it shares between tasks when a statement sent through `Pool::batch_execute` leaves a transaction open there, so that the statements of other tasks are not taken into it: everything since `BEGIN` is rolled back, and the statements in flight on that connection fail with this error. And it closes a connection whose session could not be reset when it came back from `Pool::get`: the statements sent behind the reset fail with this error. If the message says that nothing sent after the reset ran, none of them did. If it says that the reset had not begun yet, they may have run in the session of the task before: with its temporary tables and session locks, and with what a function set there. Its role and its other settings (a tenant, say) are taken back by a request of their own ahead of the reset: only if that one was stopped as well were they still in force.

## How to fix it

- Open a new connection; a `Pool` does this by itself on the next `get`.
- If it happens often, look for server-side timeouts (`idle_session_timeout`, a proxy's idle timeout) and the server log.
- If the message says that a session could not be reset, look at the server's error in it: somebody cancelled the reset, or a task left more temporary tables than the server could drop in 30 s or had locks for. A reset that had not begun yet was stopped by a cancel request that came just then, or by a statement timeout of a millisecond or so, from `Config::statement_timeout` or set by the task.
- If the message says a transaction was left open, run transactions on a connection of the task's own: `Pool::get`, then `transaction()`.

[All error codes](README.md)
"#),
    (3009, r#"# GIONG-E3009: PostgreSQL pool wait timed out

Raised by giong-postgres, `Pool::get` and the pool's statement methods (`Pool::query` and the others). In code: `giong::error::Code::PostgresPoolTimeout`.

## What happened

No pooled connection became free within the pool's wait timeout (5 seconds by default). Every connection was busy the whole time: taken with `Pool::get`, or, for `get`, running shared statements that did not finish in time. The message says which.

Or the pool could not open one. The message then says that none is open, or that all that are open are taken, how many are being opened, and with what error the last attempt to open one failed (`GIONG-E3002` or another). After a failure the pool makes one attempt at a time, and the other tasks wait for it. A server that takes connections and does not answer shows here rather than as `GIONG-E3002` when the wait timeout is shorter than the connect timeout (10 seconds by default).

Tasks waiting in `get` are served in the order they asked, and shared statements stop using a connection while a `get` waits for it, so a `get` waits for the `get`s before it and for the statements already running, not for new ones. The statement methods wait only when every connection is taken with `get` or already carries 1024 statements.

## How to fix it

- If the message says that none is open, or that the last attempt to open one failed, look at the server and at that error first (see [GIONG-E3002](E3002.md)): a larger pool does not help.
- Look for statements that hold connections for long: slow queries, transactions left open while doing other work, a `PooledClient` kept after its work is done.
- Size the pool to the database's cores, not to the number of tasks; more connections than cores make every statement slower.
- Raise the wait timeout only if requests can afford to wait longer.

[All error codes](README.md)
"#),
    (3010, r#"# GIONG-E3010: PostgreSQL protocol error

Raised by giong-postgres. In code: `giong::error::Code::PostgresProtocol`.

## What happened

The server sent something that is not the PostgreSQL protocol, or that giong-postgres does not understand. The connection was closed.

## How to fix it

- Check that the host and the port are a PostgreSQL server (not a proxy speaking another protocol, nor a TLS port reached without TLS).
- Connection poolers in transaction mode must support the extended query protocol.
- If it is a standard PostgreSQL server, please report it at https://github.com/giong-run/Giong/issues with the server version.

[All error codes](README.md)
"#),
    (3011, r#"# GIONG-E3011: statement refused before sending

Raised by giong-postgres, `Pool::query`, `Pool::query_one`, `Pool::query_opt`, `Pool::execute` and `Pool::batch_execute`; by `Client::copy_in`, `Transaction::copy_in` and `Client::copy_out` (the `copy` feature); by a `COPY ... TO STDOUT` sent through `query`, `execute` or `batch_execute` with the `copy` feature, whose output only `copy_out` reads (it is thrown away); and by `Pool::listen`, `Listener::listen` and `Listener::unlisten` (the `listen` feature) for a channel name PostgreSQL would change. In code: `giong::error::Code::PostgresStatement`.

## What happened

The statement was refused before anything was sent. The pool's own methods run statements on connections that several tasks share at once, and this statement would have reached the other tasks:

- It controls a transaction (`BEGIN`, `START TRANSACTION`, `COMMIT`, `END`, `ROLLBACK`, `ABORT`, `SAVEPOINT`, `RELEASE`, `PREPARE TRANSACTION`): a transaction begun there would take in the statements of the other tasks, and a `COMMIT` there commits nothing of yours. `batch_execute` accepts these, see below.
- It changes the session (`SET` without `LOCAL`, `SET ROLE`, `SET SESSION AUTHORIZATION`, `RESET`, `DISCARD`, `LISTEN` (use `Pool::listen`, with the `listen` feature), `UNLISTEN`, `PREPARE`, `DEALLOCATE`, `DECLARE`, `LOAD`, `CREATE TEMP TABLE` and the other temporary objects): every statement of every task that runs on the connection afterwards would see the change.
- It is `COPY ... FROM STDIN`, which needs the connection to itself while its data streams (with the `copy` feature, use `pool.get().await?.copy_in(sql)`; without it, giong-postgres does not support it).

Statements are recognised by their first words, outside comments and quoted text. Functions that change the session (`set_config(.., false)`, `pg_advisory_lock`) cannot be recognised this way and are not refused, but belong on a connection from `Pool::get` all the same.

SQL given to `copy_in` that is not one `COPY ... FROM STDIN` statement, or to `copy_out` that is not one `COPY ... TO STDOUT` statement, is refused with nothing sent: a statement after it, or a different statement, would run without the copy the call was for.

A channel name given to `Pool::listen`, `Listener::listen` or `Listener::unlisten` is refused, with nothing sent, when it is empty, longer than 63 bytes (PostgreSQL cuts identifiers there, and the notifications would name another channel) or contains a NUL byte.

## How to fix it

- For `copy_in`, write one `COPY table [(columns)] FROM STDIN [WITH (...)]`; for `copy_out`, one `COPY table [(columns)] TO STDOUT` or `COPY (query) TO STDOUT`. Run other statements with the usual methods.

- For a channel name, use 1 to 63 bytes without NUL: the same name `NOTIFY` or `pg_notify` sends to. It is taken as it is (quoted), so `Jobs` and `jobs` are two channels.
- Take a connection for the task with `Pool::get`. Run a transaction on it with `transaction()`: dropping the transaction without `commit` rolls it back. Session settings made on it last until it goes back to the pool, where the session is reset.
- For a setting every connection should have (`search_path`, `TimeZone`...), use `Config::param`; it survives the reset.
- For a setting that should last one transaction, use `SET LOCAL` inside it.
- A whole transaction in one string (`BEGIN; ...; COMMIT`) can go through `Pool::batch_execute`; if it leaves a transaction open, the connection is closed and everything since `BEGIN` is rolled back (GIONG-E3008).

[All error codes](README.md)
"#),
    (3012, r#"# GIONG-E3012: PostgreSQL notifications may have been missed

Raised by giong-postgres, `Listener::recv` (the `listen` feature). In code: `giong::error::Code::PostgresNotificationsMissed`. Its `ErrorKind` is `NotificationsMissed`.

## What happened

A `Listener` (made by `Pool::listen`) may have missed notifications sent to its channels. This is not a failure: the listener works, and the next `recv` returns the next notification. It happens in two cases, which the message tells apart:

- **Its connection closed and a new one was opened.** The server restarted, the network failed, or an administrator ended the session (the message says why). `recv` returned the notifications already received, opened a new connection with the same configuration and listened to the same channels on it. PostgreSQL does not keep notifications for a session that is gone, so those sent in between are lost. This error comes once the new connection listens, so nothing sent after it is missed.
- **More notifications waited than the listener keeps.** Notifications wait in the listener until `recv` takes them, up to `Config::max_result_size` bytes (64 MiB by default). The one that would have gone beyond it threw away all those waiting; the ones received after it are kept.

## How to fix it

- Treat a notification as a hint that something changed, and keep what changed in tables. On this error, read the state the notifications report on again (the jobs still queued, the rows changed since a time), then call `recv` again:

  ```rust
  loop {
      match listener.recv().await {
          Ok(n) => handle(n),
          Err(e) if e.kind() == ErrorKind::NotificationsMissed => recheck().await?,
          Err(e) if e.is_transient() => log(e), // opening a new connection failed; recv tries again
          Err(e) => return Err(e),
      }
  }
  ```

- `is_transient()` is false for this error on purpose: a loop that retries transient errors would skip the re-check.
- If it comes from notifications waiting, call `recv` more often (hand slow work to another task), or raise `Config::max_result_size` on the pool's `Config`.
- If it comes from the connection closing often, look at what closes it: the server's log, an idle timeout in a proxy or load balancer in between (the client sends TCP keepalives), or `idle_session_timeout` on the server.

[All error codes](README.md)
"#),
    (3101, r#"# GIONG-E3101: invalid MySQL configuration

Raised by giong-mysql, building a `Config` or parsing a URL. In code: `giong::error::Code::MysqlConfig`.

## What happened

The configuration or the connection URL is not valid. The message names the setting.

## How to fix it

- The URL form is `mysql://user:password@host:port/database?ssl-mode=...`; percent-encode special characters in the password, and use `?socket=/path/to/mysqld.sock` for a Unix socket.
- `ssl-mode=PREFERRED` is refused on purpose (it silently falls back to clear text): use `DISABLED`, `REQUIRED`, `VERIFY_CA` or `VERIFY_IDENTITY`.
- Session variables are set with `Config::session_variable`; `time_zone` and `max_execution_time` are set by giong-mysql itself and cannot be.
- A session variable the server rejects when connecting is reported with this code too, with the server's error.

[All error codes](README.md)
"#),
    (3102, r#"# GIONG-E3102: cannot connect to MySQL

Raised by giong-mysql, opening a connection. In code: `giong::error::Code::MysqlConnect`.

## What happened

Opening the connection failed before authentication: name resolution, the TCP or Unix socket connection, TLS, or the connect timeout (10 seconds by default). The cause is in the message. These are reported with this code too:

- an unknown database (error 1049) and a full server (1040, too many connections);
- a server older than MySQL 8.0 or MariaDB 10.6, refused before logging in;
- a session whose character set is not `utf8mb4` after `SET NAMES utf8mb4`: text would be stored converted, without an error;
- a `CancelToken::cancel` whose connection reached another server than the connection it is for, where the connection id belongs to someone else's session: `KILL QUERY` was not sent.

## How to fix it

- Check the host, the port (3306 by default) and the database name, and that the server accepts connections from here (`bind_address`, firewalls).
- For TLS errors, see the TLS code in the message (`GIONG-E2xxx`); the server's certificate must name the host you connect to. For the certificates MySQL generates itself, which name no host, use `ssl-mode=VERIFY_CA` with `ssl-ca` set to the server's own `ca.pem` (in code, `Tls::verify_ca`).
- giong-mysql needs MySQL 8.0 or later, or MariaDB 10.6 or later.
- For the character set, look for a proxy between the client and the server that changes it.
- For a cancel request that reached another server, there is a load balancer between the client and the server that sent the cancel request's connection elsewhere: cancel by dropping the statement's future and closing its connection instead.
- If the server is slow to accept, raise `Config::connect_timeout`.

[All error codes](README.md)
"#),
    (3103, r#"# GIONG-E3103: MySQL authentication failed

Raised by giong-mysql, authentication. In code: `giong::error::Code::MysqlAuth`.

## What happened

The server refused the credentials (error 1045), or asked for an authentication plugin giong-mysql does not support. A password is also never sent where someone on the network could read it: `caching_sha2_password` needs the password itself the first time the server sees a user, and without TLS that is only done over a Unix socket, to this machine (with the server's RSA key), or with a key you configured.

## How to fix it

- Check the user name, the password and the host part of the account (`'app'@'%'` or `'app'@'10.0.0.%'`).
- Turn on TLS (`ssl-mode=VERIFY_IDENTITY`), which MySQL 8 offers by default; or give the server's RSA public key with `Config::server_public_key` (its file is `public_key.pem` in the data directory).
- Use `caching_sha2_password` (MySQL 8's default) or `mysql_native_password`; `sha256_password` and clear-text plugins work only over TLS. LDAP, Kerberos and PAM plugins are not supported.

[All error codes](README.md)
"#),
    (3104, r#"# GIONG-E3104: MySQL server error

Raised by giong-mysql, running a statement. In code: `giong::error::Code::MysqlServer`.

## What happened

The server reported an error for a statement. The message contains the server's text, `Error::server_code()` returns MySQL's error number, such as 1062 for a duplicate key or 1213 for a deadlock, and `Error::db()` gives the SQLSTATE too.

## How to fix it

- Look the number up in the MySQL manual ("Server Error Message Reference").
- Match on `Error::server_code()` in code, not on the message, which the server may translate.
- 1213 (deadlock) means the server rolled the transaction back: run it again from the start. 1205 (lock wait timeout) rolls back only the statement, unless the server has `innodb_rollback_on_timeout` on, which rolls back the whole transaction, as 1206 (lock table full) does. giong-mysql reads that setting when connecting, and after other errors in a transaction asks the server whether the transaction is still open.
- 3024 means the statement ran longer than `Config::statement_timeout`; MySQL enforces it on `SELECT` only. On MariaDB the same limit is 1969, for every statement. A statement waiting for a table or metadata lock gives up after it too, with 1205.
- A message saying the server rolled the transaction back, or ended it before `COMMIT`, or that a statement of the transaction was given up, comes from giong-mysql rather than the server (`Error::server_code()` is `None`): the statement was not sent, because it would have run outside the transaction, or the transaction may hold work the application believes undone. Drop the transaction, which rolls it back, and run it again from the start.

[All error codes](README.md)
"#),
    (3105, r#"# GIONG-E3105: MySQL type mismatch

Raised by giong-mysql, parameters and `Row::get`. In code: `giong::error::Code::MysqlType`.

## What happened

A value could not be converted between Rust and MySQL without losing something: a number that does not fit the Rust type, a binary column read as text, a time outside DATETIME's range, or a NULL read into a type that cannot hold it. A wrong number of parameters is reported with this code too.

## How to fix it

- The message names the parameter or column and the types that would work.
- Read a column that can be NULL as `Option<T>`, a DECIMAL as `String` (it stays exact), and binary columns as `Vec<u8>` or `&[u8]`.

[All error codes](README.md)
"#),
    (3106, r#"# GIONG-E3106: wrong number of rows

Raised by giong-mysql, `query_one` and `query_opt`. In code: `giong::error::Code::MysqlRowCount`.

## What happened

`query_one` expects exactly one row and `query_opt` at most one, and the statement returned another number.

## How to fix it

- Use `query_opt` when the row may be missing, and `query` when there can be several.
- Add a `LIMIT 1` or a unique condition if exactly one row is meant.
- `insert` does not raise this code: since 0.7.0 it returns `Ok(None)` when the statement generated no `AUTO_INCREMENT` id.

[All error codes](README.md)
"#),
    (3107, r#"# GIONG-E3107: MySQL result too large

Raised by giong-mysql, reading a result. In code: `giong::error::Code::MysqlTooLarge`.

## What happened

A result was larger than `Config::max_result_size` (64 MiB by default). The limit keeps one query from using all of a worker's memory. The connection stays usable.

## How to fix it

- Fetch fewer rows at a time (`LIMIT`, or keyset pagination).
- Raise `Config::max_result_size` if the result really has to be this big.

[All error codes](README.md)
"#),
    (3108, r#"# GIONG-E3108: MySQL connection closed

Raised by giong-mysql, any statement. In code: `giong::error::Code::MysqlClosed`.

## What happened

The connection is closed: the server closed it (restart, `KILL`, `wait_timeout`), the network failed, an earlier error broke it, the server asked for a local file (`LOAD DATA LOCAL INFILE`), which giong-mysql never sends, or a statement sent through `Pool::batch_execute` left a transaction open, or `autocommit` off, on a connection the pool shares between tasks. In that last case the pool closes the connection so that the statements of other tasks are not taken into the transaction: everything since it began is rolled back, and the statements in flight on that connection fail with this error.

The pool also closes a connection given back from `Pool::get` whose session it could not reset (the reset failed), and one whose default database a `USE` changed when `Config::database` is not set, since the reset cannot undo that.

## How to fix it

- Open a new connection; a `Pool` does this by itself on the next `get`.
- If it happens often, look for server-side timeouts (`wait_timeout`, a proxy's idle timeout) and the server's error log.
- If the message says a transaction was left open, run transactions on a connection of the task's own: `Pool::get`, then `transaction()`.
- If the message names `USE`, set `Config::database`, or name the database in the statements instead.

[All error codes](README.md)
"#),
    (3109, r#"# GIONG-E3109: MySQL pool wait timed out

Raised by giong-mysql, `Pool::get` and the pool's statement methods (`Pool::query` and the others). In code: `giong::error::Code::MysqlPoolTimeout`.

## What happened

No pooled connection became free within the pool's wait timeout (5 seconds by default). Every connection was busy the whole time: taken with `Pool::get`, or, for `get`, running shared statements that did not finish in time.

Or the pool could not open one. The message then says that none is open, or that all that are open are taken, how many are being opened, and with what error the last attempt to open one failed (`GIONG-E3102` or another). After a failure the pool makes one attempt at a time, and the other tasks wait for it. A server that takes connections and does not answer shows here rather than as `GIONG-E3102` when the wait timeout is shorter than the connect timeout (10 seconds by default).

## How to fix it

- If the message says that none is open, or that the last attempt to open one failed, look at the server and at that error first (see [GIONG-E3102](E3102.md)): a larger pool does not help.
- Look for statements that hold connections for long: slow queries, transactions left open while doing other work.
- Size the pool to the database's cores, not to the number of tasks; more connections than cores make every statement slower.
- Raise the wait timeout only if requests can afford to wait longer.

[All error codes](README.md)
"#),
    (3110, r#"# GIONG-E3110: MySQL protocol error

Raised by giong-mysql. In code: `giong::error::Code::MysqlProtocol`.

## What happened

The server sent something that is not the MySQL protocol, or that giong-mysql does not understand, such as a packet out of sequence. The connection was closed.

## How to fix it

- Check that the host and the port are a MySQL server (not a proxy speaking another protocol, nor the X Protocol port 33060).
- If it is a standard MySQL 8.0 or later server, please report it at https://github.com/giong-run/Giong/issues with the server version.

[All error codes](README.md)
"#),
    (3111, r#"# GIONG-E3111: statement refused before sending

Raised by giong-mysql, `Pool::query`, `Pool::query_one`, `Pool::query_opt`, `Pool::execute` and `Pool::insert`. In code: `giong::error::Code::MysqlStatement`.

## What happened

The statement was refused before anything was sent. The pool's own methods run statements on connections that several tasks share at once, and the statement would have changed what the other tasks' statements run in:

- It controls a transaction or locks (`BEGIN`, `START TRANSACTION`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE`, `XA`, `LOCK`, `UNLOCK`): a transaction begun there would take in the statements of the other tasks, and a `COMMIT` there commits nothing of yours.
- It changes the session: `SET` (but `SET GLOBAL`), `USE`, `CREATE` or `DROP TEMPORARY TABLE`, `GET_LOCK`, or an assignment to a user variable (`@v := ...`, `SELECT ... INTO @v`). The other tasks would run in the changed session, with other settings, a temporary table hiding a real one, or a lock they never asked for.

## How to fix it

- Take a connection for the task with `Pool::get`, and run the transaction on it with `transaction()`: dropping the transaction without `commit` rolls it back.
- Run session statements on a connection from `Pool::get` too. When the connection goes back to the pool, its session is reset (`COM_RESET_CONNECTION`, then the configuration's session settings again), so the change does not reach other tasks.
- For a setting every connection needs, use `Config::session_variable` instead: it is set when connecting, and again after each reset.
- A whole transaction in one string (`START TRANSACTION; ...; COMMIT`) can go through `Pool::batch_execute`; if it leaves a transaction open, or turns `autocommit` off, the connection is closed and everything since is rolled back (GIONG-E3108).

[All error codes](README.md)
"#),
    (3201, r#"# GIONG-E3201: invalid Redis configuration

Raised by giong-redis, building a `Config`, parsing a URL, in `Cluster::connect` (feature `cluster`), or when the sentinels of `Config::sentinels` (feature `sentinel`) cannot be read. In code: `giong::error::Code::RedisConfig`.

## What happened

The configuration or the connection URL is not valid. The message names the setting or the part of the URL.

## How to fix it

- The URL form is `redis://user:password@host:port/database`, `rediss://...` for TLS, and `redis+unix:///path/to/redis.sock?db=N` for a Unix socket; percent-encode special characters in the password.
- The parameters understood are `db`, `client-name`, `connect-timeout`, `response-timeout`, `cacert` (for `rediss://` only), `tls=disable` and `sentinel-password` (for `redis+sentinel://` only); any other parameter is refused rather than ignored.
- A `redis+sentinel://` URL (feature `sentinel`) lists the sentinels and names the master in its path: `redis+sentinel://:password@s1:26379,s2:26379,s3/mymaster/0`; the port is 26379 unless given. Without the feature, such a URL is refused with this code.
- A password is not sent in clear text to another machine: with a password, a `redis://` connection to anything but a loopback address or a Unix socket is refused when it opens. Use `rediss://` (TLS); on a network you trust, add `?tls=disable` to the URL, or `Config::tls(Tls::Disable)` in code.
- giong-redis built without its `tls` feature (`default-features = false`) refuses a `rediss://` or `rediss+sentinel://` URL: turn the feature on (remove `default-features = false`), or write `redis://` on a network you trust.
- A user name needs a password: Redis logs in an ACL user with both.
- A client name cannot contain spaces (Redis refuses it).
- `Config::sentinels` needs at least one sentinel, each `host:port`, `host` or `[ipv6]:port`, and the name of the master they monitor; a sentinel's password is sent in clear text to another machine only with `Tls::Disable`, as the server's.
- `Cluster::connect` refuses a seed with sentinels (a cluster fails over by itself), and needs at least one seed, reached over TCP (not a Unix socket), with database 0 (a cluster has no other), and part of a cluster: a server that answers `CLUSTER SLOTS` with an error is reached with `Client::connect` or a `Pool` instead.

[All error codes](README.md)
"#),
    (3202, r#"# GIONG-E3202: cannot connect to Redis

Raised by giong-redis, opening a connection. In code: `giong::error::Code::RedisConnect`.

## What happened

Opening the connection failed before it could be used: name resolution, the TCP or Unix socket connection, TLS, the `HELLO 3` handshake, selecting the database, or the connect timeout (10 seconds by default). The cause is in the message.

With sentinels (`Config::sentinels`, feature `sentinel`), also: no sentinel monitors a master by the name given, or no primary was found within the connect timeout. The message then says what each sentinel answered: no answer, an error, or the address it named and why that was not used (it did not answer, or `ROLE` said it is a replica, as during a failover).

## How to fix it

- Check the host and the port (6379 by default; the TLS port is the server's `tls-port`), and that the server accepts connections from here (`bind`, `protected-mode`, firewalls).
- For TLS errors, see the TLS code in the message (`GIONG-E2xxx`); the server's certificate must name the host you connect to. A TLS client on the plain port, or a plain client on the TLS port, fails here too.
- giong-redis speaks RESP3, which needs Redis 6 or later, or Valkey: older servers are refused with this code.
- A database number the server does not have (`databases` in redis.conf, 16 by default) is refused with this code.
- If the server is slow to accept, raise `Config::connect_timeout`.
- With sentinels: check the master name against `sentinel monitor <name> ...` in sentinel.conf (or `SENTINEL MASTERS`), and that the addresses are the sentinels' (port 26379 by default), not the servers'. During a failover a sentinel may name the old primary, now a replica, for a moment: connecting asks again until the connect timeout, so raise it if failovers take longer here (`down-after-milliseconds` plus the failover itself). A primary address that the sentinels announce must be reachable from the client (`replica-announce-ip`, `sentinel announce-hostnames`).

[All error codes](README.md)
"#),
    (3203, r#"# GIONG-E3203: Redis authentication failed

Raised by giong-redis, logging in. In code: `giong::error::Code::RedisAuth`.

## What happened

The server refused the user name or the password (`WRONGPASS`), asked for a password that was not given (`NOAUTH`), or the ACL user may not run `HELLO` (`NOPERM`).

## How to fix it

- Check the user name and the password; without `Config::user`, the password is the `default` user's (`requirepass`).
- `ACL LIST` on the server shows the users, whether they are on, and their passwords' hashes.
- An ACL user needs permission for `HELLO` (in `+@connection`) to connect, and for `SELECT` when `Config::database` is not 0. With sentinels, it also needs `ROLE`, which checks that the server the sentinels named is the primary.
- With sentinels (`Config::sentinels`), a refusal by every sentinel is reported with this code too: their password is `Config::sentinel_password` (`?sentinel-password=` in a `redis+sentinel://` URL), the sentinels' `requirepass`, never the server's.

[All error codes](README.md)
"#),
    (3204, r#"# GIONG-E3204: Redis server error

Raised by giong-redis, running a command. In code: `giong::error::Code::RedisServer`.

## What happened

The server answered the command with an error. The message contains the server's text, and `Error::server_code()` its code: `ERR`, `WRONGTYPE`, `NOSCRIPT`, `READONLY`, `OOM`, `BUSY`...

It is also the error of an atomic pipeline (`Pipeline::atomic`) that the server did not run because a key watched on the connection changed: `EXEC` answered nil. Outside a `Watch` that only happens when a `WATCH` was left behind, and `Error::server()` is `None`.

## How to fix it

- Match on `Error::server_code()` in code, not on the message.
- "the transaction did not run": nothing in the pipeline ran. Use `client.watch(&keys)` for optimistic transactions, and run the pipeline with `watch.exec`, which returns `None` in this case.
- `WRONGTYPE`: the key holds another type than the command works on; `TYPE key` says which.
- `MOVED` and `ASK` come from Redis Cluster: connect with `Cluster::connect` (feature `cluster`), which sends each command to the node that serves its keys. `READONLY`: the server is a replica; connect to the primary. `NOSCRIPT`: load the script with `SCRIPT LOAD`, or send it with `EVAL`.
- `Error::is_transient()` is true for `LOADING`, `BUSY`, `TRYAGAIN`, `MASTERDOWN` and `CLUSTERDOWN`, which can be retried after a pause.

[All error codes](README.md)
"#),
    (3205, r#"# GIONG-E3205: Redis type mismatch

Raised by giong-redis, reading a reply as a Rust type. In code: `giong::error::Code::RedisType`.

## What happened

A reply could not be converted to the Rust type asked for without losing something: a missing key (nil) read into a type that cannot hold it, a number that does not fit, bytes that are not UTF-8 read as `String`, or an array of another length than the tuple.

## How to fix it

- Read a key that may be missing as `Option<T>`, binary values as `Vec<u8>`, and replies you are unsure of as `Value`.
- The message names the reply that arrived and the types that would work.

[All error codes](README.md)
"#),
    (3206, r#"# GIONG-E3206: command refused before sending

Raised by giong-redis, before sending a command. In code: `giong::error::Code::RedisCommand`.

## What happened

The command was refused before anything was sent, because it would change the connection for the other tasks sharing it, or block them: `MULTI`/`EXEC`, `WATCH`, `SELECT`, `AUTH`/`HELLO`, the `SUBSCRIBE` family, `MONITOR`, `QUIT`/`RESET`, `CLIENT REPLY`, or a blocking command (`BLPOP`, `XREAD ... BLOCK`, `WAIT`...) sent with `query`.

## How to fix it

- The message says what to use instead.
- Transactions: `Pipeline::new().atomic()`, or `Client::watch` (or `Pool::take` and then `watch`) for optimistic ones.
- Another database: `Config::database`. Another user: `Config::user` and `Config::password`. Subscriptions: `PubSub::connect`.
- Blocking commands: `Client::query_blocking` on a connection of their own (`Pool::take`, or a `Client` that is not shared).

[All error codes](README.md)
"#),
    (3207, r#"# GIONG-E3207: Redis reply too large

Raised by giong-redis, reading a reply. In code: `giong::error::Code::RedisTooLarge`.

## What happened

A reply was larger than `Config::max_reply_size` (64 MiB by default). The limit keeps one command from using all of a worker's memory. The reply was read and thrown away as it arrived; the connection stays usable. A push message over the limit (a client-side caching invalidation, say) answers no command, so it is thrown away without an error.

## How to fix it

- Read less at a time: `SCAN`, `HSCAN` and `ZRANGE` with a range or `LIMIT` instead of `KEYS`, `HGETALL` or a whole sorted set.
- Raise `Config::max_reply_size` if the reply really has to be this big.

[All error codes](README.md)
"#),
    (3208, r#"# GIONG-E3208: Redis connection closed

Raised by giong-redis, any command. In code: `giong::error::Code::RedisClosed`.

## What happened

The connection is closed: the server closed it (restart, `CLIENT KILL`, `timeout` in redis.conf, the output buffer limits), the network failed, or an earlier error broke it. Commands that were waiting for their replies fail with this code; they may or may not have run.

## How to fix it

- Open a new connection; a `Pool` does this by itself for the next command.
- A `PubSub` that fails with this code missed the messages sent while it was down: connect and subscribe again.
- If it happens often, look at the server's log, its `timeout` setting, and idle timeouts in proxies or load balancers on the way.

[All error codes](README.md)
"#),
    (3209, r#"# GIONG-E3209: Redis pool wait timed out

Raised by giong-redis, `Pool::take` and the pool's command methods. In code: `giong::error::Code::RedisPoolTimeout`.

## What happened

No pooled connection became available within the pool's wait timeout (5 seconds by default): every connection was taken with `Pool::take` the whole time, or, for `take`, carrying shared commands that were not answered in time.

Or the pool could not open one. The message then says that none is open, or that all that are open are taken, how many are being opened, and with what error the last attempt to open one failed (`GIONG-E3202` or another). After a failure the pool makes one attempt at a time, and the other tasks wait for it. A server that takes connections and does not answer shows here rather than as `GIONG-E3202` when the wait timeout is shorter than the connect timeout (10 seconds by default).

## How to fix it

- If the message says that none is open, or that the last attempt to open one failed, look at the server and at that error first (see [GIONG-E3202](E3202.md)): a larger pool does not help.
- Look for tasks that hold a `PooledClient` for long, such as one waiting in a blocking command.
- Commands sent with the pool's methods share connections and seldom wait; take a connection only for `WATCH` and blocking commands.
- Raise the pool's size or its wait timeout if the load really needs it.

[All error codes](README.md)
"#),
    (3210, r#"# GIONG-E3210: Redis protocol error

Raised by giong-redis. In code: `giong::error::Code::RedisProtocol`.

## What happened

The server sent something that is not RESP3, or a reply when no command was waiting for one. The connection was closed.

## How to fix it

- Check that the host and the port are a Redis (6 or later) or Valkey server, and not a proxy speaking another protocol.
- If it is, please report it at https://github.com/giong-run/Giong/issues with the server's name and version.

[All error codes](README.md)
"#),
    (3211, r#"# GIONG-E3211: Redis reply timed out

Raised by giong-redis, waiting for a reply. In code: `giong::error::Code::RedisTimeout`.

## What happened

The reply did not arrive within `Config::response_timeout` (30 seconds by default). The command may still have run on the server. The connection stays usable: the late reply is thrown away when it comes.

## How to fix it

- Look for slow commands on the server (`SLOWLOG GET`), such as `KEYS` or a large `SORT`, and for the server being busy (`LATENCY DOCTOR`).
- Set the timeout near what the caller can wait, such as 500 ms for a cache.
- Blocking commands sent with `Client::query_blocking` are not bound by it.

[All error codes](README.md)
"#),
    (3212, r#"# GIONG-E3212: keys in different cluster slots

Raised by giong-redis's `Cluster` (feature `cluster`), before sending a command. In code: `giong::error::Code::RedisCrossSlot`.

## What happened

The keys of one command (`MGET a b`, `MSET`, `SUNIONSTORE`, `EVAL` with several keys), or of a pipeline made atomic with `.atomic()`, are in different hash slots of the Redis Cluster. One node serves each slot, and a command, or a transaction, runs on one node only, so no node could run it. Nothing was sent. The message names two of the keys and their slots.

## How to fix it

- Give keys that are used together a common hash tag: only the part between the first `{` and the next `}` is hashed, so `{user:42}:cart` and `{user:42}:orders` are in one slot.
- Without a transaction, send one command per key in a `Pipeline` (not atomic): a pipeline may span slots and nodes, and `Cluster::pipeline` sends each part to its node at once and returns the replies in order.
- `CLUSTER KEYSLOT key` tells the slot of a key.

[All error codes](README.md)
"#),
    (3213, r#"# GIONG-E3213: Redis Cluster unavailable

Raised by giong-redis's `Cluster` (feature `cluster`). In code: `giong::error::Code::RedisCluster`.

## What happened

The Redis Cluster could not serve the command, for one of these reasons, which the message names:

- no node serves the command's hash slot, even after the slot map was read again (the cluster is down, or a slot has no primary: `CLUSTERDOWN`);
- the command was redirected (`MOVED`, `ASK`) or tried again (`TRYAGAIN`, `CLUSTERDOWN`) six times without being served, as while slots are being moved;
- no node, and no seed, gave the cluster's slot map (`CLUSTER SLOTS`).

The error is transient (`Error::is_transient`). The command was not run; one in flight when a node's connection broke fails with `GIONG-E3208` instead, since it may have run.

## How to fix it

- Try again a little later; `Cluster` reads the slot map again by itself and follows failovers and resharding.
- `CLUSTER INFO` on a node shows the cluster's state (`cluster_state:ok`) and `CLUSTER SLOTS` which node serves which slots.
- `Cluster::connect` refuses a seed that is not part of a cluster with `GIONG-E3201`: reach such a server with `Client::connect` or a `Pool`.

[All error codes](README.md)
"#),
    (3601, r#"# GIONG-E3601: invalid QUIC configuration

Raised by giong-quic, building a `ServerConfig`, `ClientConfig` or `TransportConfig`. In code: `giong::error::Code::QuicConfig`.

## What happened

The configuration cannot work for QUIC. QUIC carries TLS 1.3 only (RFC 9001), so a rustls configuration that allows no TLS 1.3 is refused; QUIC also requires an ALPN protocol to be agreed, so a configuration with no `alpn_protocols` is refused. The first packets of each connection are protected with AES-128-GCM whatever the handshake picks, so a configuration whose cipher suites are without `TLS13_AES_128_GCM_SHA256` is refused. A transport setting out of range (for example a window larger than 2^62 bytes) is refused too.

Binding an endpoint raises it as well when `GIONG_QUIC_ENGINE` in the environment names no engine: its values are `native`, giong's own and the default, and `quinn`.

## How to fix it

- Build the rustls configuration with TLS 1.3 enabled (rustls' defaults include it).
- Keep `TLS13_AES_128_GCM_SHA256` among the cipher suites; put the one you want before it.
- Set `alpn_protocols`, for example `vec![b"h3".to_vec()]` for HTTP/3.
- Keep transport settings within the ranges given in their documentation.
- Unset `GIONG_QUIC_ENGINE`, or set it to `native` or `quinn`.

[All error codes](README.md)
"#),
    (3602, r#"# GIONG-E3602: cannot set up the QUIC connection

Raised by giong-quic, `Endpoint::connect`. In code: `giong::error::Code::QuicConnect`.

## What happened

The handshake did not complete. The server did not answer over UDP before the idle timeout, refused the connection, or the TLS handshake failed: the certificate is not valid for the server name, or client and server offer no common ALPN protocol. The underlying reason is in the message.

`connect` also raises it at once, with nothing sent, when the endpoint's socket cannot send to the server's address: the endpoint is bound to an IPv4 address and the server's is IPv6, or it is bound to one IPv6 address (on Windows also to `[::]`) and the server's is IPv4. The message then names both addresses.

## How to fix it

- Check that the server listens on that address and that UDP to it is not blocked by a firewall.
- Check that the server's certificate covers the server name passed to `connect`.
- Bind the client endpoint to an address of the server's family: `0.0.0.0:0` for an IPv4 server, `[::]:0` for an IPv6 one. On Linux and macOS, `[::]:0` reaches IPv4 servers too, but not on a Linux system with `net.ipv6.bindv6only` set, where the connect fails only after the idle timeout.
- Make the client's and server's `alpn_protocols` share at least one protocol.
- If the message says that the task that drives the endpoint panicked, connect again: the endpoint goes on. Look for the panic itself in the program's output.
- If the message says that code of the TLS configuration panicked, that is the application's part of a rustls configuration (what chooses or checks a certificate, logs secrets or keeps sessions): this program's, or the peer's when the connection was aborted by the peer. Fix the panic, which that program's output shows.

[All error codes](README.md)
"#),
    (3603, r#"# GIONG-E3603: the QUIC connection was lost

Raised by giong-quic, by any operation on a `Connection` or its streams. In code: `giong::error::Code::QuicConnectionLost`.

## What happened

The connection is closed. The peer closed it (with an application or transport error code, given in the message), this side closed it, no packet arrived for longer than the idle timeout, or the task that drives the endpoint ended with a panic.

A message that begins `the stream is closed` is about one stream alone: it was finished or reset before, so it takes no more data (`write_all`, `finish`), and nobody can stop it any more (`stopped`). The connection and its other streams go on.

## How to fix it

- Open a new connection; a lost QUIC connection does not come back.
- If it timed out on an idle connection, raise `TransportConfig::idle_timeout` or send something periodically.
- If the peer closed it with an error, the peer's logs say why.
- If only the stream is closed, write to it before `finish` or `reset`, and open another stream for more.
- If the message says that the task that drives the endpoint panicked, every connection of the endpoint is lost with it, and the endpoint goes on: connect again, and look for the panic itself in the program's output.
- If the message says that code of the TLS configuration panicked, that is the application's part of a rustls configuration (what keeps sessions, say): this program's, or the peer's when the connection was aborted by the peer. Fix the panic, which that program's output shows. The endpoint's other connections go on.

[All error codes](README.md)
"#),
    (3604, r#"# GIONG-E3604: the QUIC stream was reset

Raised by giong-quic, reading or writing a stream. In code: `giong::error::Code::QuicStreamReset`.

## What happened

The peer abandoned the stream: it reset the half it was sending (`RESET_STREAM`), or asked this side to stop sending (`STOP_SENDING`). The application error code the peer chose is in the message.

## How to fix it

- Treat it as the peer cancelling this request; the connection and its other streams are unaffected.
- Retry on a new stream if the request is safe to repeat.

[All error codes](README.md)
"#),
    (3605, r#"# GIONG-E3605: the server refused the 0-RTT data

Raised by giong-quic, reading, writing or finishing a stream that a client opened in 0-RTT data (`Endpoint::connect_early`). In code: `giong::error::Code::QuicEarlyDataRejected`.

## What happened

The client resumed an earlier session and sent the first bytes of this stream with the handshake, as early data. The server did not take early data on this connection (its ticket expired, it was used before, or the server does not accept early data), so nothing of the stream reached the server's application. The connection itself is fine.

## How to fix it

- Send the request again on a new stream of the same connection: once `Connection::handshake` has returned, a new stream is no longer early data.
- giong-http's HTTP/3 client does this by itself.

[All error codes](README.md)
"#),
    (4001, r#"# GIONG-E4001: the message ends in the middle of a field

Raised by giong-proto, when decoding a message (`View::decode`) or encoding one (`Encode::encode`). In code: `giong_proto::ErrorKind::Truncated`.

> giong-proto is a prototype for giong 1.1 and is not published yet. When it is, these codes move into `giong::error::Code`.

## What happened

The input stops before a field is complete: a varint's last byte, the 4 or 8 bytes of a fixed-width value, or the bytes a length prefix promised are missing. The error names the field number and the offset, counted from the start of the innermost message being read.

Almost always the message was cut off before it reached the decoder: the bytes of a gRPC frame or a file record were read only in part, or a buffer was reused before the whole message arrived.

## How to fix it

- Pass the whole message to `decode`. With length-prefixed framing (gRPC, a log file), read the prefix, then exactly that many bytes, then decode.
- If the sender is yours, check that it sends `encoded_len()` bytes and not a buffer's capacity or an older length.

[All error codes](README.md)
"#),
    (4002, r#"# GIONG-E4002: malformed varint

Raised by giong-proto, when decoding a message (`View::decode`) or encoding one (`Encode::encode`). In code: `giong_proto::ErrorKind::BadVarint`.

> giong-proto is a prototype for giong 1.1 and is not published yet. When it is, these codes move into `giong::error::Code`.

## What happened

A varint runs for more than 10 bytes, or its tenth byte holds more than the top bit of a 64-bit number. No protobuf encoder writes either.

## How to fix it

- Check that the bytes are a protobuf message of this type and that nothing (a framing header, a compression flag) was left in front of them.
- If the bytes come from storage, check them for corruption.

[All error codes](README.md)
"#),
    (4003, r#"# GIONG-E4003: invalid field tag

Raised by giong-proto, when decoding a message (`View::decode`) or encoding one (`Encode::encode`). In code: `giong_proto::ErrorKind::BadTag`.

> giong-proto is a prototype for giong 1.1 and is not published yet. When it is, these codes move into `giong::error::Code`.

## What happened

A field tag is invalid: field number 0, a field number above 536 870 911 (2^29 - 1), wire type 6 or 7, or a tag written in more than 5 bytes. Decoding stops there, because nothing after a bad tag can be trusted.

Common causes: the bytes are not protobuf (JSON, text, an HTML error page), they are compressed, or they start at the wrong offset.

## How to fix it

- Check the content type and the compression flag of what you received before decoding it as protobuf.
- Check that the offset you decode from is the start of the message, after any framing.

[All error codes](README.md)
"#),
    (4004, r#"# GIONG-E4004: unbalanced group

Raised by giong-proto, when decoding a message (`View::decode`) or encoding one (`Encode::encode`). In code: `giong_proto::ErrorKind::BadGroup`.

> giong-proto is a prototype for giong 1.1 and is not published yet. When it is, these codes move into `giong::error::Code`.

## What happened

A proto2 group is not closed properly: an end-group tag with no group open, an end-group tag for a different field number than the group it closes, or input that ends inside a group.

## How to fix it

- The sender's encoder is broken or the bytes are corrupted: compare the `.proto` on both sides.
- Groups are a proto2 feature that newer code should not use; prefer a nested message field.

[All error codes](README.md)
"#),
    (4005, r#"# GIONG-E4005: string field is not UTF-8

Raised by giong-proto, when decoding a message (`View::decode`) or encoding one (`Encode::encode`). In code: `giong_proto::ErrorKind::BadUtf8`.

> giong-proto is a prototype for giong 1.1 and is not published yet. When it is, these codes move into `giong::error::Code`.

## What happened

A field declared `string` in the `.proto` holds bytes that are not valid UTF-8. giong-proto checks every `string` field once at decode, so that the views can hand out `so that the views can hand out `&str` without checking again (Google's libraries and prost reject such input as well).str` without checking again. prost rejects such input too, and so do Google's libraries for proto3; for proto2 `string` fields Google's libraries accept it unchecked, and giong-proto does not (yet).

## How to fix it

- If the field carries binary data (hashes, encrypted values, images), declare it `bytes` in the `.proto`; the wire format is the same, so this change is compatible.
- If the sender is meant to send text, fix its encoding: text from a database or a file may be in Latin-1 or another code page and must be converted to UTF-8 before it is sent.

[All error codes](README.md)
"#),
    (4006, r#"# GIONG-E4006: messages nested too deeply

Raised by giong-proto, when decoding a message (`View::decode`) or encoding one (`Encode::encode`). In code: `giong_proto::ErrorKind::TooDeep`.

> giong-proto is a prototype for giong 1.1 and is not published yet. When it is, these codes move into `giong::error::Code`.

## What happened

Messages (or groups) are nested more than 100 levels deep, the same limit as Google's C++ library and prost. The limit stops a small hostile input (a message that contains itself thousands of times) from exhausting the stack.

## How to fix it

- Flatten the data: a tree that deep is better sent as a list of nodes that refer to each other by id.
- If the data must stay nested, split it over several messages.

[All error codes](README.md)
"#),
    (4007, r#"# GIONG-E4007: malformed packed field

Raised by giong-proto, when decoding a message (`View::decode`) or encoding one (`Encode::encode`). In code: `giong_proto::ErrorKind::BadPacked`.

> giong-proto is a prototype for giong 1.1 and is not published yet. When it is, these codes move into `giong::error::Code`.

## What happened

A packed repeated field is inconsistent: its length is not a multiple of 4 (fixed32, sfixed32, float) or 8 (fixed64, sfixed64, double), or its last varint runs past the end of the field.

## How to fix it

- The sender's encoder is broken or the bytes are corrupted: compare the `.proto` on both sides, in particular the type of the repeated field (an `int32` field on one side and a `fixed32` field on the other produce this).

[All error codes](README.md)
"#),
    (4008, r#"# GIONG-E4008: message larger than 2 GiB

Raised by giong-proto, when decoding a message (`View::decode`) or encoding one (`Encode::encode`). In code: `giong_proto::ErrorKind::TooLarge`.

> giong-proto is a prototype for giong 1.1 and is not published yet. When it is, these codes move into `giong::error::Code`.

## What happened

`encode` was asked to write a message larger than 2 GiB (2^31 - 1 bytes). Protobuf frames messages and fields with lengths that readers treat as signed 32-bit numbers, so no implementation can read such a message. Nothing was written.

## How to fix it

- Split the data over several messages, or send it as a stream (a gRPC streaming call) instead of one message.
- For a large file, send it in pieces of a few MiB each.

[All error codes](README.md)
"#),
    (4101, r#"# GIONG-E4101: invalid gRPC metadata

Raised by giong-grpc's `Metadata::add`, for a metadata entry that cannot be sent as written. In code: `giong::error::Code::GrpcInvalidMetadata`.

## What happened

One of these:

- The name is not made of lowercase letters, digits, `-`, `_` and `.`, or it is empty. gRPC metadata names are lowercase, and `Metadata::add` refuses an uppercase letter instead of changing the name it was given.
- The name is one gRPC or HTTP keeps for itself: a name that starts with `grpc-`, or one of `accept-encoding`, `connection`, `content-encoding`, `content-length`, `content-type`, `date`, `host`, `keep-alive`, `proxy-connection`, `te`, `trailer`, `transfer-encoding`, `upgrade`. HTTP/2 forbids the fields that belong to one connection (`connection`, `keep-alive`, `proxy-connection`, `transfer-encoding`, `upgrade`), so they could never reach the other side.
- The value of a text entry (a name that does not end in `-bin`) has a byte outside printable ASCII (space to `~`).

The message names the entry and where the bad byte is, without repeating the value.

## How to fix it

- Give an entry that carries arbitrary bytes a name ending in `-bin`. giong-grpc sends those base64-encoded and decodes them on the other side.
- Set the deadline with `CallOptions::timeout` and compression with `CallOptions::compress`, not with `grpc-timeout` or `grpc-encoding` entries.
- Check names and values that come from outside the program before adding them.

[All error codes](README.md)
"#),
    (4102, r#"# GIONG-E4102: gRPC message too large

Raised by giong-grpc, on the side that reads a message past its limit or is asked to write one. The call ends with `RESOURCE_EXHAUSTED`. In code: `giong::error::Code::GrpcMessageTooLarge`.

## What happened

A message is larger than the limit of this side: 4 MiB unless set otherwise. The limit counts the message after decompression, so a small compressed message that inflates past it is refused too, before the whole of it is inflated. The length prefix is checked before any of the message is buffered: an oversized message costs the reader five bytes.

The message gives the size and the limit.

## How to fix it

- If messages this large are expected, raise the limit on the side that refused: `Server::max_message_size` or `ChannelBuilder::max_message_size`.
- Otherwise split the data: a server-streaming or client-streaming method sends it as many messages and neither side holds all of it at once.

[All error codes](README.md)
"#),
    (4103, r#"# GIONG-E4103: gRPC protocol error

Raised by giong-grpc when the other end does not speak gRPC as specified. A server ends the call with `INTERNAL` (or `UNIMPLEMENTED` when a unary method got no message or more than one); a client returns the status to the caller. In code: `giong::error::Code::GrpcProtocol`.

## What happened

One of these, named in the message:

- A message is cut short: the stream ended inside a length prefix or inside a message.
- A frame's first byte is not 0 or 1, or it is 1 (compressed) on a call that named no `grpc-encoding`.
- Compressed data is not a valid gzip stream, or its checksum or length does not match.
- A response has no `grpc-status`, or one that is not a number; or the response is not `application/grpc` and its HTTP status is not one gRPC maps.
- A `grpc-timeout` is not up to 8 digits and one of `H`, `M`, `S`, `m`, `u`, `n`.
- A `-bin` metadata value is not base64.
- A request is not a POST over HTTP/2.
- A unary or server-streaming method received no request message or more than one; a unary or client-streaming call returned no response message or more than one.

## How to fix it

- Check that the address is a gRPC server (not a REST endpoint, a load balancer health page or a gRPC-Web proxy), and that the client calls the method with the kind (unary, streaming) its `.proto` declares.
- Check that every proxy between the two forwards HTTP/2 end to end, trailers included. A proxy that downgrades to HTTP/1.1 or drops trailers produces a response without `grpc-status`.
- Regenerate both sides from the same `.proto` if a method changed between unary and streaming.

[All error codes](README.md)
"#),
    (4104, r#"# GIONG-E4104: unsupported gRPC message encoding

Raised by giong-grpc when a message is compressed with an encoding this side does not have. The call ends with `UNIMPLEMENTED`. In code: `giong::error::Code::GrpcEncoding`.

## What happened

The `grpc-encoding` of a request or a response names a compression other than `gzip` or `identity` (for example `snappy`, `zstd` or `deflate`). giong-grpc implements those two. A server that refuses a request this way answers with `grpc-accept-encoding: identity,gzip`, which tells the client what to use.

## How to fix it

- Configure the other end to compress with gzip or not at all. Every gRPC implementation supports both.
- giong-grpc itself only ever sends `gzip` or `identity`, so on a call between two giong programs this means something between them rewrote the messages.

[All error codes](README.md)
"#),
    (4105, r#"# GIONG-E4105: gRPC message is not valid protobuf

Raised by giong-grpc when a received message does not decode as the type its method declares. The call ends with `INTERNAL`. In code: `giong::error::Code::GrpcDecode`.

## What happened

The bytes of a request (on a server) or a response (on a client) are not a valid protobuf encoding of the method's message type. The message carries the giong-proto code that says what is wrong with the bytes, for example [GIONG-E4002](E4002.md) for a malformed varint or [GIONG-E4005](E4005.md) for a string that is not UTF-8.

## How to fix it

- Follow the giong-proto code in the message: its page says what the bytes violate.
- Check that both sides were generated from the same `.proto`. A field whose type changed (a `string` that became a message, a varint that became fixed) decodes as garbage on the side with the old definition; add fields under new numbers instead.
- A handler that wants the bytes whatever they hold reads them with `as_bytes` and never decodes.

[All error codes](README.md)
"#),
    (4106, r#"# GIONG-E4106: gRPC connection failed

Raised by giong-grpc's client when the connection for a call could not be opened, or broke before the call ended. The call ends with `UNAVAILABLE`. In code: `giong::error::Code::GrpcTransport`.

## What happened

The call never reached a status from the server. The message carries the underlying error and its own code: a refused or timed-out connection, a name that does not resolve, a TLS handshake that failed, a connection the server closed or reset while the call was open, or a server that does not speak HTTP/2.

Whether the server ran the method is unknown when the connection broke after the request was sent.

## How to fix it

- Follow the code of the underlying error in the message.
- Check the address given to `Channel::new`: `http://` speaks HTTP/2 without TLS, `https://` negotiates HTTP/2 with ALPN. A TLS server reached over `http://`, or the reverse, fails here.
- Retry calls that are safe to repeat. giong-grpc does not retry by itself, because it cannot know whether the method is.

[All error codes](README.md)
"#),
    (4107, r#"# GIONG-E4107: invalid gRPC endpoint

Raised by giong-grpc's `Channel::new` and `ChannelBuilder::build`, for an address a channel cannot be made for. In code: `giong::error::Code::GrpcEndpoint`.

## What happened

The address is not an `http://` or `https://` URL with a host: the scheme is missing or is another one (`grpc://`, `dns:///`, a bare `host:port`), or the host is empty. A path, a query, a fragment or credentials (`user@`) after the scheme are refused too: a channel addresses a server, and each call adds its own `/package.Service/Method`.

## How to fix it

- Write the address as `http://host:port` for a server without TLS and `https://host:port` for one with TLS.
- Drop anything after the port (one closing `/` is accepted).

[All error codes](README.md)
"#),
    (4108, r#"# GIONG-E4108: gRPC deadline exceeded

Raised by giong-grpc when a call does not end within its deadline. The call ends with `DEADLINE_EXCEEDED`. In code: `giong::error::Code::GrpcDeadline`.

## What happened

On a client, the time given with `CallOptions::timeout` (or the channel's default, 30 seconds) passed before the call's status arrived; the client reset the stream, so the server stops working on it. On a server, the time the client sent in `grpc-timeout` (or `Server::default_timeout`, one hour, when the client sent none) passed before the handler finished; the handler's future was dropped at its next await point.

The deadline covers the whole call, streaming calls included: every message of a stream has to fit inside it.

## How to fix it

- Give long-lived streams a deadline that fits them, or raise the default with `ChannelBuilder::timeout`.
- In a handler, read `Request::deadline` and pass the time left to the calls it makes, so work for a client that has given up is not started.
- A handler that must finish a step whatever happens runs that step in its own task (`giong::spawn`); the dropped future does not take it along.

[All error codes](README.md)
"#),
    (4109, r#"# GIONG-E4109: gRPC call cancelled

Raised by giong-grpc when a call was cancelled before it ended. The call ends with `CANCELLED`. In code: `giong::error::Code::GrpcCancelled`.

## What happened

On a server: the client reset the stream or its connection closed while the handler was reading requests (`RequestStream::message`) or sending responses (`Sink::send`). For unary and client-streaming methods the handler's future is dropped instead, at its next await point, and no status is sent because nobody is left to read it.

On a client: the call was cancelled with `RequestSink::cancel` or `ClientStreaming::cancel`, its `ResponseStream` was dropped before the call's status arrived, or the server ended the call while the client was still sending (`RequestSink::send` then fails with this code, and the server's status is on the response side).

## How to fix it

- In a streaming handler, return when `send` or `message` fails; `Sink::is_closed` tells a handler that produces responses on its own whether anyone still listens.
- On a client, read the response side for the status the server gave when `send` fails. Dropping a `RequestSink` ends the requests like `finish` does; only `cancel` resets the stream.
- Free what a handler holds in `Drop`, since a cancelled handler does not run to its end.

[All error codes](README.md)
"#),
    (4110, r#"# GIONG-E4110: gRPC method not found

Raised by giong-grpc's server for a call to a service or method it does not have. The call ends with `UNIMPLEMENTED`. In code: `giong::error::Code::GrpcUnimplemented`.

## What happened

The path of the request, `/package.Service/Method`, names a service that was not added to the `Server`, or a method that service's `.proto` did not have when its code was generated. The message gives the path.

## How to fix it

- Add the service: `Server::new().add(GreeterServer::new(my_greeter))`. `Server::service_names` lists what is registered.
- Check the package name: `helloworld.Greeter` and `Greeter` are different services.
- Regenerate the server from the `.proto` the client uses if the method is new.

[All error codes](README.md)
"#),
    (4201, r#"# GIONG-E4201: the compressed data is damaged

Raised by giong-flate, when decompressing deflate, zlib or gzip data. In code: `giong_flate::ErrorKind::Damaged`.

## What happened

The deflate data does not follow RFC 1951 at some point. The error's detail says where it broke: a block of the reserved type 3, a stored block whose length does not match its complement, a Huffman code that cannot exist (more codes than its lengths allow, or a set of lengths that leaves codes unused where deflate does not allow it), a code that is not in its table, a match that reaches back before the start of the data, or code lengths that run past the number of codes. The offset is where in the input it was found.

Usually the bytes are not deflate at all: the body was declared `Content-Encoding: deflate` but is zlib or gzip, or it is not compressed. Otherwise the bytes were changed or cut and spliced in transit, or they come from a peer that is probing the decoder.

## How to fix it

- Check which format the data is: raw deflate (`giong_flate::inflate`), zlib (`giong_flate::zlib`, starts with `0x78` most of the time) or gzip (`giong_flate::gzip`, starts with `0x1f 0x8b`). `giong_flate::zlib::is_header` tells zlib from raw deflate.
- If a peer sent it, refuse the message (HTTP 400): a damaged stream cannot be repaired.
- If your own code compressed it, check that the whole output was kept, in order, and nothing was added between the pieces.

[All error codes](README.md)
"#),
    (4202, r#"# GIONG-E4202: the compressed data ends early

Raised by giong-flate, when decompressing deflate, zlib or gzip data. In code: `giong_flate::ErrorKind::Truncated`.

## What happened

The input ends before the compressed stream does: in the middle of a block, before the last block, or (zlib and gzip) before the trailer. Decoding in steps (`Inflate`, `zlib::Decoder`, `gzip::Decoder`) never raises this by itself, since more input may follow; the one-call functions and `gzip::Decoder::finish` do, when they have been given everything.

## How to fix it

- Pass all of the data. With a stream that arrives in pieces, decode in steps and call the one-call function only on the whole body.
- If the data was cut in transit (a connection closed early, a file copied in part), fetch it again.

[All error codes](README.md)
"#),
    (4203, r#"# GIONG-E4203: the data decompresses past the limit

Raised by giong-flate, when decompressing deflate, zlib or gzip data. In code: `giong_flate::ErrorKind::TooLarge`.

## What happened

The data decompresses to more bytes than the limit passed to the call. Every way to decompress takes a limit, so that a small input that expands to gigabytes (a decompression bomb: deflate can expand about 1000 times) is refused before it fills memory. Decoding stops at the limit; nothing past it is written.

## How to fix it

- If such sizes are expected, raise the limit to the largest you accept.
- Otherwise refuse the data (HTTP 413): it may be a decompression bomb.

[All error codes](README.md)
"#),
    (4204, r#"# GIONG-E4204: the checksum does not match the data

Raised by giong-flate, when decompressing deflate, zlib or gzip data. In code: `giong_flate::ErrorKind::Checksum`.

## What happened

The data decompressed, but the checksum in its trailer disagrees with it: the gzip CRC-32 or length (the length modulo 2^32), or the zlib Adler-32. The bytes were changed after they were compressed, or the trailer belongs to other data.

## How to fix it

- Fetch the data again: it was damaged on the way or on disk.
- If your own code wrote it, check that the trailer is written after all of the data, from the same checksum.

[All error codes](README.md)
"#),
    (4205, r#"# GIONG-E4205: the gzip or zlib header is not valid

Raised by giong-flate, when decompressing deflate, zlib or gzip data. In code: `giong_flate::ErrorKind::Header`.

## What happened

The data does not start with a header of the format it was decoded as. For gzip: the magic bytes `0x1f 0x8b` are missing, the method is not deflate (8), reserved flags are set, the header's CRC-16 does not match, or a name, comment or extra field is longer than 64 KiB. For zlib: the method is not deflate, the window is larger than 32 KiB, the check bits are wrong, or the stream needs a preset dictionary, which giong-flate does not support.

## How to fix it

- Check the encoding: the data may be raw deflate (`giong_flate::inflate`), the other one of zlib and gzip, or not compressed at all.
- A zlib stream with a preset dictionary needs that dictionary; giong-flate refuses such streams.

[All error codes](README.md)
"#),
    (4206, r#"# GIONG-E4206: bytes follow the end of the compressed data

Raised by giong-flate, when decompressing deflate, zlib or gzip data. In code: `giong_flate::ErrorKind::TrailingData`.

## What happened

The compressed stream ended (its last block, and for zlib its trailer) before the input did. The one-call functions require the input to be exactly one stream (for gzip, one or more whole members), so that nothing is silently dropped. Decoding in steps reports how much input it took instead.

## How to fix it

- Pass only the compressed bytes. If the stream is followed by other data on purpose, decode in steps (`Inflate`, `zlib::Decoder`) and read the rest from where `Step::read` says the stream ended.
- If a peer sent it, the message is malformed: refuse it.

[All error codes](README.md)
"#),
    (4301, r#"# GIONG-E4301: the text is not valid JSON

Raised by giong-json, when parsing text with `giong_json::parse` or `giong_json::parse_bytes`. In code: `giong_json::ErrorKind::Syntax`.

## What happened

A character appears where JSON does not allow it. The error's detail says which rule was broken, and the line, column and byte say where: a comma followed by no item (`[1,]`, `{"a": 1,}`), a key that is not in double quotes, a missing `:` or `,`, a single-quoted string, a comment (`//` or `/* */`), or a word other than `true`, `false` and `null` (`True`, `None`, `undefined`).

giong-json reads JSON strictly as RFC 8259 defines it, with no extensions: what one parser accepts loosely another reads differently, and that gap is where request smuggling and injection live. A UTF-8 byte order mark at the start is refused too.

## How to fix it

- If your own code writes the document, write it with a JSON writer (`giong_json::to_string`, `json!`) instead of by hand or with string formatting.
- If it is a configuration file written by people, remove the comments and trailing commas, or keep that file in a format that allows them.
- If a peer sent it, refuse the request (HTTP 400) and return the error's detail, which says where the text breaks.

[All error codes](README.md)
"#),
    (4302, r#"# GIONG-E4302: the JSON ends early

Raised by giong-json, when parsing text with `giong_json::parse` or `giong_json::parse_bytes`. In code: `giong_json::ErrorKind::Truncated`.

## What happened

The text ends before the value does: a string, array or object is not closed, or the text ends inside a number or a word (`tru`). The error's detail says which; its byte offset is the length of the text.

Usually the document was cut: a body read before it was all received, a `Content-Length` smaller than the body, a buffer of fixed size, or a file read while it was still being written. Parsing an empty text gives this error too.

## How to fix it

- Read the whole body before parsing it (the full `Content-Length`, or to the end of a chunked body).
- When reading line by line or in frames, check that the frame boundary does not fall inside the document.
- If a peer sent it, refuse the request (HTTP 400); fetching or sending it again usually works.

[All error codes](README.md)
"#),
    (4303, r#"# GIONG-E4303: a JSON string is not valid

Raised by giong-json, when parsing text with `giong_json::parse` or `giong_json::parse_bytes`. In code: `giong_json::ErrorKind::String`.

## What happened

A string breaks one of JSON's rules for strings:

- a control character (a byte below `0x20`, such as a raw tab or newline) appears unescaped;
- an escape that JSON does not have (`\x41`, `\'`, `\a`), or `\u` without four hexadecimal digits;
- a UTF-16 surrogate escape alone: a high one (`\ud83d`) not followed by a low one, or a low one with no high one before it. Such a string has no meaning as Unicode, and I-JSON (RFC 7493) refuses it;
- bytes that are not UTF-8 (only with `parse_bytes`; `parse` takes `&str`, which is UTF-8 already).

The line, column and byte point at the character or escape.

## How to fix it

- Write control characters as escapes: `\n`, `\t`, `\u0001`. A JSON writer (`giong_json::to_string`) does this.
- Encode text as UTF-8 before sending it, not Latin-1 or Windows-1252.
- Write characters outside the Basic Multilingual Plane as a pair of escapes (`😀`), or as UTF-8 directly.
- If a peer sent it, refuse the request (HTTP 400).

[All error codes](README.md)
"#),
    (4304, r#"# GIONG-E4304: a JSON number is not valid

Raised by giong-json, when parsing text with `giong_json::parse` or `giong_json::parse_bytes`. In code: `giong_json::ErrorKind::Number`.

## What happened

A number is not written the way JSON writes numbers: it has a leading zero (`012`), starts with `+` or `.` (`+1`, `.5`), has no digit after `-`, `.` or the exponent (`[-]`, `[1.]`, `[1e]`), or is `NaN` or `Infinity`, which JSON does not have.

Numbers that are valid but large, such as `1e400` or a 30-digit integer, are not an error: giong-json keeps them as written (`Number::as_str`) and `Number::as_f64` rounds them when asked.

## How to fix it

- Write numbers as JSON does: `-12`, `0`, `0.5`, `1e9`.
- Send `NaN` and the infinities as strings or `null`; `giong_json::Value::from(f64::NAN)` gives `null`.
- Send identifiers with leading zeros (postal codes, account numbers) as strings.

[All error codes](README.md)
"#),
    (4305, r#"# GIONG-E4305: the JSON nests deeper than the limit

Raised by giong-json, when parsing text with `giong_json::parse` or `giong_json::parse_bytes`. In code: `giong_json::ErrorKind::TooDeep`.

## What happened

Arrays and objects nest deeper than the limit: 128 levels by default, set with `Options::max_depth` up to `giong_json::MAX_DEPTH` (4096). The byte offset is the `[` or `{` that went past it.

The parser does not recurse, so depth cannot overflow the stack, but each level costs memory and real documents rarely pass a few dozen levels. A document thousands of levels deep (`[[[[...`) is usually built to exhaust a parser or the code that walks its result.

## How to fix it

- If a peer sent it, refuse the request (HTTP 400).
- If the depth is expected (deep trees, generated documents), raise the limit: `giong_json::Options::default().max_depth(1000).parse(text)`.
- Otherwise flatten the document: a list of nodes with parent ids instead of nested children.

[All error codes](README.md)
"#),
    (4306, r#"# GIONG-E4306: a JSON object has the same key twice

Raised by giong-json, when parsing text with `giong_json::parse` or `giong_json::parse_bytes`. In code: `giong_json::ErrorKind::DuplicateKey`.

## What happened

An object has the same key more than once: `{"role": "user", "role": "admin"}`. The byte offset is the second one.

RFC 8259 leaves the meaning of a repeated key open, and parsers differ: most keep the last value, some the first, some refuse. When two programs read the same document differently, a check made by one (a proxy, a signature, a validator) does not hold for the other, so I-JSON (RFC 7493) forbids repeated keys and giong-json refuses them by default. Keys are compared after escapes are decoded, so `"a"` and `"a"` are the same key.

## How to fix it

- Send each key once.
- If you must read documents with repeated keys and accept that the last value wins, as most parsers do, turn the check off: `giong_json::Options::default().allow_duplicate_keys(true).parse(text)`.
- If a peer sent it, refuse the request (HTTP 400).

[All error codes](README.md)
"#),
    (4307, r#"# GIONG-E4307: the JSON is longer than the limit

Raised by giong-json, when parsing text with `giong_json::parse` or `giong_json::parse_bytes`. In code: `giong_json::ErrorKind::TooLarge`.

## What happened

The text is longer than the limit set with `Options::max_bytes`. It is refused before any of it is read. There is no limit by default.

## How to fix it

- If the size is expected, raise the limit to the largest document you accept.
- Otherwise refuse the request (HTTP 413). Better still, limit the body size where it is received, before it is read into memory.

[All error codes](README.md)
"#),
    (4308, r#"# GIONG-E4308: text follows the JSON value

Raised by giong-json, when parsing text with `giong_json::parse` or `giong_json::parse_bytes`. In code: `giong_json::ErrorKind::TrailingData`.

## What happened

The text holds a complete JSON value, and then something other than white space: a second value (`{"a":1}{"b":2}`), a stray character, or a NUL byte padding a buffer. A document is exactly one value; accepting what follows would hide a second message inside the first.

## How to fix it

- Send exactly one value. For several, put them in an array, or send one per line (JSON Lines) and parse each line on its own.
- When parsing from a buffer, pass only the bytes that were received, not the whole buffer.
- If a peer sent it, refuse the request (HTTP 400).

[All error codes](README.md)
"#),
    (4309, r#"# GIONG-E4309: the JSON does not fit the Rust type

Raised by giong-json with the `serde` feature, when reading text into a type with `giong_json::serde::from_str`, `from_slice` or `from_slice_with`. In code: `giong_json::ErrorKind::Mismatch`.

## What happened

The text is valid JSON, but not what the type it is read into declares. The detail names what was found and what was expected, as serde words it:

- a value of another type: `"7"` where a `u32` belongs (`invalid type: string "7", expected u32`), `null` for a field that is not an `Option`;
- a number out of the type's range: `-1` or `4294967296` for a `u32`, a fraction for an integer, a number too large for an `f64` (`1e400`);
- a missing field, or an unknown one on a struct with `#[serde(deny_unknown_fields)]`;
- an unknown enum variant, or an enum variant written as an object with more than one key;
- an array with more or fewer items than a tuple takes;
- a struct written as an array: giong-json reads a struct from an object only.

The line, column and byte are where the value that does not fit starts: the value itself, the key for a map key that is not the number the map's key type asks for, or the opening brace of an object that lacks a field.

## How to fix it

- If a peer sent it, refuse the request: HTTP 422 (the body is JSON, but not the JSON the endpoint takes), with the detail.
- If the type is too narrow, change it: an `Option<T>` for a field that may be missing or `null`, `#[serde(default)]`, a wider integer, `f64` for numbers with fractions, a `String`, or `giong_json::Value` for any JSON.

[All error codes](README.md)
"#),
    (4310, r#"# GIONG-E4310: the value cannot be written as JSON

Raised by giong-json with the `serde` feature, when writing a value with `giong_json::serde::to_string`, `to_string_pretty`, `to_vec`, `to_vec_pretty` or `write_to`. In code: `giong_json::ErrorKind::Unwritable`.

## What happened

The Rust value has no JSON form:

- a float that is NaN or infinite: JSON has no number for it. serde_json writes `null` in its place, which reads back as something else; giong-json refuses instead.
- a map key that is not a string, an integer, a `bool` or a `char` (a struct, a vector, a float, `None`): JSON keys are strings, and integer, `bool` and `char` keys are written as strings of their text.
- an error raised by the value's own `Serialize` implementation, whose message is the detail.

The error has no line, column or byte: it comes from a value, not from text.

## How to fix it

- For a float that may be NaN or infinite, write it as an `Option<f64>` (`None` is `null`), or as a string with `#[serde(serialize_with = ...)]`.
- For a map with structured keys, write it as an array of pairs (`Vec<(K, V)>`), or make the key a string.

[All error codes](README.md)
"#),
    (4400, r#"# GIONG-E4400: the gateway's configuration is not valid

Raised by giong-gateway, when the gateway is built (`Builder::build`, `Gateway::from_config`) or starts to serve (`Gateway::serve`). In code: `giong_gateway::ErrorKind::Config`.

## What happened

The configuration has something the gateway cannot serve. The detail names it: no model at all, a model without a backend, a name or alias used by two models, an empty name, a backend URL that is not `http://` or `https://` with a host (or that has a user name, a query or a fragment), a backend with 0 slots, or, in a configuration file, a field the gateway does not know or a value of the wrong type. A file that cannot be read or is not JSON, and an address `serve` cannot listen on, are reported with this code too.

Unknown fields are refused on purpose: a misspelt `max_wait_ms` would otherwise be ignored, and the gateway would run with a default nobody chose.

## How to fix it

- Correct the field the detail names; the configuration file's fields are listed under `Gateway::from_config`.
- For an address in use, stop the other process or pick another port.

[All error codes](README.md)
"#),
    (4401, r#"# GIONG-E4401: the gateway serves no model by this name

Raised by giong-gateway, when a request arrives. In code: `giong_gateway::ErrorKind::UnknownModel`.

## What happened

The request's `model` is neither the name nor an alias of any model the gateway serves. The client gets `404` (OpenAI's `invalid_request_error`, Anthropic's `not_found_error`); the message lists the names the gateway does serve.

Agents often send a cloud model's name by default (`claude-sonnet-4-5`, `gpt-4o-mini`).

## How to fix it

- Use a name from `GET /v1/models`.
- Or give the model an alias for the name the agent sends: `Model::alias`, or `"aliases"` in the configuration file.

[All error codes](README.md)
"#),
    (4402, r#"# GIONG-E4402: every engine of the model is failing

Raised by giong-gateway, when a request arrives. In code: `giong_gateway::ErrorKind::NoHealthyEngine`.

## What happened

Every engine of the model failed its last request and is set aside for now, so the request is refused at once instead of being sent to an engine that is likely to fail it too. The client gets `503` with `Retry-After: 1`. The message names each engine, its failures since it last answered, and when the gateway tries it again.

An engine fails a request when the gateway cannot connect to it, when it answers `502`, `503` or `504`, or when it breaks a streamed answer off. A request it fails before any byte reached the client is sent to another engine of the model, if one has a slot free. A failing engine is set aside for 1 second, then 2, 4 and so on up to 30; after that time one request at a time tries it, and the first answer it gives brings it back. Meanwhile the gateway asks the engine's health URL once a second, and lets it back sooner when it answers.

An engine that is loading its model (a `503` that says "loading", as llama.cpp's `Loading model` does, or one with `Retry-After`) is not failing: requests wait in the queue for it, and end with `GIONG-E4404` if it is not ready within `max_wait`, not with this error.

From the endpoint picker (`giong-gateway epp`) the code means that the pool has no pod to send the request to: none of the pods its selector matches is ready, or none of the ready ones is among the endpoints the proxy allows the request. The proxy answers the client `503` with `Retry-After: 1`.

## How to fix it

- Check that the engines run and listen on the URLs the message names; their logs say why they stopped.
- An engine that crashed while loading its model counts as failing from then on: its log says why.
- Give the model another engine (`Model::backend`), so that one failing engine leaves the others to answer.
- For the endpoint picker: look at the pool's pods (`kubectl get pods -l <the pool's selector>`); a pod counts once its `Ready` condition is true and it has an address.

[All error codes](README.md)
"#),
    (4403, r#"# GIONG-E4403: every engine is busy and the queue is full

Raised by giong-gateway, when a request arrives. In code: `giong_gateway::ErrorKind::QueueFull`.

## What happened

Every slot of the model's engines is taken, and `max_waiting` requests already wait for one, so the request is refused at once instead of waiting. The client gets `503` (Anthropic: `529 overloaded_error`) with `Retry-After: 1`; OpenAI and Anthropic SDKs retry such answers themselves.

With a fair queue (`"queue_order": "fair_by_key"`), a request that already waits can get this answer too: when the queue is full and another API key arrives with fewer requests waiting, the newest waiting request of the key with the most gives way to it. A key that fills the queue is then the one refused, not the keys beside it.

An engine works on as many requests at once as it has slots (`Backend::slots`: llama.cpp's `--parallel`, `OLLAMA_NUM_PARALLEL`); the gateway never sends it more, and holds the rest in one queue per model.

## How to fix it

- Retry after a short wait (the SDKs do).
- For more room: more slots per engine (if its memory allows), more engines (`Model::backend`), or a longer queue (`Builder::queue`, `queue.max_waiting`).

[All error codes](README.md)
"#),
    (4404, r#"# GIONG-E4404: the request waited too long for an engine

Raised by giong-gateway, while a request waits for a slot. In code: `giong_gateway::ErrorKind::QueueTimeout`.

## What happened

The request waited in the model's queue for `max_wait` (30 seconds by default) and no slot came free. The client gets `503` (Anthropic: `529 overloaded_error`) with `Retry-After: 1`.

The engines may all be busy, or still loading their model: a request that an engine answered with a `503` that says it is loading waits in the queue again, within the same `max_wait`, for that engine or another.

From the endpoint picker (`giong-gateway epp`) the code means that every pod the request may go to stayed at `--pod-limit` requests for `--max-wait`. The proxy answers the client `429` with `Retry-After: 1`.

## How to fix it

- Retry later.
- An engine loading a large model can take longer than `max_wait`: raise `max_wait`, or wait for the engine (its health URL, or `loading` in giong-mcp's `sources`) before sending requests.
- For shorter waits, add slots or engines; to wait longer, raise `max_wait` (`Builder::queue`, `queue.max_wait_ms`).
- For the endpoint picker: add pods to the pool, or raise `--pod-limit` or `--max-wait`.

[All error codes](README.md)
"#),
    (4405, r#"# GIONG-E4405: too many requests this minute

Raised by giong-gateway, when a request arrives. In code: `giong_gateway::ErrorKind::RateLimited`.

## What happened

The model has a rate limit (`Model::rate_limit`, `rate_limit.requests_per_min` in the configuration file), and the caller has sent all the requests it allows for now. With API keys, each key has its own limit; without keys, every caller shares one. The limit is a bucket that holds a minute's worth of requests and fills evenly over the minute, so a burst of a minute's worth passes at once and the next request after that waits for the bucket to fill by one.

The client gets `429`, in OpenAI's form (`error.type` `requests`) or Anthropic's (`rate_limit_error`), with a `Retry-After` header that says how many seconds until the next request is let in. OpenAI and Anthropic SDKs wait and retry such answers themselves.

## How to fix it

- Retry after the seconds `Retry-After` gives (the SDKs do).
- Raise the model's `requests_per_min`, or give each caller its own API key (`Builder::api_key_sha256`) so that they no longer share one limit.

[All error codes](README.md)
"#),
    (4406, r#"# GIONG-E4406: too many tokens this minute

Raised by giong-gateway, when a request arrives. In code: `giong_gateway::ErrorKind::TokenRateLimited`.

## What happened

The model has a token rate limit (`Model::rate_limit`, `rate_limit.tokens_per_min` in the configuration file), and the caller has used the tokens it allows for now. With API keys, each key has its own limit; without keys, every caller shares one.

Tokens are the ones the engine works on: the prompt's, less those it read from its prompt cache, and the answer's. Before a request is let in, its prompt is taken to be a token per 4 bytes of body (at most a minute's worth), and the bucket must hold that many; the request is charged them, and when the answer ends the charge is set right from the `usage` the engine reported. A long answer can leave the bucket below zero, and the caller then waits for it to fill again. An answer without `usage` keeps the estimate: an OpenAI stream has a usage only when the request asks for it with `"stream_options": {"include_usage": true}`. Counting tokens (`/v1/messages/count_tokens`) charges none, and an answer the engine refused or never gave charges none.

The client gets `429`, in OpenAI's form (`error.type` `tokens`) or Anthropic's (`rate_limit_error`), with a `Retry-After` header that says how many seconds until this request's estimate fits.

## How to fix it

- Retry after the seconds `Retry-After` gives (the SDKs do).
- Raise the model's `tokens_per_min`, or give each caller its own API key (`Builder::api_key_sha256`).
- For OpenAI streams, send `"stream_options": {"include_usage": true}` so the charge follows what the engine did.

[All error codes](README.md)
"#),
    (4407, r#"# GIONG-E4407: no valid API key

Raised by giong-gateway, when a request arrives, or when `Gateway::serve` starts. In code: `giong_gateway::ErrorKind::Unauthorized`.

## What happened

One of two things:

- The gateway has API keys (`Builder::api_key_sha256`, `api_keys_sha256` in the configuration file), and the request carries none, or one that is not among them. Every route but `GET /health` needs a key, sent as `Authorization: Bearer KEY` (OpenAI's clients) or `x-api-key: KEY` (Anthropic's). The client gets `401` in its API's form (`authentication_error`) and a `WWW-Authenticate: Bearer` header.
- `serve` was asked to listen on an address that other machines can reach (anything but `127.0.0.1`, `::1` and the rest of loopback), and the gateway has no API keys: it would serve the models to anyone who finds the port.

The configuration holds the SHA-256 of each key, never the key: `printf %s "$KEY" | sha256sum` gives it. The gateway hashes the key a request carries and compares the digests in constant time. It never passes the client's key on to an engine; a backend's own key (`Backend::api_key`) goes to that engine instead.

## How to fix it

- Send one of the gateway's keys: `OPENAI_API_KEY` or `ANTHROPIC_API_KEY` in the agent's environment.
- To serve other machines, give the gateway keys, or listen on `127.0.0.1:PORT` (or `[::1]:PORT`) behind something that checks who calls.

[All error codes](README.md)
"#),
    (4408, r#"# GIONG-E4408: the request is not one the gateway can route

Raised by giong-gateway, when a request arrives. In code: `giong_gateway::ErrorKind::BadRequest`.

## What happened

The body of a `POST` to an API route is not a request the gateway can route. The detail says which and at which byte: the body is not UTF-8, not one JSON object, not valid JSON (read as strictly as giong-json reads it), nests deeper than 128 levels, repeats a key at the top level, has no `model`, has a `model` that is not a string, or a `stream` that is not `true`, `false` or `null`. The client gets `400` (`invalid_request_error` in both APIs).

The gateway passes the body to the engine as it is, so it judges it as a strict parser would: a body that the gateway and the engine could read differently (two `model` keys, say) is refused rather than routed by one reading and served by the other.

## How to fix it

- Send one JSON object with a `"model"` string, as the OpenAI and Anthropic APIs ask.
- If an SDK sent it, check the SDK's version and the body it logs.

[All error codes](README.md)
"#),
    (4409, r#"# GIONG-E4409: the request has something the engine's API cannot express

Raised by giong-gateway, when a request arrives. In code: `giong_gateway::ErrorKind::Untranslatable`.

## What happened

The request is in the Anthropic Messages API (`/v1/messages`), and the engine that would serve it speaks only OpenAI's Chat Completions API (`Engine::Mlx`, `Engine::OpenAiCompatible`). The gateway translates such a request, and its answer, but this one has something Chat Completions has no form for. The message names it: a server tool (`web_search_…`, `code_execution_…`), a document or redacted-thinking block, citations, an image inside a tool result, a field it does not know, or a call to `/v1/messages/count_tokens`. The gateway refuses rather than drop it, since the answer would then differ from what was asked. The client gets `400`. llama.cpp, Ollama, vLLM and SGLang speak both APIs and get either request as it is.

Or the request is in OpenAI's Responses API (`/v1/responses`) and the model's engine is Anthropic's own API (`Engine::Anthropic`), which has no such API. The gateway does not translate a Responses request; the provider is not asked.

## How to fix it

- Leave out what the message names, if the agent can do without it.
- Or send the request in the OpenAI API (`/v1/chat/completions`) for this model.
- Or serve the model with an engine that speaks both APIs, or say which engine the backend is (`Backend::engine`) if it does.
- For a Responses request: send it to a model served by OpenAI or by an engine that speaks that API, or ask in the Messages or Chat Completions API.

[All error codes](README.md)
"#),
    (4410, r#"# GIONG-E4410: the engine could not be reached or gave an unusable answer

Raised by giong-gateway, while a request is sent to an engine. In code: `giong_gateway::ErrorKind::EngineFailed`.

## What happened

The engine at the backend's URL refused the connection, closed it before its answer began, sent something that is not HTTP, or sent a whole answer larger than 64 MiB. For a translated request (an Anthropic client in front of an engine that speaks only OpenAI's API, see [E4409](E4409.md)), also when the engine's answer cannot be read: not JSON, no choices, or a tool call whose arguments are not a JSON object. The client gets `502` (Anthropic: `api_error`). An engine that answers with an error status of its own (a `400` for a bad parameter, say) is not this: its answer reaches the client as it is, or for a translated request in Anthropic's error form with the same status.

## How to fix it

- Check that the engine runs and listens on the backend's URL: `curl URL/health` for llama.cpp, `URL/api/version` for Ollama.
- Its log says why it stopped (running out of memory loading the model is common).

[All error codes](README.md)
"#),
    (4411, r#"# GIONG-E4411: the engine did not answer in time

Raised by giong-gateway, while a request is sent to an engine. In code: `giong_gateway::ErrorKind::EngineTimeout`.

## What happened

The engine began no answer within 10 minutes, or a streamed answer sent nothing for 10 minutes. The client gets `504`. Without `"stream": true`, an engine sends nothing until the whole answer is generated, so a long answer from a slow model can take that long.

## How to fix it

- Ask with `"stream": true`: the answer then begins with the first token.
- Check the engine's log for a stuck request.

[All error codes](README.md)
"#),
    (4412, r#"# GIONG-E4412: the engine could not be started, or exited

Raised by giong-gateway, when a request needs an engine the gateway starts itself (`Launch`). In code: `giong_gateway::ErrorKind::EngineLaunchFailed`.

## What happened

The gateway starts an engine with a `launch` when a request for its model comes and it is not running. Here the command could not be run (other than because it was not found, which is `GIONG-E4414`), or the engine exited while it started, or exited while it ran and is waiting out its pause before the next start. No other engine of the model could answer, so the client gets `503`. The engine's own output, which the gateway passes to its own stdout and stderr, says why it stopped: a wrong argument, a model file that is not there, a port in use, too little memory.

The gateway also refuses to start an engine when another program already listens on the engine's loopback port: that program would answer the health URL and receive the prompts. The detail then says "another program listens on its port".

After a failed start or an exit, the gateway starts the engine again on the next request after a pause of 1 second, doubling up to 30; until then requests for the model get this error at once.

## How to fix it

- Read the engine's output above the error and fix its arguments (`launch.args`) or environment (`launch.env`).
- Run the command by hand, with the port the URL shows, to see it fail.
- When another program holds the port, stop it, or give the backend another port (`{port}` lets the gateway pick one below the ephemeral range).

[All error codes](README.md)
"#),
    (4413, r#"# GIONG-E4413: the engine started did not become ready in time

Raised by giong-gateway, when a request waits for an engine the gateway started (`Launch`). In code: `giong_gateway::ErrorKind::EngineNotReady`.

## What happened

The gateway started the engine and asked its health URL (`/health` for llama.cpp, vLLM and SGLang, `/api/version` for Ollama, `/v1/models` for the others) until it answered, for at most its start timeout (5 minutes by default). It did not answer in that time, so the gateway stopped it (`SIGTERM`, then `SIGKILL` after 10 seconds; on macOS and Windows it is killed at once) and the requests waiting for it get `503`. It is started again by a request after a pause.

## How to fix it

- A large model can take longer to load: raise the start timeout (`Launch::start_timeout`, `launch.start_timeout_s`).
- Check that the backend's `engine` is right, so that the gateway asks the URL the engine answers on, and that the engine listens on the port in the backend's URL (pass `{port}` in its arguments).
- Read the engine's output for what it was doing.

[All error codes](README.md)
"#),
    (4414, r#"# GIONG-E4414: the engine's command was not found

Raised by giong-gateway, when a request needs an engine the gateway starts itself (`Launch`), and by `giong serve` (`giong-gateway serve`) before it starts, when no engine for the model is on `PATH`. In code: `giong_gateway::ErrorKind::EngineNotFound`.

## What happened

The command of the backend's `launch` is not a file the gateway can run: not in `PATH`, or the path given does not exist. The client gets `503`. The gateway tries again on a request after a pause of 1 second, doubling up to 30.

`giong serve` looks for the engine before it serves: `llama-server` for a `.gguf` file; for a Hugging Face id `mlx_lm.server` (macOS), then `llama-server`, then `vllm`; `ollama` for an Ollama name, unless an Ollama server already answers on 127.0.0.1:11434. It names the command it looked for and how to install it.

## How to fix it

- Install the engine (`llama-server` comes with llama.cpp, `brew install llama.cpp` on macOS; `ollama` with Ollama; `mlx_lm.server` with `pip install mlx-lm`; `vllm` with `pip install vllm`).
- With `giong serve`, name an engine that is installed: `--engine ollama`, for example.
- Give the full path of the command (`Launch::command`, `launch.command`), since the gateway's `PATH` may not be your shell's.

[All error codes](README.md)
"#),
    (4415, r#"# GIONG-E4415: the engine's streamed answer broke off

Raised by giong-gateway, while a streamed answer is copied to the client. In code: `giong_gateway::ErrorKind::StreamBroken`.

## What happened

The engine's streamed answer stopped in the middle: the connection closed or broke before the end of the stream. The client's answer has already begun, so it cannot get an error status: the gateway ends the client's body as broken (without the end of the chunked body), which SDKs report as an incomplete stream. `Gateway::status` counts these per model (`broken_streams`).

## How to fix it

- Check the engine's log: it may have run out of memory or crashed.
- Retry the request.

[All error codes](README.md)
"#),
    (4416, r#"# GIONG-E4416: signed receipts cannot start

Raised by giong-gateway, when the gateway is built with receipts (`Builder::receipts`, or `"receipts"` in the configuration file). In code: `giong_gateway::ErrorKind::ReceiptsUnavailable`.

## What happened

The gateway signs a receipt for every answer with an ML-DSA-65 private key, and appends every signed batch to `receipts.jsonl` in a log folder, where it also writes its public key (`public-key.pem`). It could not start them: the key file could not be read, held no PKCS#8 private key in PEM form, or held a key of another algorithm or another ML-DSA parameter set (ML-DSA-44 or ML-DSA-87); or the log folder could not be made or written to; or the folder's `numbers.json`, where the gateway keeps the next receipt and batch numbers so that none is given twice, could not be read or does not hold them. The message names which.

## How to fix it

- Make an ML-DSA-65 key with OpenSSL 3.5 or newer: `openssl genpkey -algorithm ML-DSA-65 -out receipt-key.pem`, and give its path as the key.
- Give a log folder the gateway's user can write to; the gateway makes it when it is not there.
- Keep `numbers.json` with `receipts.jsonl`. If it is lost, start with an empty log folder (move the old log away): numbers then begin at 1 again.

[All error codes](README.md)
"#),
    (4417, r#"# GIONG-E4417: the gateway has no such receipt

Raised by giong-gateway, on `GET /v1/receipts/{n}`. In code: `giong_gateway::ErrorKind::NoReceipt`. Status `404`.

## What happened

The gateway gives every answer a receipt number in its `giong-receipt` header, and signs the receipts of answers that ended once a second. Receipt `n` is not one it can give:

- its answer ended less than a second ago, so its batch is not signed yet: the answer carries `retry-after: 1`;
- its answer has not ended (its last bytes may still be on their way), or broke off before the gateway saw its end: also with `retry-after: 1`, though an answer that broke off never gets a receipt;
- it is older than the 100,000 receipts the gateway keeps in memory, or its answer was given before the gateway last started (numbers go on after a restart, receipts in memory do not): its signed batch, with every leaf, root and signature, is a line of `receipts.jsonl` in the log folder;
- no answer was given that number, or `n` is not a number.

## How to fix it

- Ask again after the second `retry-after` gives.
- Find an older receipt in `receipts.jsonl` by its `id`.

[All error codes](README.md)
"#),
    (4418, r#"# GIONG-E4418: the gateway's process could not be sealed

Raised by giong-gateway, when the gateway is built or starts to serve. In code: `giong_gateway::ErrorKind::SealFailed`.

## What happened

The gateway was configured to seal its process (`Builder::seal(true)`, `"seal": true` in the file) and could not. One of:

- its runtime has no sandbox: sealing applies the sandbox's last layers, so the runtime must be built with `giong::Builder::sandbox`;
- the kernel refused giong's seccomp filter (a container that forbids installing one, an architecture other than x86-64 and arm64), or giong's self-proof found an operation the seal should refuse and did not;
- the launch helper, the process that starts the gateway's engines once it is sealed, could not be started (the process may not run `/proc/self/exe`), or did not serve: a program that gets rights from its file (`setcap`, a set-user-ID or set-group-ID bit) serves as no helper, since it would run commands for whoever starts it with rights they do not have. It says so on standard error.

The gateway does not serve unsealed when it was told to seal.

## How to fix it

- Build the runtime with a sandbox: `giong::Builder::new().sandbox(Sandbox::best_effort())` (the default `FileAccess::None` and `Network::Connect` are what the gateway needs), or run the `giong-gateway` command, which does.
- On a kernel or in a container without seccomp filters, leave `seal` off.
- Give a gateway that starts its engines its rights from the service manager, not from its file: systemd's `AmbientCapabilities=` or a socket passed in instead of `setcap`. Or start the engines outside the gateway.
- The detail names the layer and what the kernel said; `giong::sandbox::report()` lists every layer.

[All error codes](README.md)
"#),
    (4419, r#"# GIONG-E4419: the provider refused the backend's API key

Raised by giong-gateway, for a request. In code: `giong_gateway::ErrorKind::UpstreamKeyRefused`.

## What happened

The request's model is served by a provider's own API (a backend with `Engine::OpenAi` or `Engine::Anthropic`, `"engine": "openai"` or `"anthropic"` in the file), and the provider answered `401` to the key the gateway sent for that backend, or the backend has no key at all. The client gets `502`: the key that was refused is the gateway's, not the client's, so the provider's own `401` would point the client at the wrong key, and its message can quote a part of the key. The detail names the backend's URL.

The engine is then set aside as a failing one is: requests go to the model's other backends, and when it has none that work they are refused with this code (and a `retry-after`) without the provider being asked each time. While it is set aside the gateway asks the provider's model list once a second with the backend's key, and lets the engine back in as soon as that answers.

An engine someone runs (llama.cpp, vLLM, any other `engine`) is different: its `401` goes to the client as it is.

## How to fix it

- Check the key: not revoked or expired, of the organization, project or workspace the model is in, and of this provider (an OpenAI key for `openai`, an Anthropic key for `anthropic`).
- With `api_key_file` (`Backend::api_key_file`), write the new key into the same file: the gateway keeps the file open and reads it again after a refusal, so no restart is needed. A new file moved over the old one is another file, which the gateway does not see: restart it then.
- With `api_key` in the configuration, correct it and restart the gateway.
- A backend with `Engine::Anthropic` gets its key as `x-api-key` on the Messages API and as `Authorization: Bearer` on the OpenAI compatibility endpoint; one with `Engine::OpenAi` as `Authorization: Bearer`. A service that wants its key elsewhere is not one of these two engines.

[All error codes](README.md)
"#),
    (4420, r#"# GIONG-E4420: the endpoint picker cannot read its inference pool

Raised by giong-gateway's endpoint picker (`giong-gateway epp`), on stderr and for a request. In code: `giong_gateway::ErrorKind::PoolUnreadable`.

## What happened

The picker serves one `InferencePool` (`inference.networking.k8s.io/v1`) of its own namespace: it reads the pool's `spec.selector.matchLabels` and `spec.targetPorts`, then follows the pods with those labels. One of these went wrong, and the detail says which:

- the Kubernetes API answered `404`: there is no pool by the name given with `--pool-name` in the namespace (`--pool-namespace`, or the picker's own), or the cluster does not have the `InferencePool` resource at version `v1`;
- the API answered `403`: the picker's service account may not read the pool, or may not list and watch pods;
- the pool has no `matchLabels`, an empty one (which would select every pod of the namespace), or no target port;
- the pods were not read yet: the picker has just started.

While the pool cannot be read the picker has no pods: its readiness (the gRPC health service `readiness`) is not serving, and a request the proxy still sends it is answered `503` with this code and a `retry-after`. The picker reads the pool again by itself, after a wait that grows from 1 to 30 seconds, and says on stderr when it reads again.

A pool that reads and has no ready pod is not this code: its requests get `503` with [GIONG-E4402](E4402.md).

## How to fix it

- Check the name and the namespace: `kubectl get inferencepools -n <namespace>`. The picker and its pool are in one namespace.
- Give the picker's service account a `Role` in that namespace with `get` and `watch` on `inferencepools` (API group `inference.networking.k8s.io`) and `list` and `watch` on `pods`, and a `RoleBinding` to it. Without `watch` on `inferencepools` the picker still works, says so once on stderr, and sees a change of the pool up to 50 seconds late. `kubectl auth can-i list pods --as=system:serviceaccount:<namespace>:<account> -n <namespace>` says whether it holds.
- Give the pool the labels of its model servers' pods under `spec.selector.matchLabels` and at least one port under `spec.targetPorts`.
- Right after a start, wait: the first read takes as long as one list of the pods. The proxy should send requests only once `readiness` is serving.

[All error codes](README.md)
"#),
    (4421, r#"# GIONG-E4421: the endpoint picker cannot use the Kubernetes API

Raised by giong-gateway's endpoint picker (`giong-gateway epp`), at its start and on stderr while it runs. In code: `giong_gateway::ErrorKind::KubernetesApiFailed`.

## What happened

The picker reads its pool and the pool's pods from the Kubernetes API, as a pod does: the API server of `KUBERNETES_SERVICE_HOST` and `KUBERNETES_SERVICE_PORT`, over HTTPS checked against the cluster's certificate authority, with the service account's token (both under `/var/run/secrets/kubernetes.io/serviceaccount`). The detail says what failed:

- at the start, the two variables are not set or the service account is not mounted: the picker is not running in a pod, or the pod has `automountServiceAccountToken: false`. The picker does not start (exit status 2);
- the API server could not be reached, did not answer within 60 seconds, or its certificate is not one of the cluster's authority;
- the API answered `401` (the token is not accepted), `429` or a `5xx`;
- an answer is not what the API gives: not JSON, a list without a `resourceVersion`, a line of the pods' watch longer than 4 MiB.

While it runs, the picker keeps the pods it read last and goes on picking among them; it tries again after a wait that grows from 1 to 30 seconds, prints the failure once, and says on stderr when it reads again. Pods that changed in between are not seen until then: a request picked for a pod that is gone fails at the proxy, which may try the next endpoint of the picker's list.

`403` and `404` are not this code: the API works, and the pool is what cannot be read ([GIONG-E4420](E4420.md)).

## How to fix it

- In a cluster, run the picker in a pod whose service account token is mounted, and let the pod reach the API server (a `NetworkPolicy` that allows egress to it).
- Outside a cluster, to try the picker: run `kubectl proxy` and start the picker with `--kube-api http://127.0.0.1:8001` and `--pool-namespace <namespace>`. The picker then sends no token; `kubectl proxy` adds yours.
- For `401`, check that the token file is the projected one the kubelet renews (the picker reads it again for every request) and that the service account still exists.
- For `429` and `5xx`, look at the API server: the picker's load on it is one read of the pool, one watch of the pool and one watch of the pool's pods every 50 seconds.

[All error codes](README.md)
"#),
    (4422, r#"# GIONG-E4422: the proxy sent the endpoint picker an invalid message

Raised by giong-gateway's endpoint picker (`giong-gateway epp`), as the status of an external processing stream. In code: `giong_gateway::ErrorKind::InvalidProxyMessage`.

## What happened

A proxy (Envoy, or a gateway built on it) opens one external processing stream to the picker for each request and sends what it sees of the request and its response. The Endpoint Picker Protocol fixes the order: the request's headers first, then its body in pieces. A message did not fit, and the detail says how:

- it is not a valid `ProcessingRequest`, or it is none of headers, body or trailers;
- the request's headers came twice on one stream;
- a piece of the request's body, or its trailers, came before its headers: the proxy's filter does not send request headers to the picker.

The picker ends the stream with the gRPC status `INVALID_ARGUMENT` and this code in its message. What the client then gets is the proxy's choice: with the pool's `endpointPickerRef.failureMode` at `FailClose` (the default) the request fails, with `FailOpen` the proxy picks a pod itself.

## How to fix it

- Let the gateway implementation configure the filter from the `InferencePool` (its `endpointPickerRef` names the picker's `Service` and port); do not write the external processing filter by hand unless you must.
- A filter written by hand follows the protocol: `request_header_mode: SEND`, `request_body_mode` and `response_body_mode` `FULL_DUPLEX_STREAMED`, `request_trailer_mode` and `response_trailer_mode` `SEND`, and the proxy's routing reads the endpoint from the `x-gateway-destination-endpoint` header or the `envoy.lb` metadata.
- A proxy and a picker of different versions of the protocol: the picker speaks version 1.0.0 of the Gateway API Inference Extension's Endpoint Picker Protocol.

[All error codes](README.md)
"#),
    (4423, r#"# GIONG-E4423: the folder of a run of jobs cannot be used

Raised by giong-gateway's `Jobs` (cargo feature `jobs`), by `Jobs::open`, `add` or `run`. In code: `giong_gateway::ErrorKind::JobLogUnavailable`.

## What happened

A run of jobs is kept in a folder: `jobs.jsonl` has every job and answer, and `lock` is held while a `Jobs` has the folder open. The detail says which of these it was:

- The folder or a file in it cannot be made, read or written: no permission, no such disk, or no room left.
- The folder is open already, in this process or another. Two at once would send the same jobs twice and pay for them twice.
- `jobs.jsonl` is not a log this version of giong-gateway reads: another program's file, one written by a newer version, or one changed by hand. It is left as it is.
- An earlier write failed. What the file holds after that is not known, so this `Jobs` writes nothing more.

A last line cut short by a crash is not an error: it is dropped when the folder is opened, and what it would have said is done again.

## How to fix it

- Give each run a folder of its own that the user running it can write, and keep one `Jobs` open on it at a time.
- After a full disk, make room and open the folder again: every job and answer recorded before is kept, and only what is left is sent.
- When the detail names a damaged line, put back a copy of the file, or begin a new run in another folder.

[All error codes](README.md)
"#),
    (4424, r#"# GIONG-E4424: a job with this ID is in the run with other content

Raised by giong-gateway's `Jobs::add` (cargo feature `jobs`). In code: `giong_gateway::ErrorKind::JobChanged`.

## What happened

The run already has a job with this ID, and its model, API or body is not the one given now. An ID names one piece of work for the whole run, so that a program started again can add all its jobs again and only what is left is sent. Were the new content taken, an answer to the old one could stand for it.

The same model, API and body under the same ID is not an error, and neither is another `max_attempts`, `finish_within` or `provider_may_store`.

## How to fix it

- Give changed work an ID of its own, such as `record-042-v2`.
- When the prompt changed for every job, begin a new run in another folder.
- When nothing was meant to change, look for what differs in the body from one start to the next: a date or a random number in the prompt, or JSON fields written in another order.

[All error codes](README.md)
"#),
    (4425, r#"# GIONG-E4425: the provider refused a whole batch of jobs

Raised by giong-gateway's `Jobs::run` (cargo feature `jobs`), for a backend with `batch`. In code: `giong_gateway::ErrorKind::BatchRefused`.

## What happened

The run sent a batch of jobs to the provider's batch API, and the provider answered that it will not take it. The detail has what the provider said, with the status when it said so at once. OpenAI also looks at a batch's file after it took it, and can fail the whole batch then. It is not about one job: a request the provider calls wrong comes back with the results. Usual causes:

- The account has no credit left, or reached its spend limit.
- The key's organization or workspace may not use the batch API.
- The URL is a proxy or another service that has no batch API (`404`).
- OpenAI does not know the model, or has no batches for it.

No job was worked on, and no attempt was used up: all are still waiting. A rate limit (`429`) or an overloaded provider (`529`) is not this error: the run waits for those.

## How to fix it

- Do what the provider's message asks for, and call `run` again: only what is left is sent.
- To go on without batches, leave out the backend's `batch`: the jobs then go one by one, at the full price.

[All error codes](README.md)
"#),
    (4500, r#"# GIONG-E4500: invalid MCP server declaration

Panicked by giong-mcp-server, while a server is put together (`Mcp::tool`, `Mcp::prompt`, `Mcp::resource`, `Mcp::template`, `Tool::new` and the like, `Mcp::allow_host`, `Mcp::allow_origin`). In code: `giong::error::Code::McpServerInvalid`.

## What happened

The program declares something that no client could use: two tools or prompts of one name or two resources at one URI, a name with characters MCP does not allow, a URI without a scheme, a template whose variables are not the fields its handler reads, an argument type without named fields, a list or a struct as an argument of a prompt, which arrives as a text, a question to the user (`Call::ask`) whose answer no form can hold, a description or a header for an argument that does not exist, a header for an argument that is no string, integer or boolean, or an allowed host or origin that is not one. The message names the tool, prompt or resource and the argument, and the panic names the line.

It is a panic because it is a bug in the program, found the first time the program starts. The one about `Call::ask` comes when the handler asks: the call fails with [GIONG-E4502](E4502.md), and the log has this message.

## How to fix it

- The message ends with the fix for the case it met.
- For an argument type that is an enum with `#[serde(tag = ...)]`, or a struct with `#[serde(flatten)]`, serde does not tell the names of the fields: write the schema with `Tool::input_schema`.
- Argument names are the ones clients send, after `#[serde(rename)]`. `a.b` is the field `b` of the argument `a`.
- A test that calls the function which builds the server finds all of these before a deploy.

[All error codes](README.md)
"#),
    (4501, r#"# GIONG-E4501: the arguments do not fit

Answered by giong-mcp-server to the client, as a tool result with `isError`; for a prompt as the error -32602; for a URI that fits a template and whose parts cannot be read, inside "resource not found". The handler did not run. In code: `giong::error::Code::McpServerArguments`.

## What happened

A model called a tool, or a person used a prompt, with an argument that is missing, that it does not have, or that is of another type. The text says which one, and the name it probably meant.

Arguments are read strictly: a name that is not there is refused, not ignored, since a misspelt optional argument would otherwise change what the call does without anyone noticing.

## How to fix it

- The model usually calls again, rightly, by itself.
- If models get the same argument wrong often, say more about it with `Tool::arg`, or accept the name they use with `#[serde(alias = "...")]`.
- A prompt's arguments are texts: `"12"` is read as a number and `"true"` as a boolean where the handler's type has one.
- If a client sends arguments of an older version of the tool, keep them in the argument type as `Option`s.

[All error codes](README.md)
"#),
    (4502, r#"# GIONG-E4502: the call failed

Answered by giong-mcp-server to the client, as a tool result with `isError`, and as the error -32603 for a prompt or a resource. In code: `giong::error::Code::McpServerFailed`.

## What happened

The handler returned an error that was not made for the model (any error that reached it through `?`), or panicked. The client reads only this code, because such an error may name hosts, files or queries.

The server writes the cause on its standard error, as one JSON line:

```json
{"level":"error","code":"GIONG-E4502","tool":"forecast","error":"connection refused"}
```

`tool` is `prompt` or `resource` when it was one of those.

## How to fix it

- Look for the line with this code in the server's log: `error` has the whole chain of causes, or what the panic said.
- When the model could do something about it (another argument, a later try), return `Error::new(code, detail)` for that case: the model reads both. For what does not exist there is `Error::not_found`.

[All error codes](README.md)
"#),
    (4503, r#"# GIONG-E4503: the tool's answer is not what it declares

Answered by giong-mcp-server to the client, as a tool result with `isError`. In code: `giong::error::Code::McpServerOutput`.

## What happened

The tool declares with `Tool::returns::<T>()` that it answers with a `T`, and the handler returned something else: an `Output` that was not made with `Output::json`, or JSON that cannot be read as a `T`. With `Tool::output_schema` alone, any `Output::json` of an object will do. Clients rely on the declared schema, so the answer was not sent. The server's log says what does not fit.

## How to fix it

- Answer with `Output::json(&value)` where `value` is a `T`.
- If `T` is written in one way and read in another (`#[serde(skip_serializing)]`, `rename(serialize = ...)`), make both the same, or declare a type that matches what is written.
- If the answer has no fixed form, leave out `Tool::returns` and `Tool::output_schema`.

[All error codes](README.md)
"#),
    (4504, r#"# GIONG-E4504: the MCP answer is too large

Answered by giong-mcp-server to the client, as a JSON-RPC error. In code: `giong::error::Code::McpServerAnswerTooLarge`.

## What happened

The answer to a request was larger than 4 MiB, as JSON. It was not sent: a client would have to hold all of it, and a model cannot read that much.

## How to fix it

- Give the tool arguments that ask for less: a limit, a page, a filter.
- For a large picture or file, answer with a link to it instead of its bytes.

[All error codes](README.md)
"#),
    (4505, r#"# GIONG-E4505: the state of the call cannot be used

Answered by giong-mcp-server to the client, as the JSON-RPC error -32602. The handler did not run. In code: `giong::error::Code::McpServerState`.

## What happened

A handler asked the user something (`Call::ask`). MCP keeps no session for that: the client holds what the call has so far in `requestState`, signed by the server, and sends it back with the answer. This one was refused, and the message says why:

- **not signed by this server**: another process signed it, or a server of another name in this one, or somebody changed it. Without `Mcp::state_key` each process has a key of its own, so a call that began before a restart, or that a load balancer sent to another machine, comes back with a signature this process does not know.
- **belongs to another call**: the tool, the arguments or the caller are not those of the call that asked.
- **too old**: the answer came more than ten minutes after the question.

## How to fix it

- With several processes or machines, or when answers should outlive a deploy, give all of them the same key: `Mcp::state_key` with 32 random bytes from the service's secrets (`openssl rand -hex 32` makes them, as hex).
- When it belongs to another call, let the client send the arguments again as they were. A service that hands over a `Caller` must give one person the same id each time.
- The client can always start over: the call without `requestState` asks again.

[All error codes](README.md)
"#),
    (5000, r#"# GIONG-E5000: the command line is not valid

Raised by the `giong` command (giong-cli): a `giong` command, when it reads its command line. In JSON output: `"code": "GIONG-E5000"`.

## What happened

The command line names a command `giong` does not have, a flag the command does not take, a flag without its value, a value given twice, or more words than the command takes. Nothing was done.

## How to fix it

- `giong --help` lists the commands; `giong <command> --help` lists the flags of one.
- Flags are written in full with two dashes (`--json`, `--template web` or `--template=web`).
- Words meant for another program (cargo, the service) go after a lone `--`: `giong dev -- --port 8080`.

[All error codes](README.md)
"#),
    (5001, r#"# GIONG-E5001: no Cargo project here

Raised by the `giong` command (giong-cli): commands that work on a project (`dev`, `check`, `doctor`, `clean`, `add`). In JSON output: `"code": "GIONG-E5001"`.

## What happened

There is no `Cargo.toml` in the current directory or any directory above it, so there is no project to work on.

`giong dev` and its words also give it when cargo takes the directory for a part of a project whose `.giong` folder is another user's, as in `/tmp` when somebody left a `Cargo.toml` there. The files in `.giong` name the processes and the containers that `giong dev stop` stops, so giong takes them only from you, from root, or from the owner of the directory the command is said in. In the project's root itself it takes them from any user, unless everyone may write there: who may write in the root may change the project's build script too. This holds on Linux and macOS; on Windows giong does not look at the owner.

## How to fix it

- Change to the project's directory and run the command again.
- Start a project with `giong new <name>`.
- When the message names another user's `.giong` and you share the project with that user: run the command in the project's root. If it fails there too, everyone may write in that directory: end that with `chmod o-w`, and share the project through a group.
- When the message names another user's `.giong` and the project is not that user's: move it out of the directory the message names, or, when it is in a directory below that one, give its `Cargo.toml` a `[workspace]` table of its own.

[All error codes](README.md)
"#),
    (5002, r#"# GIONG-E5002: cargo could not be run

Raised by the `giong` command (giong-cli): commands that run cargo. In JSON output: `"code": "GIONG-E5002"`.

## What happened

cargo could not be started, or it failed before it could build: Cargo.toml has an error, or the toolchain is missing.

## How to fix it

- Install Rust with rustup (https://rustup.rs) and open a new terminal, so that `cargo` is on the `PATH`.
- Run the cargo command the message names by hand: its own error says what is wrong in `Cargo.toml`.

[All error codes](README.md)
"#),
    (5003, r#"# GIONG-E5003: the Rust compiler is too old

Raised by the `giong` command (giong-cli): `giong doctor` and `giong upgrade`. In JSON output: `"code": "GIONG-E5003"`.

## What happened

The Rust compiler on the `PATH` is older than the minimum the giong crates need (Rust 1.80; giong-quic and HTTP/3 need 1.85).

## How to fix it

- `rustup update stable`, then check with `rustc --version`.
- If the project pins an older toolchain in `rust-toolchain.toml`, raise it.
- From `giong upgrade`: the release it was moving to needs a newer Rust than this one. Nothing was changed; update Rust and run `giong upgrade` again, or stay on the release you have.

[All error codes](README.md)
"#),
    (5004, r#"# GIONG-E5004: a dependency needs the Tokio runtime

Raised by the `giong` command (giong-cli): `giong doctor` and `giong check`. In JSON output: `"code": "GIONG-E5004"`.

## What happened

A dependency in Cargo.toml (such as sqlx, reqwest, tonic's transport or axum) runs on the Tokio runtime. On a giong worker it panics with "there is no reactor running".

## How to fix it

- Use the giong crate for the job: giong-postgres or giong-mysql for sqlx, giong-http's client for reqwest, giong-grpc for tonic, giong-web for axum (see Choosing crates in the giong README).
- A crate that only takes a stream (h2, tokio-rustls, tokio-tungstenite) works over `giong_compat::Compat`: then this finding does not apply, and the warning can be ignored.

[All error codes](README.md)
"#),
    (5005, r#"# GIONG-E5005: no such error code

Raised by the `giong` command (giong-cli): `giong explain`. In JSON output: `"code": "GIONG-E5005"`.

## What happened

The word given to `giong explain` is not an error code, or no giong crate of this version has that code.

## How to fix it

- Copy the code from the start of the error message, such as `GIONG-E0102`.
- A code from a newer giong needs a newer command: `giong upgrade --self`.
- A code of the Rust compiler (`[E0425]` in its message) is explained by `rustc --explain E0425`; `giong explain E0425` asks rustc itself when giong has no page of that number. Without rustc on the PATH it says so: <https://doc.rust-lang.org/error_codes/> has the same texts.

[All error codes](README.md)
"#),
    (5006, r#"# GIONG-E5006: a blocking call inside a worker

Raised by the `giong` command (giong-cli): `giong check`. In JSON output: `"code": "GIONG-E5006"`.

## What happened

The code calls something that blocks the thread (`std::fs`, `std::net`, `std::thread::sleep`, a blocking `std::process::Command` wait) inside an `async` function. On a giong worker every other task on that core waits until it returns.

## How to fix it

- Use the giong equivalent: `giong::fs`, `giong::net`, `giong::time::sleep`.
- Run a blocking library with `giong::spawn_blocking(f).await` and heavy computation with `giong::spawn_compute(f).await`: both run it on another thread and give its result back.
- The check reads the source, not the types: if the call is not on a worker (in `main` before the runtime starts, inside `spawn_blocking`), the finding does not apply.

[All error codes](README.md)
"#),
    (5007, r#"# GIONG-E5007: binding a host name

Raised by the `giong` command (giong-cli): `giong check`, and `giong dev` for `--listen` and `LISTEN`. In JSON output: `"code": "GIONG-E5007"`.

## What happened

A listener binds a host name such as `"localhost:8080"`. giong binds IP addresses only: a name would need a DNS lookup that could block or return several addresses.

## How to fix it

- Bind an IP address: `"127.0.0.1:8080"` for this machine only, `"0.0.0.0:8080"` for every interface.
- `giong fix` makes the change for `localhost` in the code. In `.env`, write the address: `LISTEN=127.0.0.1:8080`.

[All error codes](README.md)
"#),
    (5008, r#"# GIONG-E5008: a RefCell borrow held across an await

Raised by the `giong` command (giong-cli): `giong check`. In JSON output: `"code": "GIONG-E5008"`.

## What happened

A `RefCell` borrow (`borrow()` or `borrow_mut()`) is kept in a variable while the function awaits. Another task on the same worker that borrows the same cell then panics with "already borrowed".

## How to fix it

- Take what you need out of the borrow, drop it (end its block, or `drop(guard)`), then await.
- The check reads the source: a borrow dropped before the `.await` by other means may still be reported.

[All error codes](README.md)
"#),
    (5009, r#"# GIONG-E5009: the code does not compile

Raised by the `giong` command (giong-cli): `giong check`, `giong dev` and `giong upgrade`. In JSON output: `"code": "GIONG-E5009"`.

## What happened

The compiler reported an error. `giong dev` stops the build that was running, so that no request is answered by code older than the files, and builds again on the next save; `giong dev status` and `giong dev wait` hold the first errors in `failure`: the compiler's own text in `detail`, cut to 3 errors and 4 KB, and where each of them is in `errors` (`code`, `title`, `file`, `line`, `column`); `giong check` shows all of them, and `cargo build` those of the linker, which `giong check` does not run.

## How to fix it

- Read the compiler's message in the finding (file, line, and its own explanation), fix the code, save.
- `rustc --explain E0XXX` explains the compiler's own codes.

[All error codes](README.md)
"#),
    (5010, r#"# GIONG-E5010: clippy has a finding

Raised by the `giong` command (giong-cli): `giong check`. In JSON output: `"code": "GIONG-E5010"`.

## What happened

clippy, Rust's linter, reported a warning. The finding carries clippy's lint name and message.

## How to fix it

- Follow clippy's suggestion; when it is marked machine-applicable, `giong fix` applies it.
- If the lint is wrong for this code, allow it where it applies with `#[allow(clippy::name)]` and a comment saying why.

[All error codes](README.md)
"#),
    (5011, r#"# GIONG-E5011: build directories use a lot of disk

Raised by the `giong` command (giong-cli): `giong doctor` and `giong clean`. In JSON output: `"code": "GIONG-E5011"`.

## What happened

The project's build directory (`target/`) holds more than a few gigabytes. Cargo never removes old builds by itself: every toolchain update and every changed dependency leaves the previous ones behind.

## How to fix it

- `giong clean` removes the builds the current toolchain and lockfile no longer use, and says how much it freed.
- `giong clean --all` removes the whole build directory (the next build starts from nothing).
- `giong cache share ~/code` keeps one copy on disk of each dependency build that several projects have (hard links to `~/.giong/store`), and `giong cache gc` keeps the builds of all the projects under a budget. `giong dev` shares each build on its own.

[All error codes](README.md)
"#),
    (5012, r#"# GIONG-E5012: the dev profile writes full debug information

Raised by the `giong` command (giong-cli): `giong doctor`. In JSON output: `"code": "GIONG-E5012"`.

## What happened

The project's dev profile writes full debug information. Debug builds then write and link much more, which makes every rebuild slower and `target/` larger, while backtraces need only line numbers.

## How to fix it

- Add to Cargo.toml:

  ```toml
  [profile.dev]
  debug = "line-tables-only"
  ```

  Backtraces keep file and line; a debugger shows less. Projects made with `giong new` have this already.
- Keep full debug information if you step through code in a debugger often.

[All error codes](README.md)
"#),
    (5013, r#"# GIONG-E5013: the open-files limit is low

Raised by the `giong` command (giong-cli): `giong doctor`. In JSON output: `"code": "GIONG-E5013"`.

## What happened

The soft limit on open files (`ulimit -n`) is low. Every connection, file and pipe takes one; at the limit, accept fails and giong-http logs `GIONG-E1123`. On Linux giong raises the soft limit to the hard limit when the runtime starts, so this matters when the hard limit itself is low.

## How to fix it

- Raise the hard limit for the service: `LimitNOFILE=` in a systemd unit, `--ulimit nofile=` in Docker, or `/etc/security/limits.conf`.
- On macOS, `ulimit -n 10240` in the shell that runs the service.

[All error codes](README.md)
"#),
    (5014, r#"# GIONG-E5014: the port is in use

Raised by the `giong` command (giong-cli): `giong doctor` and `giong dev`. In JSON output: `"code": "GIONG-E5014"`.

## What happened

Another process listens on the port the service is configured to use, so the service cannot bind it: when `giong dev` binds it for the service, or when the service, started by `giong dev`, stops at start-up because its own bind failed. In the second case `giong dev` stopped the build that ran before it too, and starts again on the next save.

## How to fix it

- Stop the other process, or use another port. `giong dev` names the process that listens there when the system says (Linux, macOS, Windows); otherwise `ss -ltnp` on Linux, `lsof -i :PORT` on macOS or `netstat -ano` on Windows shows which one.
- When the process is `giong dev` itself, it holds the port for the service and hands the socket down: the service must bind exactly `LISTEN` with `giong::net::TcpListener` (giong 1.5 or later, which giong-web's `serve` uses), not `std::net::TcpListener` or another runtime's listener.
- When it is a `giong dev` of another project, the message names its directory. (In a git worktree made with `git worktree add`, `giong dev` takes the next free port by itself when `LISTEN` comes from `.env` or `.env.example`, and `giong doctor` says nothing of the one in use.) Serve this one on another port, with `giong dev --listen 127.0.0.1:PORT` or `LISTEN` in `.env`. If you started the other one and are done with it, run `giong dev stop` in that directory. `giong dev status --all` lists every one on this machine.
- When the port in `LISTEN` is free, it is another one that the service binds, such as one for its metrics. `giong dev` gives a git worktree another `LISTEN` only: give each worktree a value of its own for the other port too.
- When the message says "Permission denied", no process has the port: this user may not listen on it, as on one below 1024 without root. Set a `LISTEN` with a higher port in `.env`.
- On Windows, "forbidden by its access permissions" (`os error 10013`) means that another process has the port on every address, or that Windows keeps it for itself: `netsh interface ipv4 show excludedportrange protocol=tcp` lists those.

[All error codes](README.md)
"#),
    (5015, r#"# GIONG-E5015: Docker blocks io_uring

Raised by the `giong` command (giong-cli): `giong doctor`. In JSON output: `"code": "GIONG-E5015"`.

## What happened

This runs in a container whose seccomp profile blocks the io_uring system calls (Docker's default). giong works there, but on its epoll driver.

## How to fix it

- Run with a profile that allows `io_uring_setup`, `io_uring_enter` and `io_uring_register` (DEPLOYMENT.md shows how to build `giong-seccomp.json`).
- If epoll is fine for development, ignore the warning.

[All error codes](README.md)
"#),
    (5016, r#"# GIONG-E5016: a variable from .env.example is not set

Raised by the `giong` command (giong-cli): `giong doctor` and `giong dev`. In JSON output: `"code": "GIONG-E5016"`.

## What happened

`.env.example` names a variable that neither `.env` nor the environment sets. The service will probably refuse to start or run with a default.

## How to fix it

- Without a `.env`: `giong env init` writes it from `.env.example`; then check its values.
- With one: copy the line from `.env.example` into `.env` and fill in the value.
- Never commit `.env`: it holds secrets. `.env.example` holds the names and safe examples.

[All error codes](README.md)
"#),
    (5017, r#"# GIONG-E5017: the service stopped

Raised by the `giong` command (giong-cli): `giong dev`. In JSON output: `"code": "GIONG-E5017"`.

## What happened

The service `giong dev` started exited by itself (it panicked, returned an error from `main`, or was killed), at start-up or later. The finding carries its exit status and the last lines it printed. When it was a new build that stopped before it served, `giong dev` stopped the build that ran before it too: nothing older than the files answers. `giong dev status` shows the same finding in `failure` until a build serves again; `giong dev` does not restart a service that stopped on its own until the next save.

When what ended the service is an error of giong with a code of its own (`GIONG-E5043` for a migration that was changed, `GIONG-E1201` for a route), the finding has that code, message and fix instead of this one, and `failure.stage` still says when it stopped (`start` or `exited`).

## How to fix it

- Read the last lines of its output in the finding: a panic message names the file and line.
- When it names a variable that is not set, or whose value it cannot use, set it in `.env`: `giong env` shows each one and where it comes from. `giong dev` starts the service again when `.env` changes.
- `giong dev logs` prints more of its output.
- Fix the code and save: `giong dev` builds and starts it again.

[All error codes](README.md)
"#),
    (5018, r#"# GIONG-E5018: the service did not start listening

Raised by the `giong` command (giong-cli): `giong dev`. In JSON output: `"code": "GIONG-E5018"`.

## What happened

The new build of the service did not accept connections within the time `giong dev` waits for it (30 seconds by default). `giong dev` stopped it, and the previous build too, so that nothing older than the files answers; the next save builds and starts again.

## How to fix it

- Check what the service does before it binds its listeners: a database it cannot reach, a migration that waits on a lock.
- If it legitimately needs longer, raise the wait: `giong dev --ready-timeout 120`.

[All error codes](README.md)
"#),
    (5019, r#"# GIONG-E5019: the service's giong-mcp does not answer

Raised by the `giong` command (giong-cli): `giong dev`, `giong top` and the dashboard. In JSON output: `"code": "GIONG-E5019"`.

## What happened

The command could not reach the giong-mcp server inside the service: the service does not start it, or it listens elsewhere.

## How to fix it

- Keep `let _mcp = giong_mcp::start_from_env(&rt.handle());` in `main` (projects from `giong new` have it).
- Check `GIONG_MCP` and `GIONG_MCP_TOKEN`; under `giong dev` they are set for you.
- When `.giong` was deleted while `giong dev` runs, as `git clean -fdx` does, the socket went with it: `giong dev restart` starts the service again with a new one.

[All error codes](README.md)
"#),
    (5020, r#"# GIONG-E5020: too many files to watch

Raised by the `giong` command (giong-cli): `giong dev`. In JSON output: `"code": "GIONG-E5020"`.

## What happened

The project has more files than `giong dev` watches (a build directory or `node_modules` inside the source tree, for example). It watches the first ones and every file that the last build read, and ignores the rest: a save of a template or a static file may not be seen.

## How to fix it

- Keep build output out of the source tree, or list the directories to skip in `.gitignore`: `giong dev` skips what git ignores.

[All error codes](README.md)
"#),
    (5021, r#"# GIONG-E5021: no linker found

Raised by the `giong` command (giong-cli): `giong doctor`. In JSON output: `"code": "GIONG-E5021"`.

## What happened

Rust needs a system linker (`cc` on Linux and macOS, the MSVC build tools on Windows) to make a binary, and none was found.

## How to fix it

- Linux: install your distribution's `build-essential` (Debian, Ubuntu) or `gcc` package.
- macOS: `xcode-select --install`.
- Windows: install the Visual Studio Build Tools with the C++ workload.

[All error codes](README.md)
"#),
    (5022, r#"# GIONG-E5022: giong dev already serves this project

Raised by the `giong` command (giong-cli): `giong dev`. In JSON output: `"code": "GIONG-E5022"`.

## What happened

Another `giong dev` is running for the same project: `.giong/dev.json` names its process, and that process is alive. Two would fight over the same port and the same build directory.

`giong dev --background` reports the one that runs and succeeds, since that is what it was asked for. It is this error when the start asks for something else than what runs: another binary (`--bin`, or the directory of another package of the workspace), `--release`, another `--listen`, `--workers`, `--lan`, `--prod-like` or other service arguments. The message says which binary runs and where; nothing was started or stopped.

`giong dev stop` gives it when the one that runs is another user's, in a project that several users share: only that user can stop it.

It is also this error when the one that runs builds in the [build sandbox](E5089.md) and the new command is for builds outside it, or the other way round. A running `giong dev` keeps to the flag or the `GIONG_BUILD_SANDBOX` that it was started with. A line of `Cargo.toml` it reads again when the file changes.

## How to fix it

- Use the one that runs: it rebuilds and restarts on every save. `giong dev status` says where it serves and how its last build went; `giong dev logs` prints the service's output (all of it is in `.giong/dev.log`).
- To start the service again without a build: `giong dev restart`.
- To start over, stop it first: `giong dev stop` (or Ctrl-C in its terminal), then `giong dev --background` or `giong dev`. When you asked for something else, the fix names both commands.
- One `giong dev` serves one binary of a workspace, not two at once. Let it serve the one you work on.

[All error codes](README.md)
"#),
    (5023, r#"# GIONG-E5023: the compiler has a warning

Raised by the `giong` command (giong-cli): `giong check`, `giong dev`. In JSON output: `"code": "GIONG-E5023"`.

## What happened

rustc compiled the code but warned about it: an unused variable or import, unreachable code, a deprecated item. The finding carries the lint name (`[unused_variables]`) and the compiler's whole message. `giong check` also reports cargo's own warnings about a `Cargo.toml` this way, at the manifest's line: a dependency the code never uses (`[cargo::unused_dependencies]`, from Cargo 1.100).

## How to fix it

- Do what the compiler's message says; when its suggestion is machine-applicable, `giong fix` applies it.
- If the warning is wrong for this code, allow it where it applies with `#[allow(name)]` and a comment saying why. A cargo lint is set in the manifest's `[lints.cargo]` table.

[All error codes](README.md)
"#),
    (5024, r#"# GIONG-E5024: the service would listen on every network interface

Raised by the `giong` command (giong-cli): `giong dev`. In JSON output: `"code": "GIONG-E5024"`. A warning: `giong dev` goes on.

## What happened

`LISTEN` (from `--listen`, the environment or `.env`) names `0.0.0.0` or `[::]`, every network interface of the machine. That is right for a container in production, where only the published port is reachable. On a laptop it puts the service under development, its debug routes and its giong-mcp in reach of everyone on the same network (an office, a café, a conference).

So `giong dev` serves it on loopback instead: `127.0.0.1` for `0.0.0.0`, `::1` for `[::]`, with the same port, and gives the service `LISTEN` set to that address.

With `--lan`, `giong dev` keeps the address as written and the warning says that other machines can reach the service.

## How to fix it

- Nothing to do if loopback is what you want; to silence the warning, set `LISTEN=127.0.0.1:8080` (your port) in `.env`.
- To try the service from another device (a phone on the same Wi-Fi): `giong dev --lan`. Stop it when you are done.

[All error codes](README.md)
"#),
    (5025, r#"# GIONG-E5025: the build store cannot share a build

Raised by the `giong` command (giong-cli): `giong cache`. In JSON output: `"code": "GIONG-E5025"`.

## What happened

The build store (`~/.giong/store`, or `GIONG_STORE_DIR`) keeps one copy on disk of each dependency build that several projects have, as hard links. It could not be used, or it skipped a build directory. The message says which, and why:

- `GIONG_STORE=off` turns it off.
- The `giong` command was built with a Rust older than 1.89, which has no file locks (the store takes cargo's own lock on a build directory before it changes anything).
- The store directory can be written by other users, so a file in it cannot stand in for one of your builds.
- A build directory was built by cargo 1.99 or older (the store needs cargo's build-dir layout, cargo 1.100 and later), is in use by a cargo build, or its project has no `Cargo.lock`.
- No hard link can be made: the store is on another drive than the project, or the file system has no hard links.

Nothing is lost when a build is skipped: the project builds and runs as before, with its own copy of each dependency.

## How to fix it

- Build again with a current toolchain (`rustup update stable`), then `giong cache share`.
- Put the store on the same drive as your projects: `GIONG_STORE_DIR=/path/on/that/drive/.giong-store`.
- Make the store directory yours alone: `chmod go-w ~/.giong/store ~/.giong/store/objects`.
- A build that was in use: run `giong cache share` again once it ends (`giong dev` does it after each build on its own).

[All error codes](README.md)
"#),
    (5026, r#"# GIONG-E5026: the service had an effect its manifest does not allow

Raised by the `giong` command (giong-cli): `giong sandbox check`. In JSON output: `"code": "GIONG-E5026"`. An error: the command exits with 1.

## What happened

A run of the service (or of its tests) under `GIONG_EFFECTS_LEARN=<learned>` wrote each effect giong saw it have, as a manifest line: a directory it read or changed, a port it listened on, a host or address it connected to, a program it ran. One of those lines is allowed by no rule of the effect manifest the service gives `Builder::effects`.

Once the service calls `giong::sandbox::seal()`, the kernel refuses what the manifest does not name (Landlock, for directories and TCP ports), so this effect would fail in production: the code has started to do something new, or the manifest has fallen behind it.

The comparison follows the grant's own matching: a directory beneath a granted one with as much access, a name a `*.suffix` rule matches, any port for a `*` rule, an address in a range. A range gives no metadata service and no address that stands for another (NAT64, 6to4): those need a rule of their own. A `connect_private` line says that the name led into a private network, and is allowed by `connect_private` alone.

## How to fix it

- If the service needs it, add the line the finding names to the manifest (or widen a rule: `files /srv/data read-write` covers what is beneath it).
- If it should not happen, find the code that asked for it: the line names the path, address or program.
- An effect that no line can say (a program started by its name and not by its path, say) is not in the learned file. The run says on stderr that it left one out.
- A learned file grows with each process that writes to it: remove it before the learning run, so that old effects do not come back.

[All error codes](README.md)
"#),
    (5027, r#"# GIONG-E5027: the learning run did not use a manifest rule

Raised by the `giong` command (giong-cli): `giong sandbox check`. In JSON output: `"code": "GIONG-E5027"`. Information: the command does not fail for it.

## What happened

No effect in the learned file (written by a run under `GIONG_EFFECTS_LEARN`) needed this rule of the effect manifest. Each rule the manifest keeps is something the sealed service may still do, so a rule nothing uses widens what an attacker inside the process could reach.

## How to fix it

- Remove the rule if no path of the service needs it.
- Keep it if the run did not reach the code that needs it (a test suite seldom covers every error path or every scheduled job); a fuller learning run then confirms it.

[All error codes](README.md)
"#),
    (5028, r#"# GIONG-E5028: a manifest or learned file cannot be read

Raised by the `giong` command (giong-cli): `giong sandbox check`. In JSON output: `"code": "GIONG-E5028"`. The command could not do its job: it exits with 2.

## What happened

`giong sandbox check <manifest> <learned>` could not read one of its two files, or a line of one is not a rule. Both files hold one rule per line, as `Grant::rules` writes them and `GrantBuilder::rules` reads them; `#` at the start of a line or after a space begins a comment. The message says the line and what is wrong with it.

## How to fix it

- Check the paths: the first is the manifest the service gives `Builder::effects`, the second the file a run under `GIONG_EFFECTS_LEARN=<learned>` wrote (a run that had no effect writes no file).
- Write each rule as one of: `connect host:port` (`*` for any port, `*.example.com` for every name under it), `connect 10.0.0.0/8:5432`, `connect_private host:port` for a name that leads into a private network, `connect_unix /run/app.sock`, `listen 0.0.0.0:8080`, `files /srv/data read-only` (or `read-write`), `run /usr/bin/convert`.
- Put a path with a space or a `#` in it in quotes: `files "/srv/my docs" read-only`. What else a line may hold is in [GIONG-E0059](E0059.md), with which the service answers the same mistakes.
- Files of giong before grants had this form have `unix` where it is now `connect_unix`, and `connect_net 10.0.0.0/8 port 5432` where it is `connect 10.0.0.0/8:5432`: make the learned file again.
- A `secret` rule cannot be in a manifest, which holds no secret bytes: bind secrets with `GrantBuilder::secret` where the grant is built.

[All error codes](README.md)
"#),
    (5029, r#"# GIONG-E5029: the build of the files did not serve or fail in time

Raised by the `giong` command (giong-cli): `giong dev wait` and `giong dev restart`. In JSON output: `"code": "GIONG-E5029"`.

## What happened

`giong dev wait` returns once the build of the files as they were when it was run serves, or has failed. Neither happened within `--timeout` (120 seconds by default): the build or the service's start took longer, or files kept changing (a formatter or a generator writing in a loop), so each save started a new build. The message says what `giong dev` was doing when the time ran out.

`giong dev restart` returns once the service that it asked for serves, or has failed. When the time runs out it still starts as soon as it can: `giong dev wait` then waits for it.

## How to fix it

- `giong dev status` says whether it is building, starting, serving or failed; `giong dev logs` shows what the service printed.
- A first build, or one after a dependency changed, can take minutes: give a larger wait, `giong dev wait --timeout 600`.
- Files that change by themselves: find what writes them (the `changed` events of `giong dev --json` name them) and stop it, or have git ignore its output.

[All error codes](README.md)
"#),
    (5030, r#"# GIONG-E5030: the project name is not valid

Raised by the `giong` command (giong-cli): `giong new`. In JSON output: `"code": "GIONG-E5030"`.

## What happened

The name of the new project (the last part of its path, or `--name`) cannot be used. It must start with a letter a-z, hold only lower-case letters, digits, `-` and `_`, end with a letter or a digit, be at most 64 characters, and not be a Rust keyword (`fn`, `async`), the name of a crate the project depends on (`giong`, `giong-web`, `serde`), a name Cargo keeps (`test`, `build`) or a device name of Windows (`con`, `nul`, `com1`). The one name is the package, the binary, the directory and, with `_` for `-`, the crate, so it has to work as all four. Nothing was written.

## How to fix it

- Use the name the message suggests, such as `user-service` or `my-api`.
- To keep a directory name the package cannot have, give the package its own: `giong new My.Api --name my-api`.

[All error codes](README.md)
"#),
    (5031, r#"# GIONG-E5031: the directory for the new project is not empty

Raised by the `giong` command (giong-cli): `giong new`. In JSON output: `"code": "GIONG-E5031"`.

## What happened

`giong new` writes into a directory that does not exist yet or is empty, and this one holds files (or is a file, or cannot be read). It never replaces a file, so nothing was written.

## How to fix it

- Choose another path: `giong new api-2`.
- To add the files coding agents read to a project you already have, run `giong ai init` inside it instead.

[All error codes](README.md)
"#),
    (5032, r#"# GIONG-E5032: the template does not offer that choice

Raised by the `giong` command (giong-cli): `giong new` and `giong add`. In JSON output: `"code": "GIONG-E5032"`.

## What happened

The template, a store in `--db`, or the combination asked for is not one `giong new` offers: the templates are `web`, `grpc` and `worker`; the stores `postgres`, `mysql` and `redis`. A project takes one SQL database (postgres or mysql, with redis besides it in `web`); the `worker` template takes its jobs from one store and serves nothing, so it has no `--tls`; the `grpc` template has no database example yet. Nothing was written.

`giong add postgres` and `giong add mysql` say it in a project that is on another SQL database: its crate (`rusqlite`, `giong-postgres`, `giong-mysql`) is in `Cargo.toml`, or `DATABASE_URL` in `.env`, the workspace's included, or in its own `.env.example` is the address of another kind. `giong add redis` says it when `REDIS_URL` is the address of something else. Nothing was changed.

## How to fix it

- Use one of the choices the message names; `giong new --help` lists them.
- To move a project from SQLite to PostgreSQL, start one beside it with `giong new <name> --db postgres`: it has the same layout. Move your code there and write its SQL and `migrations/` for PostgreSQL. When an old `DATABASE_URL` is all that is left of the other database, take the line out and run `giong add` again. When the line is in a workspace's `.env` and is another member's, put this member's own address in the `.env` beside its `Cargo.toml` instead.
- For a gRPC service with a database, start from `--template grpc` and add the pool to the service struct by hand, built in each worker as `src/main.rs` of the `web` template does.

[All error codes](README.md)
"#),
    (5033, r#"# GIONG-E5033: a file of the project could not be written

Raised by the `giong` command (giong-cli): `giong new`, `giong add`, `giong ai init` and `giong upgrade`. In JSON output: `"code": "GIONG-E5033"`.

## What happened

A directory or file could not be created: no permission, a full disk, a path that is too long, or a file where a directory has to go. `giong new` removes what it had written, so no half project is left behind; `giong add` puts back what it had changed, and names a file that could not be put back; `giong ai init` reports the file and goes on with the others. `giong add` also says it when a file changed while it worked, or when `Cargo.toml` is a link to a file outside the project, which it does not write through. `giong db reset` says it when the SQLite file cannot be moved aside, and nothing was changed: a program is using it (in WAL mode, or on Windows, as long as it has it open), or there is no room for the copy. The same code names a bug in giong-cli's own templates, which the message then says.

## How to fix it

- Check that you may write to the directory and that the disk has space, then run the command again.
- For `giong db reset`, stop what has the file open: a service started by hand, a database viewer, a `sqlite3` shell. `giong dev` stops its own service for the reset; with `--once`, or if that takes too long, `giong dev stop` first and `giong dev` after it.
- If the message says the templates have a bug, report it at https://github.com/giong-run/Giong/issues with the command you ran.

[All error codes](README.md)
"#),
    (5034, r#"# GIONG-E5034: the project's crates do not build on Windows

Raised by the `giong` command (giong-cli): `giong new`, on Windows, up to giong-cli 1.5.0. In JSON output: `"code": "GIONG-E5034"`.

## What happened

Up to giong 1.4, only the runtime crate (`giong`) built on Windows, so `giong new` warned that the project it wrote would not build there. Since 1.5 every crate builds and passes its tests on Windows, and CI builds and tests the projects `giong new` writes on Windows. giong-cli 1.5.1 and later no longer raise this code.

## How to fix it

- Update giong-cli: `giong upgrade --self`, then `giong upgrade` in the project to move it to the current giong crates.
- The project then builds on Windows as it is. Production still runs best on Linux, where io_uring is available.

[All error codes](README.md)
"#),
    (5035, r#"# GIONG-E5035: --giong-path is not a giong checkout

Raised by the `giong` command (giong-cli): `giong new` and `giong add`. In JSON output: `"code": "GIONG-E5035"`.

## What happened

`--giong-path` makes the new project depend on the giong crates of a checkout by path instead of crates.io (for working on giong itself, and for giong's own CI). The directory given does not exist or is not a checkout of giong: it has no root `Cargo.toml` for the `giong` package with `giong-web/` beside it. Nothing was written.

`giong add` says it in a project that takes giong by path, when the crate to add is not in that checkout, or the path does not say where it is. Nothing was changed.

## How to fix it

- Give the directory of a clone of https://github.com/giong-run/Giong (the one holding its root `Cargo.toml`).
- For `giong add`, point the path in `Cargo.toml` at a checkout that has the crate, or add the crate by hand beside the others.
- Leave the flag out to use the released crates.

[All error codes](README.md)
"#),
    (5036, r#"# GIONG-E5036: an agent file exists that giong did not write

Raised by the `giong` command (giong-cli): `giong ai init` (also run by `giong new`). In JSON output: `"code": "GIONG-E5036"`.

## What happened

A file `giong ai init` would write is already there, and giong cannot tell that it is its own, so it was left exactly as it is: `.cursor/rules/giong.mdc` or `.claude/skills/giong/SKILL.md` without the `<!-- giong:owned -->` line, or an `AGENTS.md` or `CLAUDE.md` with a `<!-- giong:begin` marker but no `<!-- giong:end -->` after it. The other files were written.

It is also raised when the file, or a folder on its way, is a symbolic link (a repository can commit `.mcp.json -> ~/some/config`, and git checks it out as a link): giong writes its agent files only as plain files in the project, never through a link. The one link it keeps is `CLAUDE.md` and `AGENTS.md` naming each other, where it writes the file they share; a folder linked to another folder inside the project is fine too.

## How to fix it

- To get giong's version of a whole file, move yours away (or put back its `<!-- giong:owned -->` line) and run `giong ai init` again.
- In `AGENTS.md` or `CLAUDE.md`, delete the stray giong marker or close the block; giong keeps everything outside its block.
- For a link, replace it with a plain file or folder and run `giong ai init` again.
- To keep your own file, do nothing: the warning repeats on each run, nothing else happens.

[All error codes](README.md)
"#),
    (5037, r#"# GIONG-E5037: .mcp.json is not valid JSON

Raised by the `giong` command (giong-cli): `giong ai init` (also run by `giong new`). In JSON output: `"code": "GIONG-E5037"`.

## What happened

`giong ai init` adds the `giong` MCP server (this command over stdio) to `.mcp.json`, keeping every other server and key. The file is not one JSON object with an object under `mcpServers`, so giong left it untouched rather than guess.

## How to fix it

- Fix the JSON (the message gives the line and column), then run `giong ai init` again.
- Or add the servers by hand: `"giong": {"command": "giong", "args": ["mcp"]}` under `mcpServers`.

[All error codes](README.md)
"#),
    (5038, r#"# GIONG-E5038: the project uses another giong version than this command

Raised by the `giong` command (giong-cli): `giong ai init` and `giong add`. In JSON output: `"code": "GIONG-E5038"`.

## What happened

The project depends on a giong `major.minor` other than the one this `giong` command comes with. The skill and the rules `giong ai init` writes describe the command's release, so an agent may use an API the project's version lacks, or miss one it has. The files were written anyway. `giong add` gives the crate it adds the project's version, and writes files and lines of the command's release, which may not fit an older one.

## How to fix it

- Install the command that matches the project: `cargo install giong-cli --version ~1.4` for a project on giong 1.4, then run `giong ai init` again.
- Or move the project to the command's version: `giong upgrade --to <the command's version>` (`giong upgrade` moves both to the newest release).

[All error codes](README.md)
"#),
    (5039, r#"# GIONG-E5039: the project does not depend on giong

Raised by the `giong` command (giong-cli): `giong ai init`, `giong add` and `giong upgrade`. In JSON output: `"code": "GIONG-E5039"`.

## What happened

No package of the workspace has `giong` in its `[dependencies]`, so the rules written for agents may not apply here. `giong ai init` wrote the files anyway, so a project about to move to giong can have them first; `giong add` changed nothing.

## How to fix it

- From `giong upgrade`: the project takes no giong crate from crates.io. A giong checkout (`path = ...`) or a git dependency is updated where it comes from (`git pull`).
- `cargo add giong` (and the giong crates you need), or start from a template with `giong new`.
- If this is not a giong project, delete the giong block from `AGENTS.md` and `CLAUDE.md` and the files `.cursor/rules/giong.mdc` and `.claude/skills/giong/`.

[All error codes](README.md)
"#),
    (5040, r#"# GIONG-E5040: neither Docker nor Podman answers

Raised by the `giong` command (giong-cli): `giong db` up and down. In JSON output: `"code": "GIONG-E5040"`.

## What happened

`giong db up` starts the development database in a container, and neither `docker info` nor `podman info` succeeded: neither is installed, or its daemon or virtual machine is not running. `GIONG_CONTAINER_RUNTIME` names the one to use when both are installed.

Docker Desktop on Windows can also answer in Windows-container mode, where no database image pulls (they are Linux images): `giong db up` then raises this code with "runs Windows containers" in the message.

## How to fix it

- Install and start Docker (Docker Desktop or OrbStack on a Mac) or Podman (`podman machine start` on a Mac or Windows).
- On Windows, switch Docker Desktop to Linux containers (right-click its tray icon: Switch to Linux containers).
- Or run the database yourself and put its URL in `DATABASE_URL` (or `REDIS_URL`): `giong db migrate` and `giong db status` then use it through the locally installed client.

[All error codes](README.md)
"#),
    (5041, r#"# GIONG-E5041: the database does not answer queries

Raised by the `giong` command (giong-cli): `giong db` up, status and migrate. In JSON output: `"code": "GIONG-E5041"`.

## What happened

The database did not answer a query in time, or refused the connection: it is still starting (MySQL's first start takes several seconds), it stopped, or the URL's user, password or database is wrong. The message ends with what the database client said.

From `giong db migrate`, it can also mean that the migration lock stayed taken for 60 seconds: a service from `giong new` that is starting holds it while it applies `migrations/` (PostgreSQL's advisory lock `lock_key("giong_migrations")`, MySQL's `GET_LOCK` on `giong_migrations.<database>`), or another session took it and did not let it go. Nothing of the file was run.

## How to fix it

- `giong db up --timeout 300` waits longer; `docker logs <container>` shows what the database is doing.
- Check `DATABASE_URL` against the database; `giong db status` shows what giong started and where.
- For the migration lock: wait for the starting service, or find the session that holds it (`SELECT pid FROM pg_locks WHERE locktype = 'advisory'` on PostgreSQL, `SELECT IS_USED_LOCK('giong_migrations.<database>')` on MySQL), end it, and run `giong db migrate` again.

[All error codes](README.md)
"#),
    (5042, r#"# GIONG-E5042: no usable database URL

Raised by the `giong` command (giong-cli): `giong db` migrate and status. In JSON output: `"code": "GIONG-E5042"`.

## What happened

`giong db` found no database to use: `giong db up` started none in this project and `DATABASE_URL` (or `REDIS_URL`) is set neither in the environment nor in `.env`, or it is set to something that is not a `postgres://`, `mysql://`, `sqlite:` or `redis://` URL. `giong db reset` also says it when a `sqlite:` URL names a file that is not a SQLite database, which it leaves alone.

## How to fix it

- Run `giong db up`, which writes the URL into `.env`.
- Or set `DATABASE_URL=postgres://user:password@host:5432/db` (or `mysql://...:3306/db`, or `sqlite:data/app.db`).

[All error codes](README.md)
"#),
    (5043, r#"# GIONG-E5043: an applied migration was changed

Raised by the `giong` command (giong-cli): `giong db` migrate and status; and, at the start of its message, by a service from `giong new` (SQLite, PostgreSQL or MySQL) when it starts and finds an applied file changed. In JSON output: `"code": "GIONG-E5043"`.

## What happened

A file in `migrations/` was edited after it was applied: its SHA-256 checksum differs from the one recorded in `giong_migrations`. The database does not have the change, and applying it again could fail or duplicate data, so `giong db migrate` applies nothing until it is resolved, and a service from `giong new`, which applies `migrations/` itself when it starts, does not start.

## How to fix it

- Undo the edit (`git checkout migrations/<file>`) and put the new SQL in a new migration: `giong db new <name>`.
- In development, `giong db reset --yes` drops the database giong started, or moves the project's SQLite file aside, and every migration is applied from the start. A `giong dev` that runs here starts the service again by itself.

[All error codes](README.md)
"#),
    (5044, r#"# GIONG-E5044: a migration failed

Raised by the `giong` command (giong-cli): `giong db` migrate and reset; and, at the start of its message, by a service from `giong new` (SQLite, PostgreSQL or MySQL) that fails to apply a file of `migrations/` when it starts. In JSON output: `"code": "GIONG-E5044"`.

## What happened

The database refused a statement of a migration. The finding points at the file and line, with the database's message. On PostgreSQL each file runs in one transaction, so nothing of the failed file was applied and it is not recorded; later files were not run. On MySQL (which commits DDL statement by statement) and for PostgreSQL files marked `-- giong:no-transaction`, the statements before the failing one stay applied.

## How to fix it

- Fix the SQL and run `giong db migrate` again, or start the service again.
- On MySQL or a no-transaction file, make the statements safe to run twice (`CREATE TABLE IF NOT EXISTS`, `DROP ... IF EXISTS`) or undo the applied ones by hand first.

[All error codes](README.md)
"#),
    (5045, r#"# GIONG-E5045: a migration file is not valid

Raised by the `giong` command (giong-cli): `giong db` new, migrate and status. In JSON output: `"code": "GIONG-E5045"`.

## What happened

A `.sql` file in `migrations/` is not named `NNNN_name.sql` (at least four digits, an underscore, then lower-case letters, digits or `_`), two files share a version number, or a file is not UTF-8. Other files (a README) are ignored.

## How to fix it

- Rename the file, for example `0003_add_index.sql`; `giong db new <name>` writes the next number for you.
- Two branches that each added a migration with the same number: give the newer one the next free number.

[All error codes](README.md)
"#),
    (5046, r#"# GIONG-E5046: no database client to run the SQL

Raised by the `giong` command (giong-cli): `giong db` migrate, status and reset. In JSON output: `"code": "GIONG-E5046"`.

## What happened

`giong db` runs SQL through the database's own client. For a database `giong db up` started it uses the client inside the container; for any other `DATABASE_URL` it needs `psql` or `mysql` installed here, and it is not. For SQLite it needs the `sqlite3` shell, except for `giong db reset`, which moves the file aside itself: there this code only says that the files of `migrations/` were not applied to the new one, in a project whose service does not apply them.

## How to fix it

- Install the client: `postgresql-client` (`brew install libpq` on a Mac) or `mysql-client` / `mariadb-client`.
- Or let `giong db up` start the development database.
- SQLite: install the `sqlite3` shell (`apt install sqlite3`, `brew install sqlite`; macOS has it).
- The service of a SQL project from `giong new` (SQLite, PostgreSQL or MySQL) needs no client: it applies the files of `migrations/` itself when it starts (`src/migrations.rs`), so `giong dev` applies a new migration when you save it, and `giong db status` only reports the client missing, as a warning.

[All error codes](README.md)
"#),
    (5047, r#"# GIONG-E5047: the database has a migration the project does not

Raised by the `giong` command (giong-cli): `giong db` migrate and status. In JSON output: `"code": "GIONG-E5047"`.

## What happened

`giong_migrations` records a version for which `migrations/` has no file: it was applied from another branch, or its file was deleted or renumbered. A warning: the other migrations still apply.

## How to fix it

- Switch to the branch that has it, or restore the file.
- In development, `giong db reset --yes` starts the database over from the files you have (a SQLite file is moved aside, not deleted).

[All error codes](README.md)
"#),
    (5048, r#"# GIONG-E5048: the database was not started by giong db up

Raised by the `giong` command (giong-cli): `giong db` reset. In JSON output: `"code": "GIONG-E5048"`.

## What happened

`giong db reset` drops and recreates the database, so it acts only on a database `giong db up` started in this project (listed in `.giong/db.json`), never on one given by `DATABASE_URL`, which could be shared or in production. For SQLite it moves the file aside, and only one inside the project.

## How to fix it

- Start the development database with `giong db up` and reset that.
- SQLite: point `DATABASE_URL` at a file in the project, such as `sqlite:data/app.db`.
- To empty another database, do it yourself with its own tools, deliberately.

[All error codes](README.md)
"#),
    (5049, r#"# GIONG-E5049: the database container could not start

Raised by the `giong` command (giong-cli): `giong db` up and down. In JSON output: `"code": "GIONG-E5049"`.

## What happened

Docker or Podman could not create, start or remove the database container, or the container stopped while starting. The message carries the runtime's or the database's own words: a port taken by another program, an image that cannot be pulled, or a data volume written by another major version of the engine. It is also raised when a container with the project's name exists but `.giong/db.json` does not list it (the file was deleted or the project copied without it): its password is not known, so `giong db up` does not guess one.

## How to fix it

- A taken port: `giong db down`, then `giong db up` picks a free one (or `--port`).
- An image: check `--image` and the network, or `docker pull` it first. When Docker Hub refuses the pull with `429 Too Many Requests` (its rate limit), wait, or take the same official image from Google's mirror: `giong db up --image mirror.gcr.io/library/postgres:17-alpine`. A container that never started leaves no volume behind, so `giong db up` can simply run again.
- A volume from another version: `giong db down --volumes` deletes the data and starts fresh.
- A container `.giong/db.json` does not list: `giong db down` removes it (`--volumes` also deletes its data), or restore `.giong/db.json` to keep it.

[All error codes](README.md)
"#),
    (5050, r#"# GIONG-E5050: a recorded value looks like a secret

Raised by the `giong` command (giong-cli): `giong record save`. In JSON output: `"code": "GIONG-E5050"`. As an error, nothing was saved; as a warning (with `--keep-secrets`), the value was saved.

## What happened

Case files (`tests/recorded/*.json`) are tests, meant to be committed, so `save` keeps secrets out of them. Redacted headers and request fields whose names say secret (`password`, `token`, `api_key`, `client_secret`, `card_number`, `cvv`, `ssn`, ...) are written as `{{env:GIONG_RECORD_<NAME>}}` and read from the environment when replayed. After that, `save` looks at every value left. It refuses when one still looks like a secret:

- a card number: 13 to 19 digits (spaces or dashes allowed between groups) starting with 2 to 6 and passing the Luhn check, under a field whose name says nothing (`"pan": "4242424242424242"`)
- a JWT: `eyJ...` followed by two more dot-separated parts, in a body, a header or a `Location`
- a value under a secret name that was not replaced, such as a header `x-session-token`

The message names each place, as `<case>: <where> (<what>)`, for example `login_200: request.body.pan (a card number)`.

## How to fix it

- Leave that exchange out: `giong record list` shows the numbers, and `save 1-3,5` saves only those.
- Record the request again with test values, then save the new exchange.
- When the values already are test values (the `4242 4242 4242 4242` test card, a token made for tests), pass `--keep-secrets`. The values are saved, and each one is reported as a warning.
- To check a file by hand, look for the places the message names; the rest of the file is as `save` would have written it.

[All error codes](README.md)
"#),
    (5051, r#"# GIONG-E5051: the dashboard refused a request without its token

Raised by the `giong` command (giong-cli): the dashboard of `giong dashboard` and `giong dev --ui`. The dashboard's API answers 403 with `"code": "GIONG-E5051"`.

## What happened

Each start of the dashboard makes a random token and prints the address with it: `http://127.0.0.1:7700/#t=<32 hex digits>`. Every request to the dashboard's API (`/api/...`) must send that token in the `X-Giong-Dashboard` header, and the page does so. A request without it, or with another start's token, is refused. This keeps the live request log (which holds bodies) and the send box away from other programs and users on the machine, and from web pages.

Most often the page was opened without the printed address: by typing `127.0.0.1:7700`, from a bookmark, or in a tab left over from a dashboard that has since restarted (each start has a new token).

## How to fix it

- Open the address `giong dashboard` or `giong dev --ui` printed, with its `#t=...` part. The page keeps the token for reloads in that tab.
- With `giong dashboard --json` or `giong dev --ui --json`, the address is in `data.url` or the `dashboard` event's `url`.
- A script that calls the API sends the header: `curl -H "X-Giong-Dashboard: <token>" http://127.0.0.1:7700/api/state`.

[All error codes](README.md)
"#),
    (5052, r#"# GIONG-E5052: the build sandbox cannot be used here

Raised by the `giong` command (giong-cli), only when the build sandbox is switched on (by `--sandbox`, `GIONG_BUILD_SANDBOX=1` or a line in the project's `Cargo.toml`), or when that line cannot be read as on or off. In JSON output: `"code": "GIONG-E5052"`. The command could not do its job: it exits with 2 and nothing was built.

## What happened

The build sandbox is a build in which build scripts and procedural macros have no network and do not see your home directory. Something asked for it, and the message says what, in brackets: the flag, the variable, or `build-sandbox` with the file and the line. giong then builds that way or not at all, and here it cannot:

- the system is not Linux, or its processor is neither x86-64 nor arm64;
- the kernel is older than Linux 5.19: before 5.13 it has no Landlock, and the first version of that lets no program move a file to another directory, which every compiler run does;
- Landlock is not built in, or it is turned off at boot (`landlock` is missing from the `lsm=` list), or a container's seccomp profile refuses it;
- giong itself runs inside so many sandboxes that the kernel has no place for more: Landlock takes 16 of them, one in another, and a build needs two;
- system calls cannot be handed to giong to judge (seccomp's user notification): a container's seccomp profile refuses that, or something around giong, such as a container manager that answers system calls itself, already has the one place there is for it;
- the project's directory, or that of its vendored crates, holds your home directory, so there is no way to let the one be read and hide the other;
- the target directory (`CARGO_TARGET_DIR`, `build.target-dir`, `build.build-dir`) has the project, your home directory or cargo's in it: every crate reads what a build makes, so it needs a directory of its own;
- `HOME` is not set, so giong does not know what to hide, or a path is not valid UTF-8;
- the project has so many `.env` files, or so many parts, that their paths together are longer than 120,000 characters, which giong passes on in one variable;
- the `giong` program was replaced or removed while it ran, as an update under a running `giong dev` does: cargo would start the new one around compilers and build scripts, for a build that the old one began;
- the project's line was saved while `giong test` ran: the tests for the second driver would be built in the sandbox after the first ones were built outside it, so run it again;
- the command builds in a way the sandbox does not cover yet: `giong dev --warm`, a cross build with `cargo zigbuild`, another project's `--manifest-path` after `--`, and `giong upgrade` where it builds the `giong` command itself with `cargo install` (only the variable counts there: a project's line is for the builds of the project, and giong says that this one is not in the sandbox).

On macOS and Windows, which have no sandbox yet, only the flag and the variable end in this error. A project's line does not, since a team shares the file: the build goes on without the sandbox and says so, on standard error and as a note in `build_sandbox` of the JSON document.

The line itself is this error when it says neither on nor off: a value that is not `true` or `false`, a key that giong does not know in `[workspace.metadata.giong]` or `[package.metadata.giong]`, or two lines in one file that contradict each other. The message names the file and the line.

`the build sandbox could not run a part of this build` means that one compiler run or build script could not be put in its sandbox, so that program did not run and the build failed. In cargo's own output the same is `the build sandbox could not start, so nothing ran`. The reason follows: the kernel's, that a profile has `rpath = true`, which the sandbox does not cover, or that the compiler was to read arguments from a file (`@file`), which the sandbox does not see.

## How to fix it

- To build without the sandbox: `--no-sandbox` for this build, `GIONG_BUILD_SANDBOX=0` for this machine, or `build-sandbox = false` in the project's `Cargo.toml` for everyone who works on it. The flag goes before the variable, and that before the project's line. `giong upgrade` has no flag; the variable works there too.
- Write the line as `build-sandbox = true` or `build-sandbox = false`, under `[workspace.metadata.giong]` in the workspace's `Cargo.toml`, or under `[package.metadata.giong]` in that of a package that is in no workspace.
- Start giong again when it was updated: `giong dev stop`, then `giong dev`.
- `giong doctor` says whether the sandbox works on this machine, or why not, and has this error when the project or the variable asks for one that does not.
- Run giong outside the sandboxes it is in, or fewer of them, where the message says that there are too many.
- To update a `giong` command that came from `cargo install`: take the published binary with the install script, or `GIONG_BUILD_SANDBOX=0 giong upgrade`.
- `cat /sys/kernel/security/lsm` lists what the kernel has; `landlock` must be in it. In a container the host's kernel counts, and the container's seccomp profile must let `landlock_create_ruleset`, `landlock_add_rule`, `landlock_restrict_self` and `seccomp` through. Where the reason names seccomp's user notification, turn off the container manager's interception of system calls for this container, or build in another one.
- Move a project out of the home directory's top level into a directory of its own.
- Give the build a target directory of its own, `target` in the project as cargo has it or one that nothing else is in.
- Leave `rpath` out of the profiles in `Cargo.toml`, and `-C rpath` out of `RUSTFLAGS`.
- Write flags into `RUSTFLAGS` themselves instead of `@file`. If you set no such flag, a build script did (`cargo::rustc-cfg=@...`), which no honest one has a reason for: read the `build.rs` of the crate that did not compile.

[All error codes](README.md)
"#),
    (5053, r#"# GIONG-E5053: the dashboard's port is in use

Raised by the `giong` command (giong-cli): `giong dashboard`. In JSON output: `"code": "GIONG-E5053"`.

## What happened

`giong dashboard` serves its page on `127.0.0.1:7700` or the first free port of the nine after it (or on `--port` exactly), and something else already listens there: most often other dashboards, opened by `giong dashboard` or `giong dev --ui` in other terminals. (`giong dev --ui` also tries the nine ports after 7700 before giving up, and prints the one it took.)

## How to fix it

- Open the dashboard that is already running, at the address it printed (`http://127.0.0.1:7700/#t=...`: the token is part of it).
- Or pick another port: `giong dashboard --port 7710`.
- To see what holds the port: `lsof -i :7700` (macOS, Linux) or `ss -ltnp 'sport = :7700'` (Linux).

[All error codes](README.md)
"#),
    (5054, r#"# GIONG-E5054: the dashboard could not do what the page asked

Raised by the `giong` command (giong-cli): `giong dashboard` and `giong dev --ui`, in the answers the dashboard page shows. In JSON: `"code": "GIONG-E5054"`.

## What happened

The dashboard page asked the `giong` command for something it could not do: the service's log could not be read (permissions), saving a recorded request as a case could not run `giong record save`, or the dashboard failed while answering (a bug: the terminal running the dashboard shows the panic). It also stops with this code when it cannot listen at all for a reason other than a taken port.

## How to fix it

- Check that the log `giong dev` writes (`.giong/dev.log`) can be read by you.
- Run the step by hand to see its full report: `giong record save <number> --name <name>` (numbers from `giong record list`).
- If the terminal shows a panic, report it with that text: it is a bug in the dashboard, not in your service.

[All error codes](README.md)
"#),
    (5055, r#"# GIONG-E5055: a worker of the service is stuck in one task

Raised by the `giong` command (giong-cli): `giong top`, `giong dev status` and the dashboard; and `giong routes` and `giong openapi`, when no worker can answer. In JSON output: `"code": "GIONG-E5055"`.

## What happened

giong-mcp saw a worker that is awake but has not moved on for a while: one task's poll has not returned. giong runs many tasks on each worker thread, so every other task on that worker (other requests, timers, pool connections) waits. The finding names the line that spawned the task; in a giong-http or giong-web service that is giong-http's connection task, which runs the request handlers.

## How to fix it

- `giong check` names the blocking calls it knows by file and line (`GIONG-E5006`).
- Look for a blocking call in the code the task runs: `std::fs`, `std::thread::sleep`, `std::net`, a blocking client, a `Mutex` held long, or a loop that computes without `.await`.
- Use the giong equivalent (`giong::fs`, `giong::time::sleep`, `giong::net`, giong's database and HTTP clients), run a blocking call with `giong::spawn_blocking(f).await` and a computation with `giong::spawn_compute(f).await`, or let other tasks run with `giong::yield_now().await` inside long loops.
- `giong top --profile 2000` shows where the workers spend their time.

[All error codes](README.md)
"#),
    (5056, r#"# GIONG-E5056: the service reports a warning

Raised by the `giong` command (giong-cli): `giong top` and the dashboard. In JSON output: `"code": "GIONG-E5056"`.

## What happened

giong-mcp's `overview` listed a warning other than a stuck worker: workers that fell back to the epoll driver because io_uring is blocked, or a process close to its open-files limit. The detail is the warning's text.

## How to fix it

- Read the detail. For epoll: see [GIONG-E0001](E0001.md) and `giong doctor`. For open files: raise the limit (`ulimit -n`, `LimitNOFILE=` in a systemd unit, or the container's `nofile` ulimit) or find the leak (`giong top` lists tasks by spawn line).

[All error codes](README.md)
"#),
    (5057, r#"# GIONG-E5057: no running service to ask

Raised by the `giong` command (giong-cli): `giong routes`, `giong openapi`, `giong top`, `giong dashboard`, `giong dev wait` and `giong dev restart`. In JSON output: `"code": "GIONG-E5057"`.

## What happened

The command reads a running service through its giong-mcp server, and found none to ask: no `--mcp` flag, no `GIONG_MCP` in the environment, and no `giong dev` serving the project in the current directory (`.giong/dev.json`).

`giong dev` can run and still have no service to ask: its last build failed, or no build serves yet. The message says which, and `giong dev status` shows the errors. Or `GIONG_MCP` is set for the service, in `.env` or where `giong dev` was started: its giong-mcp then listens there, and not on the socket that `giong dev` gives a service and these commands find.

`giong dev wait` waits for the build of `giong dev` and found no `giong dev` running in the project, or it stopped while waiting. `giong dev restart` has the service of `giong dev` started again, and says the same when there is none.

## How to fix it

- For `giong dev wait`: start `giong dev --background` in the project, then wait. For `giong dev restart`: start it the same way, which is all there is to do.
- When `giong dev` runs and its build failed: fix the code and save, run `giong dev wait`, then ask again.
- When `GIONG_MCP` is set for the service: pass that address with `--mcp`, with the service's `GIONG_MCP_TOKEN`, or take `GIONG_MCP` out of `.env`.
- Start the service with `giong dev` in the project and run the command from the same project.
- Or run the service with `GIONG_MCP=127.0.0.1:7777` and `GIONG_MCP_TOKEN` set (16 characters or more), keep `let _mcp = giong_mcp::start_from_env(&handle);` alive in it, and pass `--mcp 127.0.0.1:7777` with the same `GIONG_MCP_TOKEN`.
- A service listening on a Unix socket: `--mcp unix:/path/to/mcp.sock` (no token needed).

[All error codes](README.md)
"#),
    (5058, r#"# GIONG-E5058: the service's giong-mcp lacks a tool

Raised by the `giong` command (giong-cli): `giong routes`, `giong openapi` and `giong dashboard`. In JSON output: `"code": "GIONG-E5058"`.

## What happened

The service's giong-mcp answered, but has no tool the command needs. The `routes` tool is there only when giong-mcp is built with its `web` feature, and only from giong-mcp 1.5.

## How to fix it

- Turn on the feature in the service's `Cargo.toml`: `giong-mcp = { version = "1.6", features = ["web"] }` (the release your other giong crates are on; the tool came in 1.5), with a giong-web as new as giong-mcp (giong-web hands its routes to giong-mcp through giong, and an older giong-web hands none), and rebuild.
- `giong routes` and `giong openapi` list giong-web's routes: a gRPC service (the `grpc` template) has none, and its methods are listed by gRPC reflection instead.
- Use a giong-mcp of the same version as the `giong` command (`giong --version`).

[All error codes](README.md)
"#),
    (5059, r#"# GIONG-E5059: the service's giong-mcp refused a call

Raised by the `giong` command (giong-cli): `giong routes`, `giong openapi`, `giong top` and `giong dashboard`. In JSON output: `"code": "GIONG-E5059"`.

## What happened

The service's giong-mcp answered the call with an error, or with an answer this command cannot read. The message says which: a refused argument, a worker that did not answer, or an answer of another version.

## How to fix it

- Read the message: a worker that does not answer is stuck (`giong top` shows which and in which task).
- Use giong-mcp and the `giong` command of the same version.

[All error codes](README.md)
"#),
    (5060, r#"# GIONG-E5060: the service to measure cannot be reached

Raised by the `giong` command (giong-cli): `giong bench`. In JSON output: `"code": "GIONG-E5060"`.

## What happened

`giong bench` could not measure the service: the URL is not a plain `http://` URL, its host does not resolve, nothing answers there, the service it started did not listen on the address in `LISTEN` in time or answers no HTTP/1.1 request, or the service exited during a round. A project without giong-web in which no source file reads `LISTEN`, such as a queue of jobs, is refused before it is built, unless it depends by path on a crate outside the workspace, which may read it, or `--path` names a path it answers. The message names which, with the last lines of the service's log (`.giong/bench/service.log`).

## How to fix it

- Give a URL like `http://127.0.0.1:8080/`. HTTPS is not measured: start the service without `TLS_CERT` and `TLS_KEY` for the benchmark.
- When `giong bench` starts the service, the service must listen on the address in `LISTEN` (services made by `giong new` do). Otherwise start it yourself and give its URL: `giong bench http://127.0.0.1:8080/`. One that listens there although no source file of the project says so is measured with `--path`: `giong bench --path /health`.
- If the service exited, read `.giong/bench/service.log`: a missing `DATABASE_URL` (`giong env check`) or a panic is the usual cause.

[All error codes](README.md)
"#),
    (5061, r#"# GIONG-E5061: the build to compare against cannot be made

Raised by the `giong` command (giong-cli): `giong bench --against`. In JSON output: `"code": "GIONG-E5061"`.

## What happened

`--against <ref>` names a git commit, branch or tag to build and measure next to the working tree. The project is not in a git repository, the ref does not name a commit, `git worktree add` failed, or that commit does not build in release mode.

## How to fix it

- Check the ref: `git rev-parse --verify <ref>` must print a commit. Fetch it first if it is a remote branch (`git fetch origin main`, then `--against origin/main`).
- If the older commit does not build, pick a later one, or build it by hand to see why (the message has cargo's first error).

[All error codes](README.md)
"#),
    (5062, r#"# GIONG-E5062: the load generator fell behind its schedule

Raised by the `giong` command (giong-cli): `giong bench` with a fixed rate. In JSON output: `"code": "GIONG-E5062"`.

## What happened

With a fixed rate, every request has a time it is due, and its latency counts from then, so a service that stalls is charged for every request that waited (no coordinated omission). Here the load generator itself woke late: at the 99th percentile it sent requests more than a millisecond after they were due, because the machine is busy (the service and the generator share its cores) or the rate needs more threads than the machine runs well. Those latencies include the generator's own delay.

## How to fix it

- Lower `--rate` or `--conns`, close other programs, or run the generator on another machine against the service's URL.
- On Linux, a machine without frequency scaling or other load gives steadier numbers; numbers that matter come from the benchmark lab (`bench/lab`), not a laptop.

[All error codes](README.md)
"#),
    (5063, r#"# GIONG-E5063: requests failed during the benchmark

Raised by the `giong` command (giong-cli): `giong bench`. In JSON output: `"code": "GIONG-E5063"`.

## What happened

Some requests got no answer (the connection was refused, reset or timed out) or got an error status (4xx or 5xx). Their count is in the report; latencies of answered requests are still reported, but a service that fails fast looks faster than it is. More than 1% failed is an error; fewer is a warning. Before any load, `giong bench` sends the request by itself, and stops when the service refuses it five times in a row (a 404 for a path it has no route for): the load would measure how fast it says no. Without a URL or `--path` it measures `/health`, or `/` where that does not answer with success (2xx). When neither does, this code says so, and a route that nobody named gets no request, because it may call somebody else's service. It names the GET routes to choose from with `--path` where the service's giong-mcp lists them (not on Windows).

## How to fix it

- Check the path and method: `giong bench --path /health` for a route that exists (`giong routes` lists them), `--method POST --data '{...}'` for one that needs a body.
- `giong bench` cannot call a gRPC service, which answers 415 to its requests: use a gRPC load generator, such as ghz. A project that serves with giong-grpc and has no giong-web is refused before it is built, unless `--path` names a path that answers plain HTTP.
- Read the service's log (`.giong/bench/service.log` when `giong bench` started it): a pool too small for `--conns`, a database that is not up, or a timeout shorter than the service's work (`--timeout`).

[All error codes](README.md)
"#),
    (5064, r#"# GIONG-E5064: the change is slower than the build it is compared with

Raised by the `giong` command (giong-cli): `giong bench --against <ref> --max-regression <percent>`. In JSON output: `"code": "GIONG-E5064"`.

## What happened

In every round the working tree was slower than the build of `<ref>` (99th percentile latency at a fixed rate, or requests per second with `--rate max`), and the median difference is larger than `--max-regression`. Rounds alternate between the two builds, so a slow machine affects both. With 5 rounds a build (the default), two identical builds would separate in every round by chance less than 1% of the time; `--max-regression` needs at least 3 rounds a build (10%).

## How to fix it

- Profile the change: `giong top --profile` on the running service shows where the time goes.
- If the slowdown is expected (more work per request), raise `--max-regression` for this comparison and say why in the pull request.

[All error codes](README.md)
"#),
    (5065, r#"# GIONG-E5065: no recorded requests to use

Raised by the `giong` command (giong-cli): `giong record list`, `giong record save` and `giong record replay`. In JSON output: `"code": "GIONG-E5065"`.

## What happened

`giong record` reads the `exchange` lines that giong-web's `Record` middleware writes, one per answered request, from the service's log (by default the log `giong dev` keeps in `.giong/dev.log`), or replays case files from `tests/recorded/`. There was nothing to read: no log (giong dev is not running in this project and no `--from` was given), a log without any `exchange` line (the service does not record), or no case file to replay.

## How to fix it

- Add the middleware to the router, for example only when `GIONG_RECORD` is set, and put it after `RequestId` so lines carry the request id:

  ```rust
  if std::env::var_os("GIONG_RECORD").is_some() {
      router = router.layer(Record::new(Sink::Stdout));
  }
  ```

- Run the service with `giong dev` (it keeps the service's output in `.giong/dev.log`) and send it some requests, then `giong record list`.
- Or point at another log: `giong record list --from service.log` (`--from -` reads standard input).
- To replay, save cases first: `giong record save 3-7 --name users` writes `tests/recorded/users.json`.

[All error codes](README.md)
"#),
    (5066, r#"# GIONG-E5066: a recorded case answers differently

Raised by the `giong` command (giong-cli): `giong record replay`. In JSON output: `"code": "GIONG-E5066"`. The finding points at the case in its file.

## What happened

A case's request was sent to the running service and the answer did not match what the case expects: the status, the `Content-Type` or `Location` header, or the body. The finding lists the first differences, each with the place in the body (`body.users[0].name: expected "ada", got "bob"`). When the status differs and the answer is a giong-web problem+json, its code and title are shown too.

A case that fails still keeps the values it captured (`{{capture:NAME}}`) from fields that were there; a field that is missing captures nothing, and later cases that use it fail with GIONG-E5068.

## How to fix it

- If the service changed on purpose, save the case again from a new recording (`giong record save <number> --name <name> --force`), or edit the expectation in the file: it is plain JSON.
- If a value changes on every run and the case has it literally, replace it with a placeholder: `{{any}}`, `{{string}}`, `{{number}}`, `{{uuid}}`, `{{time}}`, `{{hex}}`, or `{{capture:NAME}}` to remember it for later cases (used as `{{NAME}}`).
- Replay against a fresh service: a case that creates something expects the state it was recorded in (an empty table, a free email address).
- If neither applies, the service has a regression: the differences say where.

[All error codes](README.md)
"#),
    (5067, r#"# GIONG-E5067: a recording cannot be read or used

Raised by the `giong` command (giong-cli): `giong record list`, `giong record save` and `giong record replay`. In JSON output: `"code": "GIONG-E5067"`.

## What happened

One of these:

- A case file is not valid: not JSON, not in the format this `giong` reads (`"giong_record": 1`), or a case lacks `name`, `request.method`, a `request.path` starting with `/` or an `expect.status`, or has two bodies. The finding names the case.
- A line of the log says it is an exchange but cannot be read (cut short, or changed by hand).
- An exchange cannot become a case: its request body was streamed (`Router::stream_bodies`) or cut at `Record::max_body`, so the request cannot be sent again. Its answer may also be compressed, cut or streamed: then the case is saved but its body is marked `body_unchecked`.
- A case's request is not valid HTTP (a method with spaces, a path with a line break).

## How to fix it

- Fix the file; its format, in short:

  ```json
  {"giong_record": 1, "cases": [{
    "name": "post_users_201",
    "request": {"method": "POST", "path": "/users", "query": null,
                "headers": [["content-type", "application/json"]], "body_json": {"name": "ada"}},
    "expect": {"status": 201, "headers": {"content-type": "application/json"},
               "body_json": {"id": "{{capture:user_id}}", "name": "ada"}}}]}
  ```

  A body is one of `body` (text), `body_json`, `body_base64`, or in `expect` only `body_unchecked` (a reason).
- Record large bodies whole: `Record::new(sink).max_body(128 * 1024)`.
- To check answer bodies, put `Record` inside `Compression` (add `Record` after it), so it sees bodies before they are compressed.

[All error codes](README.md)
"#),
    (5068, r#"# GIONG-E5068: a recorded case needs a value that is not set

Raised by the `giong` command (giong-cli): `giong record replay`. In JSON output: `"code": "GIONG-E5068"`. The finding points at the case in its file.

## What happened

A case's request has a placeholder with no value yet, so it was not sent:

- `{{env:GIONG_RECORD_AUTHORIZATION}}` (or another `GIONG_RECORD_*` variable): the header was redacted when recorded (`Authorization`, `Cookie`, API keys), and the environment variable that gives it is not set.
- `{{NAME}}`: the value is captured by an earlier case's answer (`{{capture:NAME}}`), and that answer did not have the field (or the case does not exist in this file).
- `{{uuid}}`, `{{any}}` and the other class placeholders match answers; a request needs a real value there.

## How to fix it

- Set the variable for the replay: `GIONG_RECORD_AUTHORIZATION='Bearer <token>' giong record replay`. In CI, take it from a secret.
- Fix the earlier case first (its GIONG-E5066 finding names the missing field); cases run in file order and share captured values within one file.
- Replace a class placeholder in a request with a value.

[All error codes](README.md)
"#),
    (5069, r#"# GIONG-E5069: the service to replay against does not answer

Raised by the `giong` command (giong-cli): `giong record replay`. In JSON output: `"code": "GIONG-E5069"`.

## What happened

`giong record replay` sends each case's request to the service over plain HTTP. Nothing answered at the address it used, the connection broke, the answer was not HTTP/1.1, or no whole answer came within the timeout (`--timeout-ms`, default 10000). The replay stops there, since every later case would fail the same way. The address is `--base-url`, else the first address `giong dev` listens on, else `http://127.0.0.1:8080`.

## How to fix it

- Start the service: `giong dev` in the project, then replay from the same project.
- Give the address it listens on: `giong record replay --base-url http://127.0.0.1:3000`. HTTPS is not supported: replay against a plain-HTTP listener of the service in development.
- A handler that takes longer than the timeout: raise `--timeout-ms`, or find out why it is slow (`giong top`).

[All error codes](README.md)
"#),
    (5070, r#"# GIONG-E5070: the service cannot be built for Linux here

Raised by the `giong` command (giong-cli): `giong image`. In JSON output: `"code": "GIONG-E5070"`.

## What happened

An image runs a Linux binary. On Linux, `giong image` builds for this machine, statically with musl when the `x86_64-unknown-linux-musl` (or `aarch64-unknown-linux-musl`) target is installed, otherwise against glibc with this machine's libraries copied in. On macOS and Windows it needs a musl target and `cargo zigbuild` to cross-build. Here neither works, or the build is not a Linux ELF binary.

## How to fix it

- On Linux: nothing is needed; for a smaller, fully static image, `rustup target add x86_64-unknown-linux-musl`.
- On macOS or Windows: `rustup target add x86_64-unknown-linux-musl` (or `aarch64-unknown-linux-musl` for ARM servers) and `cargo install cargo-zigbuild` (it needs Zig: `brew install zig` or `winget install zig.zig`).
- Give the target yourself with `--target <triple>` when the server's architecture differs from this machine's.

[All error codes](README.md)
"#),
    (5071, r#"# GIONG-E5071: the shared libraries of the binary cannot be found

Raised by the `giong` command (giong-cli): `giong image`. In JSON output: `"code": "GIONG-E5071"`.

## What happened

The binary is linked against glibc, so the image needs the libraries it loads (`libc.so.6`, `libgcc_s.so.1`, the dynamic loader). `giong image` asks `ldd` for them and copies them from this machine; `ldd` is missing, failed, or names a library that is not installed.

## How to fix it

- Build statically instead: `rustup target add x86_64-unknown-linux-musl`, then run `giong image` again (it picks the musl target by itself).
- Install the missing library with the system's package manager, or run `ldd` on the binary to see what it lacks.

[All error codes](README.md)
"#),
    (5072, r#"# GIONG-E5072: no CA certificates to put in the image

Raised by the `giong` command (giong-cli): `giong image`. In JSON output: `"code": "GIONG-E5072"`.

## What happened

The image carries the CA certificates of this machine (`/etc/ssl/certs/ca-certificates.crt` or the other usual places), so the service can check the certificates of HTTPS servers, databases and APIs it calls. None was found, so the image has none: outgoing TLS connections will fail to verify. A service that makes no outgoing TLS connection does not need them.

## How to fix it

- Install the CA bundle (`ca-certificates` on Debian, Ubuntu and Alpine; `ca-certificates` or `openssl` on macOS through Homebrew), or point `SSL_CERT_FILE` at a PEM bundle before running `giong image`.

[All error codes](README.md)
"#),
    (5073, r#"# GIONG-E5073: a file to add to the image is not usable

Raised by the `giong` command (giong-cli): `giong image --add`. In JSON output: `"code": "GIONG-E5073"`.

## What happened

`--add` takes paths inside the project (comma-separated, such as `static,migrations`), copied under `/app` in the image with the same relative path. This one does not exist, is outside the project (absolute or with `..`), or cannot be read.

## How to fix it

- Give a path relative to the project root that exists: `giong image --add static,migrations`.
- Files the service needs at run time go under `/app`, its working directory; read them with a relative path (`static/index.html`).

[All error codes](README.md)
"#),
    (5074, r#"# GIONG-E5074: the image could not be loaded into Docker or Podman

Raised by the `giong` command (giong-cli): `giong image --load`. In JSON output: `"code": "GIONG-E5074"`.

## What happened

`--load` hands the image file to `docker load` or `podman load` (`GIONG_CONTAINER_RUNTIME` chooses), so it can be run right away. Neither answers, or the load failed; the image file itself was written and is still usable.

## How to fix it

- Start Docker or Podman, or load the file yourself: `docker load -i <file>` (Docker 25 or newer reads OCI archives), `podman load -i <file>`.
- Leave out `--load` to only write the file, and push it with `giong image --push` or `skopeo copy oci-archive:<file> docker://<ref>`.

[All error codes](README.md)
"#),
    (5075, r#"# GIONG-E5075: the image could not be pushed to the registry

Raised by the `giong` command (giong-cli): `giong image --push <ref>`. In JSON output: `"code": "GIONG-E5075"`.

## What happened

`--push` sends the image with the first tool found: `skopeo`, `crane`, then `docker` or `podman` (load, tag, push). None is installed, the registry refused the login, or the reference names a repository the account cannot write to. The image file was written and is still usable.

## How to fix it

- Log in first: `docker login ghcr.io` (crane and skopeo read the same credentials), or `skopeo login`.
- Check the reference: `ghcr.io/<owner>/<name>:<tag>`, with a repository the account can push to.

[All error codes](README.md)
"#),
    (5076, r#"# GIONG-E5076: the image name or tag is not valid

Raised by the `giong` command (giong-cli): `giong image --tag` and `--push`. In JSON output: `"code": "GIONG-E5076"`.

## What happened

An image reference is `[registry/]name[:tag]`: the name in lower case (letters, digits, and `.`, `_`, `-` between them, `/` between parts), the tag up to 128 letters, digits, `_`, `.` and `-`, not starting with `.` or `-`. By default the name is the package's and the tag its version.

## How to fix it

- Write `--tag myservice:1.2.0` or `--push ghcr.io/owner/myservice:1.2.0`.
- Upper-case letters are not allowed in the name: `MyService` becomes `myservice`.

[All error codes](README.md)
"#),
    (5077, r#"# GIONG-E5077: the service measured is a debug build

Raised by the `giong` command (giong-cli): `giong bench <url>`. In JSON output: `"code": "GIONG-E5077"`.

## What happened

The URL is that of a service `giong dev` runs, and `giong dev` runs debug builds, because they compile faster. A debug build answers fewer requests than the release build that will serve in production, and how many fewer depends on the service: it is compiled without optimisation. The numbers are still reported, and compare with nothing but another debug build.

## How to fix it

- `giong bench` without a URL, in the project: it builds the service in release mode, starts it by itself and measures that.
- Or restart the runner with `giong dev --release` and measure the URL again.

[All error codes](README.md)
"#),
    (5078, r#"# GIONG-E5078: files are not formatted as cargo fmt writes them

Raised by the `giong` command (giong-cli): `giong check`, `giong fix`. In JSON output: `"code": "GIONG-E5078"`.

## What happened

`cargo fmt --check` would fail: some files differ from what rustfmt writes. The CI workflow that `giong new` writes begins with that command, so the change would be refused there although it compiles. There is one finding for the whole project, with the first files' names; the JSON output has all of them under `unformatted`.

It is a warning, so `giong check` still exits with 0. A project in which more than ten files and more than half of all differ is written in a style of its own, or for another rustfmt than the one here: a stable one leaves out the options in `rustfmt.toml` that need nightly. `giong fix` does not format such a project, whichever of its packages are chosen, and says so with this code. The finding of `giong check` is only a remark then, unless the project's CI, a hook or a Makefile runs `cargo fmt --check` or `rustfmt --check`.

Nothing is said when rustfmt is not installed (`rustup component add rustfmt`).

## How to fix it

- `cargo fmt`, or `giong fix`, which formats the code after its other fixes (`giong fix --dry-run` shows what would change).
- When most of the project differs, only `cargo fmt` formats it, best in a commit of its own. Where the CI checks the formatting, use the toolchain and the options of that check.
- When a file outside the project differs (a module with `#[path]` can name one), only `cargo fmt` formats: `giong fix` writes nothing outside the project.
- To keep a style of your own, put `disable_all_formatting = true` in `rustfmt.toml`: neither `giong check` nor `cargo fmt` looks at the code then. Remove `cargo fmt --check` from the CI if it is there.

[All error codes](README.md)
"#),
    (5080, r#"# GIONG-E5080: the project has changes that are not committed

Raised by the `giong` command (giong-cli): `giong fix`. In JSON output: `"code": "GIONG-E5080"`.

## What happened

`giong fix` edits source files, and the project's git repository has changes that are not committed: changed files, files git does not track, or no commit at all (a repository fresh from `git init`, as `giong new` leaves it). Mixing its edits with yours would make them hard to tell apart or undo, and git could not restore a file it never saw, so nothing was changed.

## How to fix it

- Commit or stash your changes first (in a new project, make its first commit: `git add -A && git commit -m init`), then run `giong fix`.
- Or pass `--allow-dirty` to apply the fixes on top of them; `--dry-run` shows the edits first.

[All error codes](README.md)
"#),
    (5081, r#"# GIONG-E5081: cargo could not apply its fixes

Raised by the `giong` command (giong-cli): `giong fix`. In JSON output: `"code": "GIONG-E5081"`.

## What happened

`giong fix` builds the project with `cargo clippy` (or `cargo check`) to read the compiler's and clippy's machine-applicable suggestions, and the build failed: usually because the code does not compile. The suggestions of a build that fails are guesses (an error's suggestion can turn every `//!` into `//`), so nothing was changed, the fixes of giong's own checks included. When a round of fixes made code that compiled fail to build, those fixes were taken back.

As a warning, it says that the fixes were applied and the code was not formatted: `cargo fmt` could not write a file, or would also write one outside the project (a module with `#[path]` can name one), where `giong fix` writes nothing.

## How to fix it

- Run `giong check` to see the first error, fix it by hand, then run `giong fix` again.
- The message carries the first line cargo printed.
- For the warning, run `cargo fmt` yourself: it says why it fails, and formats the files outside the project too.

[All error codes](README.md)
"#),
    (5082, r#"# GIONG-E5082: a fix no longer matches the code

Raised by the `giong` command (giong-cli): `giong fix`. In JSON output: `"code": "GIONG-E5082"`.

## What happened

A fix found by `giong check` names bytes of a file that no longer hold the code it was found in (the file changed after the check), or two fixes change the same code. That fix was not applied; the others were.

With the build sandbox on (`--sandbox`, `GIONG_BUILD_SANDBOX=1`, or `build-sandbox = true` in `Cargo.toml`) there is a second cause, and the finding says so: the suggestion is the compiler's, and procedural macros of crates that are not yours ran in that compiler. A macro can write what looks like a suggestion of the compiler, and `giong fix` would put it into your source, where it stays. The finding shows the change instead.

## How to fix it

- Run `giong fix` again: it checks the code afresh first.
- If it repeats, apply the fix by hand from `giong check`'s message.
- When macros are the cause: read the change in the finding, and make it by hand if it is right. `giong fix --no-sandbox` applies all of them; those macros then also run without a sandbox.

[All error codes](README.md)
"#),
    (5083, r#"# GIONG-E5083: a test failed

Raised by the `giong` command (giong-cli): `giong test`. In JSON output: `"code": "GIONG-E5083"`.

## What happened

A test failed. `giong test` runs the suite on the default driver (io_uring on Linux when the kernel allows it), then again with `GIONG_DRIVER=epoll`, because containers with Docker's default seccomp profile get epoll. The finding names the test, the driver it failed on and what it printed.

## How to fix it

- Run that one test with its output, with `.env` as `giong test` gives it: `giong test --quick -- <name> -- --nocapture` (add `GIONG_DRIVER=epoll` in front when it failed only on epoll). The finding's `file` and `line` are where it panicked.
- A test that fails only on one driver often reads one message with one `recv()`. TCP keeps no message boundaries: read until the whole message is in (`read_exact`, or a framed reader).
- A test that needs a database reads `DATABASE_URL` or `REDIS_URL`. `giong test` loads them from `.env`; `giong db up` writes them there.

[All error codes](README.md)
"#),
    (5084, r#"# GIONG-E5084: the tests could not run on every driver

Raised by the `giong` command (giong-cli): `giong test`. In JSON output: `"code": "GIONG-E5084"`.

## What happened

`giong test` ran the suite once. On Linux it runs it a second time with `GIONG_DRIVER=epoll`, the driver containers get when io_uring is blocked. The epoll driver exists only on Linux, so on macOS and Windows that second run was left out. This is a note, not an error.

## How to fix it

- Run `giong test` on Linux, or let CI run it there, before you ship to a Linux server or container.
- Projects made by `giong new` already run both drivers in their CI workflow.

[All error codes](README.md)
"#),
    (5085, r#"# GIONG-E5085: cargo-nextest is not installed

Raised by the `giong` command (giong-cli): `giong test --nextest`. In JSON output: `"code": "GIONG-E5085"`.

## What happened

`--nextest` runs the suite with `cargo nextest run`, but `cargo nextest --version` did not work, so cargo-nextest is not installed for this toolchain.

## How to fix it

- Install it: `cargo install cargo-nextest --locked`.
- Or leave out `--nextest`: `giong test` then runs `cargo test`.

[All error codes](README.md)
"#),
    (5086, r#"# GIONG-E5086: the tests took longer than the time limit

Raised by the `giong` command (giong-cli): `giong test`. In JSON output: `"code": "GIONG-E5086"`.

## What happened

A run of the suite went on longer than `--timeout` seconds (1800 by default), so `giong test` stopped cargo and every test process it had started. The finding names the tests libtest reported as running for over 60 seconds. A test that waits for a reply, a lock or a message that never comes runs for ever.

With [the build sandbox](../design/build-sandbox.md) on, the tests are built before the first run, and that counts to its time. When the limit is reached while they are built, the finding says so.

## How to fix it

- Run the named test alone: `cargo test <name> -- --nocapture`, and see where it waits.
- Give every wait for another party a deadline: `giong::time::timeout(duration, fut)`. A test then fails with the reason instead of hanging.
- For a suite that is slow rather than stuck, raise the limit: `giong test --timeout 3600`, or `--timeout 0` for none. The same goes for a first build that has much to compile.

[All error codes](README.md)
"#),
    (5087, r#"# GIONG-E5087: git init failed in the new project

Raised by the `giong` command (giong-cli): `giong new`. In JSON output: `"code": "GIONG-E5087"`.

## What happened

`giong new` wrote every file of the project, then ran `git init` in it, and that failed (the message says why: often git is not installed, or the directory is inside a repository that git refuses to nest in). The project itself is complete. This is a warning.

## How to fix it

- Install git and run `git init` in the project, or leave it out: `giong new --no-git`.
- `giong fix` refuses to run on changes that are not committed, so a project without git needs `giong fix --allow-dirty`.

[All error codes](README.md)
"#),
    (5088, r#"# GIONG-E5088: .env sets a cargo or rustc setting

Raised by the `giong` command (giong-cli): `giong test`. In JSON output: `"code": "GIONG-E5088"`.

## What happened

`.env` holds the service's configuration (`DATABASE_URL`, `REDIS_URL`, ...), and `giong test` gives its variables to the tests. A variable that changes how cargo or rustc build (`RUSTFLAGS`, `RUSTDOCFLAGS`, anything starting with `CARGO`, `RUSTC` or `RUSTUP_`, `GIONG_BUILD_SANDBOX`, and `RUSTDOC` in the [build sandbox](E5089.md), which has a program of its own around rustdoc) would change the build of the tests, and only under `giong test`, so it was left out.

## How to fix it

- Put build settings where cargo reads them for every command: `.cargo/config.toml` (`[build] rustflags = [...]`, `[build] target-dir = "..."`), or the shell.
- Whether builds run in the build sandbox is for a flag, the shell or a line of `Cargo.toml` to say: `build-sandbox = true` under `[package.metadata.giong]`, or `GIONG_BUILD_SANDBOX=1` in the shell.
- Delete the variable from `.env`.

[All error codes](README.md)
"#),
    (5089, r#"# GIONG-E5089: the build sandbox refused what a crate did at build time

Raised by the `giong` command (giong-cli) and printed inside cargo's own output, only when the build sandbox is on: by `--sandbox`, by `GIONG_BUILD_SANDBOX=1`, or by `build-sandbox = true` in the project's `Cargo.toml`, which `giong new` writes on Linux. In JSON output: `"code": "GIONG-E5089"`. An error: the build stops, and the command exits with 1, or with 2 where it could not do its job without the build (`giong fix`, `bench`, `image`).

## What happened

A build runs code of your dependencies: their build scripts (`build.rs`) and their procedural macros, which run inside the compiler. With the sandbox on, that code has no network, sees neither your home directory nor the `.env` files of your project nor variables that look like secrets, and writes only its own output.

The crate the finding names asked for something else. Each line under it is one thing the sandbox refused, such as `connecting to 203.0.113.7:80`, `looking up a host on the network` (for a download, mostly), `reading /home/you/.ssh/id_ed25519`, `running a program it had made`, or `writing to` another crate's output. None of it took place.

Some lines are not about what is in a file:

| The line begins with | What the crate tried |
|---|---|
| `making`, `removing`, `renaming`, `linking to` | to make or remove a file, a directory or a link, or to give a file another name, where it may only read |
| `changing the mode of`, `the owner of`, `the times of`, `the attributes of`, `the flags of`, `the length of` | `chmod`, `chown`, `touch`, `setfacl` or `setfattr`, `chattr`, `truncate`, on a file that is not its own. An access list opens a file to others as a mode does, and by a source's time cargo decides what to build again |
| `reading the attributes of` | extended attributes of a file that it may not read. `ls -l` does this too, so it does not fail a build |
| `changing the priority or the limits of` | of a process that the build did not start, or (`another process`) the limits of one that it did: a program may set its own only |
| `typing into the terminal` | commands for the shell that you go back to after the build |
| `reading the variable ...`, `reading a variable, maybe one of those that it does not get` | the program ended over an environment variable that giong keeps from it, since it looks like a secret (below). The second is said when the program did not name the variable: one of the list, or one that is set nowhere |
| `asking ... for something else than data (ioctl ...)` | a request to a device or a file system that giong does not know as harmless |
| `a system call that this giong does not know` | a call of a kernel newer than this giong. The program was told that the kernel does not have it, and most programs then do without |
| `running a 32-bit program` | to start one that is made for 32-bit processors. Each of its system calls is refused, so it ends at once |

Which variables are kept from it: those that lead to your session (`SSH_AUTH_SOCK`, `DOCKER_HOST`, `KUBECONFIG`, `XDG_...` and others), and those that may hold a secret. That is judged by a word in the name (`TOKEN`, `SECRET`, `PASSWORD`, `PASS`, `CREDENTIALS`, `AUTH`, `JWT`, `DSN` and others, or `KEY` after a word such as `API` or `ACCESS`; `..._PWD` when it is not a directory), or by the value: a URL with a password in it, a well-known kind of token, or a connection string or header with one in it (`password=...`, `authorization: basic ...`).

There are two kinds, told apart by the title:

- *asked for what no build needs*: the build fails even when the crate hid the refusal and ended well. This is what a hijacked crate looks like: on 2026-08-20, arrayref 0.3.10 and two other crates were published with a dependency whose build script fetched a program from a raw address, ran it and read the browser's saved logins.
- *failed after the sandbox refused something it asked for*: the build script or the compiler failed by itself, and what was refused may be why (a library in a place the sandbox does not know, or a variable that it does not get, say).

The crates of your own project get the same sandbox. They, and the macros they use, may also read the project (but no `.env` in it, nor a file of it that a `.env` is a link to) and ask git about it, with the settings in `/etc/gitconfig` and without those in your home directory. The project is the whole git repository that the workspace is in, or the workspace where there is none or where your home directory is in the repository too; the same goes for a path dependency, if its `Cargo.toml` is in git there, and any other gets its own directory. One of these files that is committed just as it is can be read, since `.git` has it. giong asks git about both, so it needs `git` in the `PATH`.

`an example in the documentation of ...` is your own code: rustdoc compiles and runs the examples in one go, so they are in the sandbox too, unlike the other tests.

For a procedural macro, the crate is found from the code on the compiler's stack at the moment of the call, so its name is the library's (`evil_macro` for `evil-macro`).

`writing cargo's message ... in cargo's place` is different: code in a compiler printed a line that looks like one of cargo's own messages, such as the one that says which program was built, which `giong dev` starts. Nothing tells which macro wrote it, so the line names all that the crate uses. `the build's output says that the program ... is ...` is the same thing found later: a message named a file that is not where cargo puts the project's programs. giong neither started nor copied it.

## How to fix it

- For a message in cargo's place: read the source of the macros it names, and of the macros that those crates use, starting with what was added or updated last.
- For the first kind: do not build the crate outside the sandbox before you have read its source (`~/.cargo/registry/src/*/<crate>-<version>/`, starting with `build.rs`). Go back to a version you trust with `cargo update <crate> --precise <version>`, or remove the crate, and report it to its registry.
- If it is a crate that is meant to do this, there is no permission for a single crate yet. What to do instead:
  - It downloads something (a prebuilt library, the files of a web page): most such crates take what you have downloaded yourself, by a variable with a path or a feature, which their documentation names. `utoipa-swagger-ui` has the feature `vendored`.
  - It is a macro that asks a database about a query, as `sqlx::query!` does: run `cargo sqlx prepare` and build with `SQLX_OFFLINE=true`. sqlx 0.8 also reads a `.env` beside the `Cargo.toml` then, and ends when it may not, so the file has to have another name or place.
  - It builds a C library with its own `configure` script, which runs small programs that it has just compiled (`running a program it had made`, in the crate's own `out` directory): the allocators `tikv-jemalloc-sys` and `jemalloc-sys` do that. Use the library of your system, where the crate has a feature or a variable for it (for those two `JEMALLOC_OVERRIDE`, with the path of the library).
  - Otherwise build without the sandbox (below).
- For a request or a system call that giong does not know, in a crate you trust: a newer giong may know it. If not, report the number that the line gives.
- For the second kind: the path in the finding says what was missing. Install the library or tool in a system directory (`/usr`, `/opt`), or build without the sandbox.
- For a variable that is no secret and only has a name like one, also in `[env]` of cargo's settings, give it another name. One that is a secret is better read by the program when it starts than built into it.
- For a crate of your own: have its build script do without what the line names, such as by reading a file of the project in place of one in your home directory, by writing generated code to `OUT_DIR` in place of the source tree, or by removing what is in `OUT_DIR` and not that directory itself.
- For a file beside the workspace that is a part of your project: put the whole into one git repository (`git init` at the top will do, as in a container whose image was made without `.git`). For a file outside the directory of a path dependency, in its workspace, say: add that one's `Cargo.toml` to its repository (`git add`, after `git init` where there is none). That is of no use without `git` in the `PATH`, nor where `.git` is a link or was made with `--separate-git-dir`.
- For a file with `(a .env leads to it)` behind its name: `git add` it as it is, or let the `.env` be a file of its own.
- For a file that the project's own crates may read, in a directory with a `.env` in it: it was made or replaced while the build ran. Build again.
- For a file of a very large repository (more than a million names beside the workspace and its packages): directories beside the workspace are closed there. Move the file into the workspace, or build without the sandbox.
- For `running` a program that lies beside a linker, outside the system's directories: only the linker that your settings name is known. Install both in a system directory (`/usr`, `/opt`).
- For `running` a script of the project: start it with its interpreter (`sh tools/gen.sh`), since the project is read and not run.
- For a linker map or another file that flags have the linker or the compiler write (`-Wl,-Map=...`): leave the flag out, or build without the sandbox.
- For `~/.cargo/config.toml`, when a build script of yours or a macro starts cargo: the file has something in it that is called a secret or looks like one, so it stays closed. Tokens belong into `~/.cargo/credentials.toml` (`cargo login` writes them there).
- To build without the sandbox: `--no-sandbox` for one build, `GIONG_BUILD_SANDBOX=0` for this machine, or `build-sandbox = false` in the project's `Cargo.toml` for everyone who works on it. There is no switch for a single crate: every build script and macro of the project then runs with your files, your variables and the network.

## What it says of an earlier build

Nothing. cargo does not run a build script or compile a crate again when nothing changed, so what was built before the sandbox was switched on, or by an editor or a plain `cargo build` in the same target directory, is taken as it is. To have everything built in the sandbox once, run `cargo clean` first.

What the sandbox covers, and what it does not: [docs/design/build-sandbox.md](../design/build-sandbox.md).

[All error codes](README.md)
"#),
    (5090, r#"# GIONG-E5090: a newer giong release is out

Raised by the `giong` command (giong-cli): `giong doctor`. In JSON output: `"code": "GIONG-E5090"`.

## What happened

The project's `Cargo.lock` holds giong crates older than the newest giong release on crates.io. `giong doctor` asks crates.io (through `cargo info giong`, with your cargo configuration) at most once a day and keeps the answer in `~/.giong/cache/releases.json`; `--offline` and `CARGO_NET_OFFLINE=true` skip the question.

Releases within 1.x only add (docs/STABILITY.md), so moving up keeps code that built building. Each release lists its fixes in the CHANGELOG.

## How to fix it

- `giong upgrade --dry-run` shows the edits, `giong upgrade` makes them: every giong version in every `Cargo.toml`, `cargo update`, `cargo check`, and back as it was if a step fails.
- To stay on a release on purpose, pin it (`giong = "=1.4.2"`): the warning stays, as a reminder.

[All error codes](README.md)
"#),
    (5091, r#"# GIONG-E5091: the project's giong crates are on different releases

Raised by the `giong` command (giong-cli): `giong doctor` and `giong upgrade`. In JSON output: `"code": "GIONG-E5091"`.

## What happened

The giong crates are released together, with one version, and meant to be used at one version. This project's `Cargo.lock` has them at different versions (for example `giong 1.5.0` with `giong-web 1.4.2`), or has one of them twice because another dependency asks for an older one. Each crate works with a newer runtime, but the newer crates' fixes and the agent files `giong ai init` writes assume one release.

From `giong upgrade`: after `cargo update`, a giong crate stayed on another version. The files were put back as they were.

## How to fix it

- `giong upgrade` moves every giong crate to one release.
- When a crate is in the lock twice, `cargo tree -i giong-web@1.4.2` (with the crate and version reported) shows which dependency holds the old one: update that dependency.

[All error codes](README.md)
"#),
    (5092, r#"# GIONG-E5092: this giong command is older than the newest release

Raised by the `giong` command (giong-cli): `giong doctor` and `giong upgrade`. In JSON output: `"code": "GIONG-E5092"`.

## What happened

The `giong` command is older than the newest giong release. The command writes templates, agent files and checks for its own release, so an older one does not know what the newer crates offer.

From `giong upgrade`: the command updated itself, and the one started afterwards still reports the old version (another `giong` comes first on the `PATH`).

## How to fix it

- `giong upgrade --self` updates it the way it was installed.
- If it repeats, `which giong` (Windows: `where giong`) shows which binary runs: remove the old one or put the right folder first on the `PATH`.

[All error codes](README.md)
"#),
    (5093, r#"# GIONG-E5093: the version to move to is not a release giong upgrade can move to

Raised by the `giong` command (giong-cli): `giong upgrade`. In JSON output: `"code": "GIONG-E5093"`.

## What happened

`--to` named something giong upgrade does not move to: not a version, a release of another major version, or one older than the project's. Releases within a major version only add, so moving forward within 1.x keeps the code building; moving back or across a major version is not that kind of change.

## How to fix it

- Give a 1.x release at least as new as the project's: `giong upgrade --to 1.5.0`.
- To go back to an older release, restore `Cargo.toml` and `Cargo.lock` from version control.

[All error codes](README.md)
"#),
    (5094, r#"# GIONG-E5094: the project's rust-version is below what the release needs

Raised by the `giong` command (giong-cli): `giong upgrade`. In JSON output: `"code": "GIONG-E5094"`.

## What happened

A package of the project promises to build on an older Rust (`rust-version` in its `Cargo.toml`) than the release it was moving to needs. giong does not raise a project's promise by itself: the people who use the package may rely on it. Nothing was changed: the files were put back as they were.

## How to fix it

- If the package can drop the older Rust, raise its `rust-version` to the version reported, then `giong upgrade` again.
- Otherwise stay on the release you have.

[All error codes](README.md)
"#),
    (5095, r#"# GIONG-E5095: a giong dependency is pinned to a version

Raised by the `giong` command (giong-cli): `giong upgrade`. In JSON output: `"code": "GIONG-E5095"`.

## What happened

A giong requirement names an exact version or a range (`=1.4.2`, `>=1.4, <1.5`) that does not allow the release to move to. A pin is a decision, so giong upgrade does not undo it. Nothing was changed.

## How to fix it

- Change the requirement to the release (`giong = "1.5.0"`) or remove the pin, then `giong upgrade` again.
- To keep the pin, move the rest with `giong upgrade --to` a release the pin allows.

[All error codes](README.md)
"#),
    (5096, r#"# GIONG-E5096: giong upgrade --self could not replace this command

Raised by the `giong` command (giong-cli): `giong upgrade`. In JSON output: `"code": "GIONG-E5096"`.

## What happened

`giong upgrade --self` (or `giong upgrade`, which updates the command before a project that moves past it) replaces the command the way it was installed: from the install script's folder (`~/.giong/bin` or `$GIONG_INSTALL`) with the release's archive, checked against its SHA-256; from `cargo install` with `cargo install giong-cli --locked --version <v>`. A command anywhere else (a package manager, a copy) is not replaced, since giong cannot know what that would break. Or a step failed: the download, the checksum, unpacking, or writing the folder.

## How to fix it

- Update it the way it was installed: `curl -fsSL https://giong.run/install.sh | GIONG_VERSION=<v> sh` (Windows: `install.ps1` with `$env:GIONG_VERSION`), or `cargo install giong-cli --locked --version <v>`.
- For a project, `giong upgrade --to <this command's version>` moves it without updating the command.
- `cargo install` builds outside the [build sandbox](E5052.md), so with `GIONG_BUILD_SANDBOX=1` the update ends in `GIONG-E5052` instead.
- Behind a mirror of the release downloads, set `GIONG_DOWNLOAD_URL`, as for the install script.

[All error codes](README.md)
"#),
    (5097, r#"# GIONG-E5097: the newest giong release could not be looked up

Raised by the `giong` command (giong-cli): `giong upgrade`. In JSON output: `"code": "GIONG-E5097"`.

## What happened

giong upgrade asks crates.io for the newest giong release through `cargo info giong`, which uses your cargo configuration (proxies, credentials). The question failed: no network, `CARGO_NET_OFFLINE=true`, a cargo older than Rust 1.82 (which has no `cargo info`), or a registry mirror that cargo info cannot read.

## How to fix it

- `giong upgrade --offline` moves the project to this command's own release, with cargo offline (the crates must be in cargo's cache).
- `giong upgrade --to 1.5.0` names the release.
- `GIONG_LATEST=1.5.0` tells `giong doctor` and `giong upgrade` which release is the newest, for a mirror or a company that approves releases.
- `rustup update stable` brings a cargo with `cargo info`.

[All error codes](README.md)
"#),
    (5098, r#"# GIONG-E5098: a giong dependency is written in a form giong upgrade cannot edit

Raised by the `giong` command (giong-cli): `giong upgrade` and `giong add`. In JSON output: `"code": "GIONG-E5098"`.

## What happened

giong upgrade edits only the version of each giong dependency and leaves every other byte of `Cargo.toml` as it is. It reads dependencies written on one line (`giong = "1.4"`, `giong = { version = "1.4", ... }`), as dotted keys (`giong.version = "1.4"`) and as tables of their own (`[dependencies.giong]`). After editing, it asks cargo for every requirement again; one that still does not allow the new release was written in a form it did not read, or the edited file no longer parses. Nothing was changed: the files were put back as they were.

`giong add` writes the crate of a store beside giong in `[dependencies]`, in the same form, and then asks cargo too. It says this when giong is not in `[dependencies]` (only in a `[target.*]` table, for example), or when cargo does not see the new dependency; nothing was changed either.

## How to fix it

- Change the version of the dependency reported by hand, or write it in one of the forms above, then `giong upgrade` again.
- For `giong add`, write the crate into `[dependencies]` by hand, then run it again: it adds the rest.
- `giong upgrade --dry-run` lists every edit it would make.

[All error codes](README.md)
"#),
    (5099, r#"# GIONG-E5099: the giong-gateway command is not installed

Raised by the `giong` command (giong-cli): `giong gateway` and `giong serve`. In JSON output: `"code": "GIONG-E5099"`.

## What happened

`giong gateway` and `giong serve` run the `giong-gateway` command with the same words. The gateway is a service on the giong runtime, and the `giong` command is built with the standard library alone, so the gateway comes as a command of its own. It was looked for next to `giong` (where `cargo install` puts both) and then on `PATH`, and was not found, or it was found and could not be started.

## How to fix it

- Install it: `cargo install giong-gateway`. It goes next to `giong`, in `~/.cargo/bin`.
- From a checkout of the repository: `cargo install --path giong-gateway`.
- When it is installed but cannot start, run `giong-gateway --version` to see why.

The gateway's own errors (a configuration that is not valid, an engine that cannot be started) are `GIONG-E4400` to `GIONG-E4449`.

[All error codes](README.md)
"#),
];
