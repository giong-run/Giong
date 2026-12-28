//! Error codes: every error giong raises says what went wrong, how to fix it,
//! and where to read more.
//!
//! Functions keep returning [`io::Error`]. When giong itself raises the error
//! (rather than passing on one from the kernel, such as "connection refused"),
//! its message starts with a stable code and ends with a link to that code's
//! page:
//!
//! ```text
//! GIONG-E0102: no address found for db.internal. Fix: check the spelling of
//! the name, /etc/hosts, and the DNS servers in /etc/resolv.conf. See
//! https://github.com/giong-run/Giong/blob/v<version>/docs/errors/E0102.md
//! ```
//!
//! [`code`] reads the code back, so programs (and the agents that write them)
//! can match on it instead of on the message:
//!
//! ```no_run
//! use giong::error::{self, Code};
//!
//! # async fn f() -> std::io::Result<()> {
//! match giong::net::TcpStream::connect("db.internal:5432").await {
//!     Ok(stream) => { /* ... */ }
//!     Err(e) if error::code(&e) == Some(Code::HostNotFound) => { /* ... */ }
//!     Err(e) => return Err(e),
//! }
//! # Ok(())
//! # }
//! ```
//!
//! The companion crates (giong-http, giong-web, giong-tls, giong-postgres,
//! giong-mysql, giong-redis, giong-mcp, giong-mcp-server, giong-compat) use the
//! same codes, so one `match` covers them all. Codes are never reused or
//! renumbered; a code that is no longer raised keeps its page.

use std::borrow::Cow;
use std::error::Error as StdError;
use std::fmt;
use std::io;

/// Where the page for every code lives.
/// The error pages of this release: a message keeps pointing at the page as
/// it read when the binary was built, not at whatever `main` says later.
const DOCS: &str = concat!(
    "https://github.com/giong-run/Giong/blob/v",
    env!("CARGO_PKG_VERSION"),
    "/docs/errors"
);

macro_rules! codes {
    ($( $(#[$doc:meta])* $name:ident = $number:literal, $kind:ident, $summary:literal; )*) => {
        /// A stable code for an error giong raises, shown as `GIONG-E0001`.
        ///
        /// Codes are grouped by where they come from: `E00xx` the runtime,
        /// `E01xx` networking and name resolution, `E02xx` files, `E03xx`
        /// metrics, `E07xx`
        /// giong-durable, `E11xx`
        /// giong-http, `E12xx` giong-web, `E13xx` giong-mcp, `E14xx`
        /// giong-compat, `E2xxx` giong-tls, `E30xx` giong-postgres, `E31xx`
        /// giong-mysql, `E32xx` giong-redis, `E41xx` giong-grpc and `E45xx`
        /// giong-mcp-server. Each has a page under `docs/errors/` in the repository;
        /// [`url`](Code::url) links to it.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[non_exhaustive]
        #[repr(u16)]
        pub enum Code {
            $( $(#[$doc])* $name = $number, )*
        }

        impl Code {
            /// Every code, in numeric order.
            pub const ALL: &'static [Code] = &[$(Code::$name),*];

            /// The number in the code: 102 for `GIONG-E0102`.
            pub const fn number(self) -> u16 {
                self as u16
            }

            /// The code with this number, if there is one.
            pub const fn from_number(number: u16) -> Option<Code> {
                match number {
                    $( $number => Some(Code::$name), )*
                    _ => None,
                }
            }

            /// What the code means, in a few words: the title of its page.
            pub const fn summary(self) -> &'static str {
                match self {
                    $( Code::$name => $summary, )*
                }
            }

            /// The [`io::ErrorKind`] an [`Error`] with this code gets when it
            /// is turned into an [`io::Error`].
            pub const fn kind(self) -> io::ErrorKind {
                match self {
                    $( Code::$name => io::ErrorKind::$kind, )*
                }
            }
        }
    };
}

codes! {
    // ------------------------------------------------------------ runtime
    /// `io_uring_setup` failed: io_uring is blocked by a seccomp profile (as
    /// in Docker's default one) or the `kernel.io_uring_disabled` sysctl, or
    /// missing, as in gVisor. The kernel's error kind (`PermissionDenied` or
    /// `Unsupported`) is kept.
    IoUringUnavailable = 1, Unsupported, "io_uring is not available";
    /// The kernel lacks a feature giong needs, such as buffer rings (Linux
    /// 6.0). The kernel's error kind is kept.
    KernelTooOld = 2, Unsupported, "the kernel is too old";
    /// Another runtime in this process already handles `SIGINT` and
    /// `SIGTERM`.
    SignalsTaken = 3, AlreadyExists, "another runtime handles the signals";
    /// A [`Builder`](crate::Builder) setting is out of range.
    InvalidConfig = 4, InvalidInput, "invalid runtime setting";
    /// The kernel returned something giong does not expect. A bug in giong
    /// or in the kernel.
    Unexpected = 5, Other, "unexpected result from the kernel";
    /// A one-off read was used on a stream or socket that already has a
    /// multishot `recv` running.
    MixedReads = 6, InvalidInput, "read used after recv";
    /// [`time::timeout`](crate::time::timeout) ran out of time.
    TimedOut = 7, TimedOut, "the time limit passed";
    /// [`Handle::spawn_on`](crate::Handle::spawn_on) was given a worker index
    /// the runtime does not have. It panics with this code, since the index
    /// is a bug in the caller.
    NoSuchWorker = 8, InvalidInput, "no such worker";
    /// A kernel from 6.0 on refused to register an io_uring buffer ring,
    /// even with giong's workarounds for the kernel bugs it knows. The
    /// kernel's error kind is kept.
    BufferRingRefused = 9, Unsupported, "the kernel refused io_uring buffer rings";
    /// The kernel would not give io_uring memory because the user's
    /// locked-memory limit (`RLIMIT_MEMLOCK`) is used up: Linux 6.14 to 7.2
    /// count every ring against it, for all of the user's processes
    /// together, unless the process has `CAP_IPC_LOCK`. The kernel's error
    /// kind (`OutOfMemory`) is kept.
    LockedMemoryLimit = 10, OutOfMemory, "the locked-memory limit is used up";
    /// Something that needs a giong worker, such as [`spawn`](crate::spawn),
    /// [`sleep`](crate::time::sleep) or `TcpStream::connect`, was used on a
    /// thread where no giong runtime runs: a plain thread, or another
    /// runtime's executor. It panics with this code, since the call site is a
    /// bug.
    NotInRuntime = 11, Other, "not inside a giong runtime";
    /// [`block_on`](crate::block_on) (or
    /// [`Builder::block_on`](crate::Builder::block_on)) was called on a thread
    /// where a giong runtime already runs, such as from inside a task. It
    /// panics with this code.
    RuntimeAlreadyRunning = 12, Other, "a runtime already runs on this thread";
    /// A future that had started an I/O operation on one giong worker was
    /// polled on another worker or runtime. It panics with this code.
    WrongWorker = 13, Other, "an operation was polled on another worker";
    /// [`try_spawn_compute`](crate::try_spawn_compute) refused a closure:
    /// as many closures as
    /// [`Builder::compute_backlog`](crate::Builder::compute_backlog) allows
    /// already wait for a compute thread. The closure was dropped without
    /// running.
    ComputeBusy = 14, WouldBlock, "the compute lane is full";
    /// [`signal::listen`] was asked for a signal that cannot be listened for:
    /// `SIGKILL` and `SIGSTOP`, which nobody can catch, the signals that
    /// report a fault in the program itself (`SIGSEGV`, `SIGBUS`, `SIGILL`,
    /// `SIGFPE`), or a number that is not a signal.
    ///
    #[cfg_attr(unix, doc = "[`signal::listen`]: crate::signal::listen")]
    #[cfg_attr(
        not(unix),
        doc = "[`signal::listen`]: https://docs.rs/giong/latest/giong/signal/fn.listen.html"
    )]
    SignalNotAllowed = 16, InvalidInput, "this signal cannot be listened for";
    /// Descriptors could not be passed over a Unix socket: too many for one
    /// message, none of the bytes they must travel with, or a received
    /// message whose control data the kernel had to cut off.
    FdPassing = 17, InvalidInput, "descriptors could not be passed";
    /// A socket handed over by systemd (socket activation) cannot be used
    /// as asked: the sockets were already taken, or the socket is not the
    /// kind asked for (a TCP listener asked of a UDP socket, say).
    ActivatedSocket = 18, InvalidInput, "the inherited socket cannot be used that way";
    /// giong cannot watch a child process: the kernel refused a pidfd for
    /// it (Linux older than 5.3, or a seccomp profile that blocks
    /// `pidfd_open`), or something else in the process reaped it first.
    ChildProcess = 19, Other, "cannot watch the child process";
    /// A worker thread could not be started, most often because the
    /// process may not have more threads: a container's PID limit (`pids.max`)
    /// or `RLIMIT_NPROC` counts each thread. The kernel's error kind
    /// (`WouldBlock` for `EAGAIN`) is kept.
    ThreadLimit = 20, WouldBlock, "a worker thread could not be started";

    // --------------------------------------------------------------- tasks
    /// The deadline of a [`Scope`](crate::task::Scope) made with
    /// [`Scope::with_deadline`](crate::task::Scope::with_deadline) or
    /// [`Scope::with_timeout`](crate::task::Scope::with_timeout) passed
    /// before its work finished; the work was dropped.
    DeadlineExceeded = 24, TimedOut, "the deadline passed";
    /// [`Scope::cancel`](crate::task::Scope::cancel) was called before the
    /// scope's body returned.
    ScopeCancelled = 25, Other, "the scope was cancelled";
    /// [`Scope::run`](crate::task::Scope::run) was polled while another run
    /// of the same scope was going. It panics with this code.
    ScopeAlreadyRunning = 26, Other, "the scope is already running";
    /// A worker stayed awake without moving on for the hang guard's
    /// threshold ([`Builder::hang_guard`](crate::Builder::hang_guard)): a
    /// task blocked its thread or computed without awaiting, and every other
    /// task on the worker waited. Reported on stderr and in
    /// [`Handle::hangs`](crate::Handle::hangs), never returned as an error.
    WorkerBlocked = 27, TimedOut, "a worker was blocked";

    // -------------------------------------------------------------- macOS
    /// macOS had no network buffer for a send or connect (`ENOBUFS`), for
    /// longer than giong waits: sockets holding much unread data bring it
    /// on, and some virtual machines get it in bursts. A stream send or
    /// connect waits
    /// for buffers and is tried again for up to 2 seconds before it fails
    /// with this code (a datagram send keeps the kernel's error). The
    /// kernel's error is the [`source`](std::error::Error::source), so
    /// `raw_os_error` stays reachable.
    NetworkBuffersExhausted = 28, OutOfMemory, "the system ran out of network buffers";

    // --------------------------------------------------------- wait guard
    /// A task waited for a lock, a permit or a channel's free slot of
    /// [`giong::sync`](crate::sync) longer than the wait guard's threshold
    /// ([`Builder::wait_guard`](crate::Builder::wait_guard)), and the guard
    /// found why: it was handed to a future that nobody polls, the task took
    /// the lock itself, tasks wait for each other in a circle, or the lock is
    /// held or taken for too long. Reported on stderr and in
    /// [`Handle::stuck_waits`](crate::Handle::stuck_waits), never returned as
    /// an error.
    WaitStuck = 29, TimedOut, "a task was stuck waiting for a lock";

    // ----------------------------------------------------- record, replay
    /// A recording (feature `unstable-record`, `Builder::record` or
    /// `GIONG_RECORD`) could not be created or written: the directory cannot
    /// be made, the file cannot be created, or a write failed. The runtime
    /// does not start when the file cannot be created; a write that fails
    /// later is reported once on standard error and the service runs on.
    RecordFailed = 40, Other, "the recording could not be written";
    /// A file given to replay (`Builder::replay`, `GIONG_REPLAY`) or to
    /// `record::Recording::open` is not a recording, or was written by a
    /// version of the format this giong does not read.
    RecordingInvalid = 41, InvalidData, "not a recording giong can read";
    /// Replay stopped because the program asked for something other than
    /// what the recording holds at that point (another operation, another
    /// descriptor, a clock read where the recorded run polled a task). It
    /// panics with this code; the message names the event and the ones
    /// before it.
    ReplayDiverged = 42, Other, "the replay diverged from the recording";
    /// The recording holds something replay cannot recreate, such as work
    /// sent to the worker from another thread, or replay was asked for on a
    /// platform it does not support (Windows). It panics with this code
    /// when replay reaches it, or fails to start.
    ReplayUnsupported = 43, Unsupported, "replay cannot recreate this recording";
    /// Replay reached the end of the recording while the program went on:
    /// the recorded process stopped there (crashed, killed, or still
    /// running), or recording stopped because the disk fell behind.
    /// Everything before was replayed as recorded. It panics with this code.
    ReplayEnded = 44, UnexpectedEof, "replay reached the end of the recording";

    // ------------------------------------------------------------ sandbox
    /// [`Sandbox::require`](crate::sandbox::Sandbox::require) asked for a
    /// layer of the sandbox that this kernel or platform does not have
    /// (per-task io_uring restrictions and open filters need Linux 7.0; the
    /// sandbox is Linux only), so the runtime did not start. The message
    /// names each missing layer and what the kernel said.
    SandboxUnavailable = 50, Unsupported, "the sandbox cannot be applied here";
    /// The runtime's [`Sandbox`](crate::sandbox::Sandbox) does not allow
    /// this operation by path (its [`FileAccess`](crate::sandbox::FileAccess)),
    /// so giong refused it before asking the kernel. Nothing was opened or
    /// changed.
    SandboxDenied = 51, PermissionDenied, "the sandbox refused the operation";
    /// Another runtime of this process already restricted its threads with
    /// a different [`Sandbox`](crate::sandbox::Sandbox), and a thread keeps
    /// the first restriction it gets.
    SandboxConflict = 52, InvalidInput, "another sandbox is already applied";
    /// An effect (a connection, a resolution, an operation by path, a
    /// listening socket, a process) outside the capability grant of the
    /// work that asked for it (`giong::grant`, `unstable-grants`). Nothing
    /// happened; the message names the grant and the rule that would allow
    /// it.
    GrantDenied = 53, PermissionDenied, "the grant refused the effect";
    /// A secret held by handle was asked for, or was to be written to a
    /// connection, where no grant in force lets it go (`giong::grant`,
    /// `unstable-grants`). The secret was not revealed.
    SecretDenied = 54, PermissionDenied, "the grant refused the secret";
    /// The process at a server's hand-over path (giong-http
    /// `Server::handoff_path`, `unstable-handoff`) may not take this
    /// process's connections: it runs as another user, or another
    /// executable than the allowed one. Nothing was sent; the connections
    /// close as at any shutdown.
    HandoffRefused = 55, PermissionDenied, "the hand-over receiver was refused";
    /// A hand-over came in a format this build does not read (another
    /// version, connections of another kind, or malformed). Nothing was
    /// taken up.
    HandoffFormat = 56, InvalidData, "the hand-over format is not understood";
    /// The hand-over between two processes broke before every batch was
    /// acknowledged. Connections not acknowledged were closed, never
    /// served by both processes.
    HandoffBroken = 57, BrokenPipe, "the hand-over broke half way";
    /// A connection's hand-over state (giong-tls `TlsStream::attach`) is
    /// cut short, of another version, or describes a connection that cannot
    /// go on. The connection was closed.
    HandoffState = 58, InvalidData, "a connection's hand-over state is not usable";
    /// A rule of a capability grant is not taken where the grant is built
    /// (`giong::grant`, `unstable-grants`): it is malformed, would never
    /// match, or would give something else than it says. The message names
    /// the grant, the rule and its line, and what to write.
    #[cfg_attr(not(feature = "unstable-grants"), doc(hidden))]
    GrantInvalid = 59, InvalidInput, "a rule of the grant is not valid";

    // ------------------------------------------------------------ Windows
    /// `UnixListener::bind` on Windows found a file already at the path. A
    /// listener does not remove its socket file when it closes (as on
    /// Unix), and giong never removes one itself, since a server may still
    /// listen on it. The bind's own error (`WSAEADDRINUSE`) is the
    /// [`source`](std::error::Error::source).
    UnixSocketInUse = 60, AddrInUse, "a file is already at the Unix socket path";
    /// A Unix socket path on Windows is longer than the 107 bytes of UTF-8
    /// Winsock takes.
    UnixPathTooLong = 61, InvalidInput, "Unix socket path too long";
    /// This Windows has no Unix domain sockets: they came with Windows 10
    /// version 1803 and Windows Server 2019.
    UnixSocketsUnavailable = 62, Unsupported, "no Unix domain sockets on this Windows";

    // ------------------------------------------------------------ budgets
    /// A `try_` call of a [`Budget`](crate::budget::Budget) refused work:
    /// the budget is at one of its [`Limits`](crate::budget::Limits) (tasks,
    /// memory or compute closures), or other calls already wait for room.
    /// The work was dropped without running.
    BudgetFull = 80, WouldBlock, "the budget is at its limit";
    /// [`Budget::reserve`](crate::budget::Budget::reserve) or
    /// [`try_reserve`](crate::budget::Budget::try_reserve) asked for more
    /// bytes than the budget's whole memory limit, so it could never be
    /// granted.
    BudgetTooSmall = 81, InvalidInput, "a reservation larger than the budget";
    /// The runtime's memory limit ([`Builder::memory_limit`](crate::Builder::memory_limit))
    /// is nearly reached (5% left or less): a server refused a new
    /// connection or request (`503` with `Retry-After`, `REFUSED_STREAM`,
    /// `H3_REQUEST_REJECTED`) rather than let the process be killed. The
    /// client may retry.
    MemoryLimitRefused = 82, OutOfMemory, "refused near the memory limit";
    /// The runtime's memory limit is all but reached (2% left or less) and
    /// use was still rising: a server closed the connection holding the
    /// most request bytes.
    MemoryLimitCut = 83, OutOfMemory, "a connection closed to stay under the memory limit";
    /// [`Builder::memory_limit(0)`](crate::Builder::memory_limit) asks for
    /// the limit of the process's cgroup, and the process has none.
    MemoryLimitUnknown = 84, InvalidInput, "no cgroup memory limit to keep";

    // ------------------------------------------------------------ ipc
    /// An IPC message is longer than the channel takes: a quarter of its
    /// capacity, less 8 bytes.
    IpcMessageTooLarge = 90, InvalidInput, "IPC message too large";
    /// The other process wrote into an IPC channel's shared memory outside
    /// the rules (positions or lengths out of range).
    IpcCorrupted = 91, InvalidData, "IPC channel memory corrupted";
    /// An IPC capacity is not a power of two from 4 KiB to 1 GiB, or is
    /// above the listener's limit.
    IpcCapacity = 92, InvalidInput, "IPC capacity out of range";
    /// The other end of the Unix socket is not a giong IPC endpoint of the
    /// same protocol version, or sent a malformed handshake.
    IpcHandshake = 93, InvalidData, "IPC handshake failed";
    /// The other process of an IPC channel went away without closing it.
    IpcPeerGone = 94, ConnectionReset, "IPC peer process gone";
    /// The other side of an IPC channel dropped its receiver.
    IpcReceiverClosed = 95, BrokenPipe, "IPC receiver closed";

    // ------------------------------------------------- network and names
    /// A `"host:port"` string is not one.
    InvalidAddress = 100, InvalidInput, "invalid address";
    /// A host name has characters or labels DNS does not allow.
    InvalidHostName = 101, InvalidInput, "invalid host name";
    /// The name has no address: not in `/etc/hosts`, and DNS says it does not
    /// exist or has no `A` or `AAAA` record.
    HostNotFound = 102, NotFound, "host not found";
    /// A list of addresses to connect or bind to was empty.
    NoAddresses = 103, InvalidInput, "no address to use";
    /// There is no DNS server to ask:
    /// [`ResolverConfig::nameservers`](crate::net::ResolverConfig::nameservers)
    /// was given none. (Without a `nameserver` line, `/etc/resolv.conf`
    /// means `127.0.0.1:53`, as in glibc.)
    NoDnsServer = 104, NotFound, "no DNS server configured";
    /// No DNS server answered in time.
    DnsTimeout = 105, TimedOut, "DNS server did not answer";
    /// A DNS server answered with an error, such as `SERVFAIL` or `REFUSED`.
    DnsServerFailure = 106, Other, "DNS server failed";
    /// A DNS server sent an answer that cannot be read.
    DnsBadResponse = 107, InvalidData, "malformed DNS answer";
    /// The query could not even reach the DNS server: nothing listens at
    /// its address (connection refused), or the network says the server is
    /// unreachable. The kernel's error is the `source()`.
    DnsServerUnreachable = 108, Other, "cannot reach the DNS server";
    /// [`UdpSocket::read_from`](crate::net::UdpSocket::read_from) was given
    /// a buffer with no capacity, into which a datagram would be received
    /// and lost.
    EmptyBuffer = 109, InvalidInput, "buffer with no room";
    /// `UdpSocket::set_gro` (feature `unstable-udp-offload`) was called on
    /// a worker whose receive buffers cannot hold 64 KiB of coalesced
    /// datagrams.
    RecvBufferTooSmall = 110, InvalidInput, "receive buffers too small for GRO";
    /// A socket option that changes how datagrams are received (`set_gro`,
    /// `set_recv_ecn`) was set after `recv_from` had started.
    RecvAlreadyStarted = 111, InvalidInput, "receive option set after recv started";
    /// [`TcpStream::set_keepalive`](crate::net::TcpStream::set_keepalive)
    /// or `TcpStream::set_user_timeout` was given a value the kernels do not
    /// all take: keepalive times from 1 to 32,767 seconds and 1 to 127
    /// probes, a user timeout up to `u32::MAX` milliseconds.
    TcpOptionOutOfRange = 112, InvalidInput, "TCP option out of range";

    // -------------------------------------------------------------- files
    /// A path contains a NUL byte, which Linux paths cannot.
    InvalidPath = 200, InvalidInput, "invalid path";
    /// [`TcpStream::send_file`](crate::net::TcpStream::send_file) was asked
    /// for bytes past the end of the file. What the file had was sent.
    FileTooShort = 201, UnexpectedEof, "the file ended before the bytes to send";
    /// A file offset above `i64::MAX`, the largest Linux has, was passed to
    /// [`File::read_at`](crate::fs::File::read_at) or
    /// [`File::write_at`](crate::fs::File::write_at) and the other methods
    /// that take one, or a range that ends above it to
    /// [`File::allocate`](crate::fs::File::allocate).
    OffsetOutOfRange = 202, InvalidInput, "file offset out of range";
    /// [`OpenOptions`](crate::fs::OpenOptions) were given a combination
    /// `open(2)` cannot do: no access mode, `truncate` or `create` without
    /// `write`, or `append` with `truncate`. Nothing was opened.
    InvalidOpenOptions = 203, InvalidInput, "invalid combination of open options";
    /// [`fs::read`](crate::fs::read) could not get the memory for the
    /// whole file (its length, which may be that of a sparse file, is more
    /// than the allocator gives). Nothing is kept; the process goes on.
    FileTooLarge = 204, OutOfMemory, "file too large to read into memory";
    /// A [`Root`](crate::fs::Root) was asked for a path that is absolute,
    /// has a `..` component or goes through a symbolic link. Nothing was
    /// opened.
    OutsideRoot = 205, PermissionDenied, "the path leads outside the root";

    // ------------------------------------------------------------ metrics
    /// A [`metrics::Registry`](crate::metrics::Registry) was asked for a
    /// metric with a name, labels or buckets that break the rules, or for a
    /// family it already holds with another type, other label names or
    /// other buckets. It panics with this code: a mistake in the program.
    MetricsMisuse = 300, InvalidInput, "invalid metric name, labels or buckets";

    // ------------------------------------------------------ sandbox seal
    /// [`giong::sandbox::seal`](crate::sandbox::seal) sealed the process,
    /// then tried operations the sandbox forbids, and at least one was not
    /// refused: the kernel or the platform does not enforce what the sandbox
    /// says here. With [`Sandbox::require`](crate::sandbox::Sandbox::require)
    /// the service should not run. The message names each operation that
    /// got through and what it got; the layers applied stay applied.
    SandboxProofFailed = 600, Other, "the sandbox's self-proof found an open door";
    /// [`giong::sandbox::seal`](crate::sandbox::seal) was called in a
    /// runtime that has no [`Sandbox`](crate::sandbox::Sandbox) to seal.
    SandboxNotConfigured = 601, InvalidInput, "there is no sandbox to seal";

    // ----------------------------------------------------- giong-durable
    /// The durable journal could not be written or read.
    DurableJournal = 700, Other, "the durable journal could not be written or read";
    /// The workflow took another path than its journal.
    DurableDivergence = 701, InvalidData, "the workflow took another path than its journal";
    /// A recorded step value does not decode.
    DurableDecode = 702, InvalidData, "a recorded step value does not decode";
    /// Every attempt at a step failed, and that is recorded.
    DurableStep = 703, Other, "a step failed after its last attempt";
    /// The workflow was already started.
    DurableAlreadyStarted = 705, AlreadyExists, "the workflow was already started";
    /// Another execution of the workflow recorded this step.
    DurableConflict = 706, AlreadyExists, "another execution of the workflow recorded this step";
    /// No attempt at a request step (`Run::http`) got a response.
    DurableRequest = 707, Other, "a request step got no response";
    /// The workflow finished with a failure, which is recorded.
    DurableWorkflowFailed = 708, Other, "the workflow failed";
    /// A message was sent to a workflow that never started or has finished.
    DurableNotRunning = 709, NotFound, "no running workflow has that id";
    /// The engine was asked for a workflow nobody registered with it.
    DurableUnknownWorkflow = 710, InvalidInput, "no workflow is registered under that name";
    /// A workflow's name or id or a message's topic cannot be used, or a
    /// name is registered twice.
    DurableConfig = 711, InvalidInput, "a workflow's name or id, or a topic, is not valid";
    /// The durable engine was shut down before the call.
    DurableClosed = 712, Other, "the durable engine was shut down";
    /// A workflow's code panicked; the step it was in recorded nothing.
    DurablePanicked = 713, Other, "a workflow panicked";

    // ------------------------------------------------- giong-http client
    /// The URL, a header, the method or the client's settings are not
    /// valid; nothing was sent.
    HttpClientRequest = 1101, InvalidInput, "invalid HTTP request";
    /// Opening a connection failed: name resolution, TCP, TLS, or the
    /// connect timeout.
    HttpClientConnect = 1102, Other, "cannot connect to the HTTP server";
    /// The request did not finish within its timeout.
    HttpClientTimeout = 1103, TimedOut, "HTTP request timed out";
    /// The response was larger than the client's limit.
    HttpClientTooLarge = 1104, Other, "HTTP response too large";
    /// A redirect was not followed.
    HttpClientRedirect = 1105, Other, "redirect not followed";
    /// The connection closed before the whole response arrived.
    HttpClientClosed = 1106, ConnectionAborted, "connection closed before the response";
    /// The server sent something that is not a valid HTTP/1.1 response.
    HttpClientProtocol = 1107, InvalidData, "malformed HTTP response";
    /// The response has a 4xx or 5xx status.
    HttpClientStatus = 1108, Other, "HTTP error status";
    /// The response body could not be read as asked.
    HttpClientDecode = 1109, InvalidData, "cannot decode the response body";
    /// The proxy refused the request or the tunnel, or did not answer as a
    /// proxy does.
    HttpClientProxy = 1110, Other, "the HTTP proxy refused the request";

    // ------------------------------------------------- giong-http server
    /// A request body read as a stream went past the limit its handler set
    /// with `Handler::stream_body`.
    HttpBodyTooLarge = 1111, InvalidData, "request body too large";
    /// A request body read as a stream ended early: the client closed the
    /// connection or sent nothing for the request timeout, or the handler
    /// answered before reading all of it.
    HttpBodyIncomplete = 1112, UnexpectedEof, "request body cut short";
    /// A request body read as a stream has broken chunked framing.
    HttpBodyMalformed = 1113, InvalidData, "malformed request body";
    /// A streamed response body cannot be sent any more: the client went
    /// away, or the response is to a `HEAD` request or has a status without
    /// a body.
    HttpBodyNotSent = 1114, BrokenPipe, "response body not sent";
    /// The other end broke the HTTP/2 protocol. The server closes the
    /// connection with a GOAWAY frame whose debug data carries this code
    /// and the rule that was broken.
    Http2Protocol = 1115, InvalidData, "HTTP/2 protocol error";
    /// An HTTP/2 client cancelled (or had refused) more streams than the
    /// server allows in a short time, the pattern of the "rapid reset"
    /// attack. The server closes the connection with `ENHANCE_YOUR_CALM`.
    Http2TooManyResets = 1116, ConnectionAborted, "too many HTTP/2 streams reset";
    /// An HTTP/2 client sent more frames that do no work (PING, SETTINGS,
    /// PRIORITY, empty DATA or CONTINUATION frames, WINDOW_UPDATE frames
    /// with nothing to send, frames for closed streams, unknown frame
    /// types) than the server allows in a short time. The server closes
    /// the connection with `ENHANCE_YOUR_CALM`.
    Http2Flood = 1117, ConnectionAborted, "too many HTTP/2 control frames";
    /// An HTTP/2 header block (HEADERS and its CONTINUATION frames) grew
    /// past the limit before it ended. The server closes the connection
    /// with `ENHANCE_YOUR_CALM`.
    Http2HeadersTooLarge = 1118, InvalidData, "HTTP/2 header block too large";
    /// A response a handler builds cannot be sent as written: a header name
    /// that is not a token, a header value with a line break or another
    /// control character, or a status outside `200..=599`. Raised by
    /// `Response::try_header` and `Response::try_new`.
    HttpInvalidResponse = 1119, InvalidInput, "invalid HTTP response";
    /// The server refused a request without calling its handler: the
    /// requests its worker was receiving in full already held
    /// `Server::max_buffered_request_bytes`. Answered with `503 Service
    /// Unavailable` and `Retry-After: 1` over HTTP/1.1 (this code in the
    /// body), `REFUSED_STREAM` over HTTP/2.
    HttpServerBusy = 1120, Other, "request refused: the server's memory budget for requests is full";
    /// The server refused a new connection: less memory was left to the
    /// process than `Server::min_free_memory`. Answered with `503 Service
    /// Unavailable` and `Retry-After: 1` (this code in the body) on a
    /// connection without TLS; a TLS connection is closed before its
    /// handshake.
    HttpServerLowMemory = 1121, OutOfMemory, "connection refused: the server is low on memory";
    /// A trailer field cannot be sent as written: a name that is not a
    /// token, a field that means nothing after a body (`content-length`,
    /// `transfer-encoding`, `host` and the like), or a value with a line
    /// break or another control character. Raised by `Trailers::field`.
    HttpInvalidTrailer = 1122, InvalidInput, "invalid HTTP trailer field";
    /// The server could not accept a new connection: the process holds as
    /// many open files as its limit allows (`EMFILE`, the soft
    /// `RLIMIT_NOFILE`), or the system does (`ENFILE`). The connection
    /// waits in the listen queue; each worker says so on stderr, at most
    /// once a minute.
    HttpServerOutOfFiles = 1123, Other, "connection not accepted: the server is out of file descriptors";
    /// The server refused a new connection: its client's address (an IPv4
    /// address, or an IPv6 /64 network) had `Server::max_connections_per_ip`
    /// connections open on the worker already. Answered with `429 Too Many
    /// Requests` and `Retry-After: 1` (this code in the body) on a
    /// connection without TLS; a TLS connection is closed before its
    /// handshake. Each worker says so on stderr, at most once a minute.
    HttpServerAddressLimit = 1124, ConnectionRefused, "connection refused: the client's address has too many connections open";
    /// A request given to `giong_http::websocket::upgrade` is not a valid
    /// WebSocket upgrade (RFC 6455, section 4.2.1): not a `GET` over
    /// HTTP/1.1, no `Upgrade: websocket` or `Connection: Upgrade`, a
    /// `Sec-WebSocket-Version` other than 13, a key that is not 16 bytes in
    /// base64, or an `Origin` the endpoint does not allow. Answered with
    /// `400`, `426` or `403`, this code in the body.
    WebSocketHandshake = 1125, InvalidInput, "invalid WebSocket handshake";
    /// The WebSocket peer broke RFC 6455: a reserved bit or opcode, a
    /// client frame without a mask, a fragmented or oversized control
    /// frame, frames out of order, or a bad close frame. giong sent close
    /// code 1002 and the connection ended.
    WebSocketProtocol = 1126, InvalidData, "WebSocket protocol error";
    /// A WebSocket text message, or a close frame's reason, is not valid
    /// UTF-8. giong sent close code 1007 and the connection ended.
    WebSocketInvalidUtf8 = 1127, InvalidData, "WebSocket text is not valid UTF-8";
    /// A WebSocket message is larger than `websocket::Config::max_message_size`
    /// (after decompression). giong sent close code 1009 and the connection
    /// ended.
    WebSocketTooLarge = 1128, InvalidData, "WebSocket message too large";
    /// A message was sent on a WebSocket that is closing or closed (a close
    /// frame was sent or received, the connection failed, or its `on_open`
    /// future returned).
    WebSocketClosed = 1129, BrokenPipe, "WebSocket closed";
    /// The WebSocket peer closed the connection without a close frame
    /// (close code 1006 in RFC 6455's terms): a closed tab, a lost network,
    /// a crashed client.
    WebSocketAbnormalClose = 1130, UnexpectedEof, "WebSocket closed without a close frame";
    /// The WebSocket peer sent nothing, not even an answer to a ping, for
    /// `websocket::Config::idle_timeout`. giong sent close code 1001 and
    /// the connection ended.
    WebSocketTimeout = 1131, TimedOut, "WebSocket peer stopped answering";
    /// A WebSocket message compressed with permessage-deflate is not valid
    /// deflate data. giong sent close code 1007 and the connection ended.
    WebSocketCompression = 1132, InvalidData, "cannot decompress WebSocket message";
    /// `WebSocket::queue` refused a frame: the connection already has
    /// `websocket::Config::max_queued_bytes` waiting for a peer that reads
    /// slower than frames are queued for it.
    WebSocketQueueFull = 1133, WouldBlock, "WebSocket send queue full";
    /// `giong_http::client::Client::websocket` could not open the
    /// WebSocket: the server answered with another status than `101`, or
    /// with a `101` that does not complete the handshake (a wrong
    /// `Sec-WebSocket-Accept`, a subprotocol or an extension that was not
    /// offered).
    WebSocketConnect = 1134, ConnectionRefused, "WebSocket upgrade refused";
    /// A giong-http server refused a request or a connection without
    /// running its handler: ready work waited longer than the server's
    /// `max_queue_delay` for its worker, and the worker admits only part of
    /// its new work until the wait is back below it. Answered with `503`
    /// and `Retry-After` over HTTP/1.1, `REFUSED_STREAM` over HTTP/2 and
    /// `H3_REQUEST_REJECTED` over HTTP/3.
    HttpServerOverloaded = 1135, ConnectionRefused, "the server is overloaded";

    // --------------------------------------------------------- giong-web
    /// A route pattern given to the router is not valid. It panics with
    /// this code when the route is added, since the pattern is a bug in the
    /// program.
    WebInvalidRoute = 1201, InvalidInput, "invalid route pattern";
    /// Two routes have the same method and the same pattern (parameter
    /// names aside). It panics with this code when the second one is added.
    WebDuplicateRoute = 1202, AlreadyExists, "route added twice";
    /// No route matches the request's path: answered with `404 Not Found`.
    WebNoRoute = 1203, NotFound, "no route for the path";
    /// Routes match the path, but none for the request's method: answered
    /// with `405 Method Not Allowed` and an `Allow` header.
    WebMethodNotAllowed = 1204, Unsupported, "method not allowed";
    /// A path or query parameter is missing or cannot be read as the type
    /// the handler asked for: answered with `400 Bad Request`.
    WebBadParameter = 1205, InvalidInput, "invalid path or query parameter";
    /// A handler asked for a path parameter its route does not have: a bug
    /// in the program, answered with `500 Internal Server Error`.
    WebNoSuchParameter = 1206, InvalidInput, "the route has no such parameter";
    /// The request body cannot be read as the handler asked, such as JSON
    /// that does not parse (`400`) or does not fit the expected type
    /// (`422`).
    WebBadBody = 1207, InvalidData, "unreadable request body";
    /// The request body has a `Content-Type` the handler does not take:
    /// answered with `415 Unsupported Media Type`.
    WebUnsupportedMediaType = 1208, InvalidInput, "unsupported Content-Type";
    /// The handler did not answer within the `Timeout` middleware's limit:
    /// answered with `503 Service Unavailable`.
    WebTimeout = 1209, TimedOut, "no response in time";
    /// The handler failed: answered with `500 Internal Server Error`, the
    /// cause written to the log, never sent.
    WebInternal = 1210, Other, "the handler failed";
    /// A service the handler needs (a database, a cache, another HTTP API)
    /// cannot be reached or is overloaded: answered with `503 Service
    /// Unavailable`.
    WebUnavailable = 1211, Other, "a service the handler needs is unavailable";
    /// A CORS preflight request asked for an origin, method or header the
    /// `Cors` middleware does not allow: answered with `403 Forbidden`.
    WebCorsRejected = 1212, PermissionDenied, "cross-origin request refused";
    /// A giong-web middleware was given settings that cannot work together.
    /// It panics with this code when the middleware is built.
    WebConfig = 1213, InvalidInput, "invalid giong-web setting";
    /// A `multipart/form-data` body is not a well-formed form: no closing
    /// boundary, a part without a `Content-Disposition` that names it,
    /// header fields that do not parse. Answered with `400 Bad Request`.
    WebBadMultipart = 1214, InvalidData, "malformed multipart/form-data body";
    /// A `multipart/form-data` body passed one of its limits: too many
    /// parts, a field or file too large, too many header bytes in a part.
    /// Answered with `413 Content Too Large`.
    WebMultipartTooLarge = 1215, InvalidData, "multipart/form-data body over its limits";
    /// A client sent more requests than the `RateLimit` middleware's policy
    /// allows: answered with `429 Too Many Requests`, a `Retry-After` header
    /// and the `RateLimit-Policy` and `RateLimit` fields.
    WebRateLimited = 1216, Other, "too many requests";
    /// A request to a route behind the `Jwt` middleware has no bearer
    /// token, or one that is not valid (signature, expiry, issuer,
    /// audience): answered with `401 Unauthorized` and `WWW-Authenticate:
    /// Bearer`.
    WebUnauthorized = 1217, PermissionDenied, "missing or invalid bearer token";
    /// A `RateLimit` table was full and none of its keys could be dropped,
    /// so requests of new keys passed uncounted. Written to standard error
    /// at most once a minute per table.
    WebRateLimitTableFull = 1218, OutOfMemory, "rate limit table full: requests passed uncounted";
    /// The `Otlp` middleware could not export a batch of spans: the
    /// collector cannot be reached, timed out or refused it. The spans are
    /// dropped; no request fails. Written to standard error at most once a
    /// minute.
    WebOtlpExport = 1219, Other, "cannot export traces to the collector";
    /// A key given to `JwtKeys` cannot be used: not a PEM public key or a
    /// JWK Set, a kind of key giong-web does not check tokens with, or one
    /// too weak (RSA under 2,048 bits, an HMAC secret under 32 bytes).
    WebJwtKey = 1220, InvalidInput, "invalid key for checking tokens";
    /// An `OTEL_*` environment variable that `Otlp::from_env` reads does
    /// not parse: its default is used, or no traces are exported for an
    /// endpoint or protocol that cannot work. Written to standard error.
    WebOtlpConfig = 1221, InvalidInput, "invalid OpenTelemetry setting";
    /// giong-web's `files` found no file to answer with: answered with `404
    /// Not Found`; why goes to the log.
    WebNoSuchFile = 1222, NotFound, "no such file";
    /// A `Range` asked for starts past the end of the file: answered with
    /// `416 Range Not Satisfiable`.
    WebRangeNotSatisfiable = 1223, InvalidInput, "the range is past the end of the file";
    /// A file is not the version an `If-Match` or `If-Unmodified-Since` asks
    /// for: answered with `412 Precondition Failed`.
    WebFileChanged = 1224, Other, "the file has changed";

    // --------------------------------------------------------- giong-mcp
    /// The MCP server was asked to listen on an address other machines can
    /// reach. It only listens on loopback addresses or a Unix socket.
    McpNotLocal = 1301, PermissionDenied, "the MCP server listens on this machine only";
    /// The address given to the MCP server, or `GIONG_MCP`, is not one.
    McpBadAddress = 1302, InvalidInput, "invalid address for the MCP server";
    /// The MCP server cannot listen on its address: another process holds
    /// it, or the kernel refused it. The kernel's error kind (such as
    /// `AddrInUse`) is kept.
    McpBind = 1303, AddrInUse, "the MCP server cannot listen on its address";
    /// The MCP server was asked to listen on TCP without a token, which
    /// would let every local process read the service's internals.
    McpNoToken = 1304, PermissionDenied, "the MCP server needs a token on TCP";
    /// The token given to the MCP server is empty, too short, or has
    /// characters a bearer token cannot carry.
    McpBadToken = 1305, InvalidInput, "invalid token for the MCP server";

    // ------------------------------------------------------ giong-compat
    /// A write that giong-compat's `Compat` had buffered failed earlier, so
    /// the stream cannot be written any more. The first call after the
    /// failure returned the kernel's own error; later ones return this.
    CompatWriteFailed = 1401, BrokenPipe, "an earlier buffered write failed";
    /// A write was attempted on a `Compat` stream after its sending
    /// direction was shut down (`poll_shutdown`, `poll_close`).
    CompatShutDown = 1402, BrokenPipe, "write after shutdown";
    /// A `Compat` setting is out of range. It panics with this code, since
    /// the value is a bug in the program.
    CompatConfig = 1403, InvalidInput, "invalid giong-compat setting";

    // --------------------------------------------------------- giong-tls
    /// No trusted certificate authority: none installed on the machine, or
    /// none given.
    NoTrustedRoots = 2001, NotFound, "no trusted certificate authorities";
    /// A certificate file or PEM data cannot be read or holds no
    /// certificate.
    BadCertificateData = 2002, InvalidData, "unreadable certificate data";
    /// A TLS server name is neither a DNS name nor an IP address.
    InvalidServerName = 2003, InvalidInput, "invalid TLS server name";
    /// The peer's certificate was rejected: expired, issued by an authority
    /// that is not trusted, or not valid for the name.
    TlsCertificate = 2004, InvalidData, "certificate rejected";
    /// The peer broke the TLS protocol or sent an alert.
    TlsProtocol = 2005, InvalidData, "TLS protocol error";
    /// The TLS handshake did not finish in time.
    TlsHandshakeTimeout = 2006, TimedOut, "TLS handshake timed out";
    /// The peer closed the connection during the TLS handshake.
    TlsHandshakeEof = 2007, UnexpectedEof, "connection closed during the TLS handshake";
    /// A TLS write failed or was cancelled, so the stream cannot send any
    /// more.
    TlsBroken = 2008, BrokenPipe, "TLS stream broken";
    /// Kernel TLS was required (`Ktls::Required`) and cannot be used: the
    /// kernel has no `tls` module, does not support a cipher suite the
    /// configuration allows, the socket refused it, or `TcpStream::recv` was
    /// already used on the stream.
    KtlsUnavailable = 2009, Unsupported, "kernel TLS is not available";
    /// The kernel refused a connection's TLS keys: after the handshake (the
    /// connection was closed), or new keys for a key update (nothing more
    /// can be sent).
    KtlsSetup = 2010, Other, "the kernel refused the TLS keys";
    /// The peer changed its TLS 1.3 keys and the kernel that encrypts the
    /// connection cannot take new keys (Linux before 6.14).
    KtlsKeyUpdate = 2011, Unsupported, "the kernel cannot change TLS keys";
    /// The connection has sent as many TLS records as its cipher allows under
    /// one key and cannot change keys (TLS 1.2, or TLS 1.3 on a kernel older
    /// than 6.14), so it sent `close_notify`.
    TlsKeysExhausted = 2012, ConnectionAborted, "TLS keys used up";
    /// A TLS setting cannot be applied to this acceptor or connector, such
    /// as client certificates on an acceptor made from a rustls
    /// configuration.
    TlsConfig = 2013, InvalidInput, "TLS setting not possible here";
    /// The TLS key vault was required (`KeyVault::Required`) and this
    /// machine has no memory protection keys: the CPU lacks PKU (arm64,
    /// x86 before Skylake-SP or Zen 3), the kernel or hypervisor does not
    /// expose it, or it runs under Valgrind.
    TlsKeyVaultUnavailable = 2014, Unsupported, "the TLS key vault is not available";
    /// Under `KeyVault::Required`, a connection's TLS keys could not go into
    /// the key vault: TLS 1.2, a FIPS cipher suite, a rustls configuration
    /// without secret extraction, or no memory for the vault. The
    /// connection was closed.
    TlsKeyVaultRefused = 2015, Unsupported, "TLS keys cannot go into the key vault";
    /// `GIONG_TLS_KX=post-quantum-only` is set and the peer has no
    /// post-quantum key exchange: a client that offered only classical
    /// groups (or TLS 1.2), or a server that refused a ClientHello offering
    /// only the post-quantum hybrids (X25519MLKEM768, SecP384r1MLKEM1024).
    /// The handshake failed.
    TlsNotPostQuantum = 2016, Unsupported, "the peer has no post-quantum key exchange";
    /// The process that was to hold a private key apart from the server
    /// (`Certificates::from_pem_isolated`) did not start: it could not be
    /// run, the key file cannot be read or does not hold a usable key, or
    /// the system cannot run it (it needs Linux).
    KeyProcessStart = 2030, Other, "the key process did not start";
    /// The process holding a private key apart from the server did not sign
    /// for a handshake: it exited, was killed, or did not answer in time. The
    /// handshake failed.
    KeyProcessLost = 2031, BrokenPipe, "the key process stopped answering";
    /// giong-http's `acme` client cannot start or go on as configured: a
    /// name that cannot have a certificate, terms of service not agreed to,
    /// or a state directory that cannot be used.
    AcmeConfig = 2040, InvalidInput, "automatic certificates cannot work as configured";
    /// The certificate authority could not be reached, or could not answer.
    /// The certificate in use stays in use, and the order is tried again.
    AcmeUnreachable = 2041, NotConnected, "the certificate authority cannot be reached";
    /// The certificate authority refused an order, or answered something
    /// that is not ACME.
    AcmeRefused = 2042, PermissionDenied, "the certificate authority refused";
    /// The certificate authority connected to a name on port 443 and did not
    /// find this server there.
    AcmeNotValidated = 2043, PermissionDenied, "the certificate authority could not check a name";
    /// A client connected to a server whose certificates come from an ACME
    /// authority (giong-http's `acme` feature) before the first one was
    /// issued. The handshake was refused.
    AcmeNoCertificate = 2044, NotConnected, "no certificate has been issued yet";
    /// This connection was the certificate authority checking a name of the
    /// server (TLS-ALPN-01). It has been answered and carries no data.
    AcmeCheck = 2045, ConnectionAborted, "a check by the certificate authority";
    /// A certificate has less than a sixth of its life left, and the
    /// attempts to renew it fail.
    AcmeExpiring = 2046, Other, "a certificate is about to expire and cannot be renewed";

    // ---------------------------------------------------- giong-postgres
    /// The configuration or connection URL is not valid.
    PostgresConfig = 3001, InvalidInput, "invalid PostgreSQL configuration";
    /// Opening a connection failed: name resolution, TCP, TLS, or the
    /// connect timeout.
    PostgresConnect = 3002, Other, "cannot connect to PostgreSQL";
    /// The server refused the credentials, or the authentication method is
    /// not supported.
    PostgresAuth = 3003, PermissionDenied, "PostgreSQL authentication failed";
    /// The server reported an error for a statement; its SQLSTATE says which.
    PostgresServer = 3004, Other, "PostgreSQL server error";
    /// A value could not be converted between Rust and PostgreSQL.
    PostgresType = 3005, InvalidData, "PostgreSQL type mismatch";
    /// `query_one` found no row, or more than one.
    PostgresRowCount = 3006, Other, "wrong number of rows";
    /// A result was larger than the configured maximum.
    PostgresTooLarge = 3007, Other, "PostgreSQL result too large";
    /// The connection is closed.
    PostgresClosed = 3008, ConnectionAborted, "PostgreSQL connection closed";
    /// No pooled connection became free in time.
    PostgresPoolTimeout = 3009, TimedOut, "PostgreSQL pool wait timed out";
    /// The server sent something that is not the PostgreSQL protocol.
    PostgresProtocol = 3010, InvalidData, "PostgreSQL protocol error";
    /// The statement cannot be sent this way, such as `BEGIN` on the
    /// connections a pool shares between tasks; nothing was sent.
    PostgresStatement = 3011, InvalidInput, "statement refused before sending";
    /// A `giong_postgres::Listener` may have missed notifications: its
    /// connection closed and a new one listens, or too many waited.
    PostgresNotificationsMissed = 3012, Other, "PostgreSQL notifications may have been missed";

    // ------------------------------------------------------- giong-mysql
    /// The configuration or connection URL is not valid.
    MysqlConfig = 3101, InvalidInput, "invalid MySQL configuration";
    /// Opening a connection failed: name resolution, TCP, TLS, or the
    /// connect timeout.
    MysqlConnect = 3102, Other, "cannot connect to MySQL";
    /// The server refused the credentials, or the authentication method is
    /// not supported or not safe on this connection.
    MysqlAuth = 3103, PermissionDenied, "MySQL authentication failed";
    /// The server reported an error for a statement; its number says which.
    MysqlServer = 3104, Other, "MySQL server error";
    /// A value could not be converted between Rust and MySQL.
    MysqlType = 3105, InvalidData, "MySQL type mismatch";
    /// `query_one` found no row or more than one, or `query_opt` more than
    /// one.
    MysqlRowCount = 3106, Other, "wrong number of rows";
    /// A result was larger than the configured maximum.
    MysqlTooLarge = 3107, Other, "MySQL result too large";
    /// The connection is closed.
    MysqlClosed = 3108, ConnectionAborted, "MySQL connection closed";
    /// No pooled connection became free in time.
    MysqlPoolTimeout = 3109, TimedOut, "MySQL pool wait timed out";
    /// The server sent something that is not the MySQL protocol.
    MysqlProtocol = 3110, InvalidData, "MySQL protocol error";
    /// The statement cannot be sent this way, such as `START TRANSACTION`
    /// on the connections a pool shares between tasks; nothing was sent.
    MysqlStatement = 3111, InvalidInput, "statement refused before sending";

    // ------------------------------------------------------- giong-redis
    /// The configuration or connection URL is not valid.
    RedisConfig = 3201, InvalidInput, "invalid Redis configuration";
    /// Opening a connection failed: name resolution, TCP, TLS, the
    /// handshake, or the connect timeout.
    RedisConnect = 3202, Other, "cannot connect to Redis";
    /// The server refused the user name or password.
    RedisAuth = 3203, PermissionDenied, "Redis authentication failed";
    /// The server answered a command with an error, such as `WRONGTYPE`.
    RedisServer = 3204, Other, "Redis server error";
    /// A reply could not be converted to the Rust type asked for.
    RedisType = 3205, InvalidData, "Redis type mismatch";
    /// The command cannot be sent this way, such as `MULTI` or a blocking
    /// command on a connection other tasks share; nothing was sent.
    RedisCommand = 3206, InvalidInput, "command refused before sending";
    /// A reply was larger than the configured maximum.
    RedisTooLarge = 3207, Other, "Redis reply too large";
    /// The connection is closed.
    RedisClosed = 3208, ConnectionAborted, "Redis connection closed";
    /// No pooled connection became free in time.
    RedisPoolTimeout = 3209, TimedOut, "Redis pool wait timed out";
    /// The server sent something that is not RESP.
    RedisProtocol = 3210, InvalidData, "Redis protocol error";
    /// The reply did not arrive within the response timeout.
    RedisTimeout = 3211, TimedOut, "Redis reply timed out";
    /// The keys of a command, or of an atomic pipeline, are in different
    /// hash slots of a Redis Cluster; nothing was sent.
    RedisCrossSlot = 3212, InvalidInput, "keys in different cluster slots";
    /// A Redis Cluster could not serve the command: no node serves its
    /// slot, it was redirected too often, or the cluster's slot map could
    /// not be read.
    RedisCluster = 3213, Other, "Redis Cluster unavailable";

    // -------------------------------------------- giong-quic (prototype)
    /// A giong-quic configuration was refused: a TLS configuration that
    /// allows no TLS 1.3, has no ALPN protocol, or a transport setting out of
    /// range.
    QuicConfig = 3601, InvalidInput, "invalid QUIC configuration";
    /// A QUIC connection could not be set up: no answer, a refused
    /// handshake, a certificate not valid for the name, or no common ALPN.
    QuicConnect = 3602, Other, "cannot set up the QUIC connection";
    /// An established QUIC connection is gone: closed by the peer or by this
    /// side, timed out, or reset.
    QuicConnectionLost = 3603, ConnectionAborted, "the QUIC connection was lost";
    /// The peer reset a stream it was sending, or stopped one this side was
    /// sending, with an application error code.
    QuicStreamReset = 3604, ConnectionReset, "the QUIC stream was reset";
    /// The server refused the 0-RTT data a stream was opened in: nothing of
    /// that stream reached the application, and the request can be sent
    /// again on a new stream.
    QuicEarlyDataRejected = 3605, ConnectionRefused, "the server refused the 0-RTT data";
    // -------------------------------------------------------- giong-grpc
    /// A metadata name or value cannot be sent as written: a name that is
    /// not lowercase letters, digits, `-`, `_` and `.`, a name gRPC keeps
    /// for itself (`grpc-` and the HTTP fields), or a text value with
    /// bytes outside printable ASCII.
    GrpcInvalidMetadata = 4101, InvalidInput, "invalid gRPC metadata";
    /// A gRPC message is larger than the limit of the side that reads or
    /// writes it. The call ends with `RESOURCE_EXHAUSTED`.
    GrpcMessageTooLarge = 4102, InvalidData, "gRPC message too large";
    /// The other end broke the gRPC protocol: a message cut short, a
    /// frame flag other than 0 or 1, a response without `grpc-status`, a
    /// content type that is not `application/grpc`, a `grpc-timeout` that
    /// does not parse, or compressed data that does not inflate.
    GrpcProtocol = 4103, InvalidData, "gRPC protocol error";
    /// A message is compressed with an encoding this side does not have
    /// (only `gzip` and `identity` are supported). The call ends with
    /// `UNIMPLEMENTED`.
    GrpcEncoding = 4104, Unsupported, "unsupported gRPC message encoding";
    /// A gRPC message is not valid protobuf for its type; the message
    /// carries the giong-proto code that says why.
    GrpcDecode = 4105, InvalidData, "gRPC message is not valid protobuf";
    /// The connection for a gRPC call could not be opened, or broke
    /// before the call ended. The call ends with `UNAVAILABLE`.
    GrpcTransport = 4106, ConnectionAborted, "gRPC connection failed";
    /// The address given to a gRPC channel is not an `http` or `https`
    /// URL with a host.
    GrpcEndpoint = 4107, InvalidInput, "invalid gRPC endpoint";
    /// A gRPC call did not end within its deadline. The call ends with
    /// `DEADLINE_EXCEEDED`.
    GrpcDeadline = 4108, TimedOut, "gRPC deadline exceeded";
    /// A gRPC call was cancelled before it ended: the client dropped it
    /// or reset its stream. The call ends with `CANCELLED`.
    GrpcCancelled = 4109, ConnectionAborted, "gRPC call cancelled";
    /// The server has no such gRPC service or method. The call ends with
    /// `UNIMPLEMENTED`.
    GrpcUnimplemented = 4110, Unsupported, "gRPC method not found";

    // -------------------------------------------------- giong-mcp-server
    /// A tool of an MCP server cannot be declared as written: two tools
    /// share a name, an argument type has no named fields, or a name is
    /// given for an argument that does not exist. It panics with this code
    /// where the server is built, since the declaration is a bug in the
    /// program.
    McpServerInvalid = 4500, InvalidInput, "invalid MCP server declaration";
    /// A tool was called with arguments it does not take: one is missing,
    /// unknown or of another type. The model reads which, and may call
    /// again.
    McpServerArguments = 4501, InvalidInput, "the arguments do not fit";
    /// A tool failed with an error that is not for the model, or panicked.
    /// The cause is in the server's log.
    McpServerFailed = 4502, Other, "the call failed";
    /// A tool answered with something other than what `Tool::returns`
    /// declares. The answer is not sent; the log says what is wrong with
    /// it.
    McpServerOutput = 4503, InvalidData, "the tool's answer is not what it declares";
    /// The answer to an MCP request is larger than giong-mcp-server sends
    /// (4 MiB).
    McpServerAnswerTooLarge = 4504, InvalidData, "the MCP answer is too large";
    /// What a client held for a call that asked its user (`Call::ask`) is
    /// not signed by this server, belongs to another call, or is too old.
    McpServerState = 4505, InvalidInput, "the state of the call cannot be used";
}

impl Code {
    /// The page about this code: what it means, why it happens and how to
    /// fix it.
    pub fn url(self) -> String {
        format!("{DOCS}/E{:04}.md", self.number())
    }
}

impl fmt::Display for Code {
    /// `GIONG-E0102`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GIONG-E{:04}", self.number())
    }
}

/// An error giong raised, with its [`Code`], what went wrong, and how to fix
/// it.
///
/// It travels inside an [`io::Error`] (`From<Error> for io::Error` gives it
/// the code's [`kind`](Code::kind)); [`code`] finds it again. Shown as
/// `GIONG-E0102: <what went wrong>. Fix: <how to fix it> See <url>`.
pub struct Error {
    code: Code,
    message: Cow<'static, str>,
    fix: Cow<'static, str>,
    source: Option<Box<dyn StdError + Send + Sync>>,
    /// `source` is a companion crate's error that formats itself, code
    /// included; see [`Error::wrap`].
    wrapped: bool,
}

impl Error {
    /// An error with `code`. `message` says what went wrong, without a
    /// final full stop; `fix` says what to do about it, in one or two
    /// sentences.
    pub fn new(
        code: Code,
        message: impl Into<Cow<'static, str>>,
        fix: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            fix: fix.into(),
            source: None,
            wrapped: false,
        }
    }

    /// The same error, caused by `source` (often the kernel's error, so its
    /// `raw_os_error` stays reachable through [`std::error::Error::source`]).
    pub fn with_source(mut self, source: impl Into<Box<dyn StdError + Send + Sync>>) -> Self {
        self.source = Some(source.into());
        self.wrapped = false;
        self
    }

    /// Carries a companion crate's own error type, which already shows the
    /// code, what went wrong and the link, under `code`. It is shown exactly
    /// as `error` shows itself, and [`get_ref`](Self::get_ref) returns it.
    pub fn wrap(code: Code, error: impl StdError + Send + Sync + 'static) -> Self {
        Self {
            code,
            message: Cow::Borrowed(""),
            fix: Cow::Borrowed(""),
            source: Some(Box::new(error)),
            wrapped: true,
        }
    }

    /// The code.
    pub fn code(&self) -> Code {
        self.code
    }

    /// What went wrong.
    pub fn message(&self) -> Cow<'_, str> {
        match (&self.source, self.wrapped) {
            (Some(inner), true) => Cow::Owned(inner.to_string()),
            _ => Cow::Borrowed(&self.message),
        }
    }

    /// How to fix it; empty for a [wrapped](Self::wrap) error, whose
    /// message says it.
    pub fn fix(&self) -> &str {
        &self.fix
    }

    /// The error passed to [`wrap`](Self::wrap), for downcasting to the
    /// companion crate's type.
    pub fn get_ref(&self) -> Option<&(dyn StdError + Send + Sync + 'static)> {
        match (&self.source, self.wrapped) {
            (Some(inner), true) => Some(inner.as_ref()),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let (Some(inner), true) = (&self.source, self.wrapped) {
            return fmt::Display::fmt(inner, f);
        }
        write!(f, "{}: {}.", self.code, self.message)?;
        if !self.fix.is_empty() {
            write!(f, " Fix: {}", self.fix)?;
        }
        write!(f, " See {}", self.code.url())
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // What `main` prints when it returns this error. A wrapped error's
        // message already says how to fix it and is its own source, so
        // neither is shown twice.
        let mut d = f.debug_struct("Error");
        d.field("code", &self.code)
            .field("message", &self.message());
        if !self.fix.is_empty() {
            d.field("fix", &self.fix);
        }
        match (&self.source, self.wrapped) {
            (Some(source), false) => d.field("source", source),
            _ => &mut d,
        };
        d.finish()
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match (&self.source, self.wrapped) {
            // The wrapped error is this error, shown the same way; its
            // cause is the next one down.
            (Some(inner), true) => inner.source(),
            (Some(source), false) => Some(source.as_ref()),
            (None, _) => None,
        }
    }
}

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        io::Error::new(e.code.kind(), e)
    }
}

/// An [`io::Error`] carrying a new [`Error`], for giong's own errors.
pub(crate) fn raise(
    code: Code,
    message: impl Into<Cow<'static, str>>,
    fix: impl Into<Cow<'static, str>>,
) -> io::Error {
    let e = Error::new(code, message, fix);
    // What `grant::is_refusal` looks for.
    #[cfg(feature = "unstable-grants")]
    if matches!(code, Code::GrantDenied | Code::SecretDenied) {
        return e.with_source(crate::grant::Refusal(code)).into();
    }
    e.into()
}

/// Writes a line to stderr, if somebody still reads that. `eprintln!` panics
/// when nobody does (whatever read the pipe has ended), which would take the
/// worker or the task down that had something to say.
pub(crate) fn say(line: fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = io::stderr().write_all(format!("{line}\n").as_bytes());
}

/// The code of an error giong raised, or `None` for one it passed on (from
/// the kernel, say) or that came from elsewhere.
///
/// Looks at `err` and then down its chain of
/// [`source`](std::error::Error::source)s, so it also finds the code when
/// another error wraps giong's.
pub fn code(err: &io::Error) -> Option<Code> {
    let mut next: Option<&(dyn StdError + 'static)> = Some(err.get_ref()?);
    while let Some(e) = next {
        if let Some(e) = e.downcast_ref::<Error>() {
            return Some(e.code);
        }
        if let Some(e) = e.downcast_ref::<io::Error>() {
            next = e.get_ref().map(|inner| inner as &(dyn StdError + 'static));
            continue;
        }
        next = e.source();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_unique_and_round_trip() {
        let mut seen = std::collections::HashSet::new();
        for &code in Code::ALL {
            assert!(seen.insert(code.number()), "{code} is used twice");
            assert_eq!(Code::from_number(code.number()), Some(code));
            assert!(!code.summary().is_empty());
        }
        assert!(Code::ALL.windows(2).all(|w| w[0] < w[1]), "keep ALL sorted");
        assert_eq!(Code::from_number(0), None);
    }

    #[test]
    fn shows_code_message_fix_and_link() {
        let e = Error::new(
            Code::HostNotFound,
            "no address found for db.internal",
            "check the spelling.",
        );
        assert_eq!(
            e.to_string(),
            "GIONG-E0102: no address found for db.internal. Fix: check the spelling. See \
             https://github.com/giong-run/Giong/blob/main/docs/errors/E0102.md"
                .replace("blob/main", concat!("blob/v", env!("CARGO_PKG_VERSION")))
        );
        let io: io::Error = e.into();
        assert_eq!(io.kind(), io::ErrorKind::NotFound);
        assert_eq!(code(&io), Some(Code::HostNotFound));
    }

    #[test]
    fn finds_the_code_down_the_chain() {
        let inner: io::Error = Error::new(Code::DnsTimeout, "no answer", "retry.").into();
        let outer = io::Error::other(inner);
        assert_eq!(code(&outer), Some(Code::DnsTimeout));
        assert_eq!(code(&io::Error::from(io::ErrorKind::NotFound)), None);
        assert_eq!(code(&io::Error::other("plain")), None);
    }

    #[derive(Debug)]
    struct Companion;
    impl fmt::Display for Companion {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("GIONG-E3003: refused")
        }
    }
    impl StdError for Companion {}

    #[test]
    fn a_wrapped_error_shows_itself() {
        let e = Error::wrap(Code::PostgresAuth, Companion);
        assert_eq!(e.to_string(), "GIONG-E3003: refused");
        assert!(e.get_ref().unwrap().downcast_ref::<Companion>().is_some());
        assert!(e.source().is_none());
        // What `main` prints: the message once, no empty fix.
        assert_eq!(
            format!("{e:?}"),
            "Error { code: PostgresAuth, message: \"GIONG-E3003: refused\" }"
        );
        let io = io::Error::new(io::ErrorKind::PermissionDenied, e);
        assert_eq!(code(&io), Some(Code::PostgresAuth));
    }

    #[test]
    fn the_source_stays_reachable() {
        let os = io::Error::from_raw_os_error(libc::EPERM);
        let e = Error::new(Code::IoUringUnavailable, "blocked", "allow it.").with_source(os);
        let source = e.source().unwrap().downcast_ref::<io::Error>().unwrap();
        assert_eq!(source.raw_os_error(), Some(libc::EPERM));
    }
}
