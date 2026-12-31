//! A sandbox that keeps io_uring: [`Builder::sandbox`](crate::Builder::sandbox).
//!
//! A server that is compromised (a bug in a handler, a parser, a dependency)
//! can do whatever its process can. The usual answer on Linux is to shrink the
//! process after start-up with seccomp, but io_uring's operations (`openat`,
//! `connect`, `unlinkat`, ...) run inside the kernel without passing through
//! seccomp, which is why container runtimes block io_uring outright. giong's
//! sandbox restricts io_uring itself instead, so a service keeps its speed.
//!
//! The sandbox is made of layers, each applied where the kernel has it:
//!
//! - [`Layer::RingRestrictions`] (every kernel giong's io_uring driver runs
//!   on, Linux 6.0 and newer): each worker's ring is created disabled,
//!   limited to the operations giong submits for what the sandbox allows
//!   (`IORING_REGISTER_RESTRICTIONS`), then enabled. The limit cannot be
//!   lifted: an operation outside it fails in the kernel with `EACCES`.
//! - [`Layer::TaskRestrictions`] (Linux 7.0): the same limit on every ring a
//!   covered thread, or any thread it starts later, creates from then on, so
//!   that a compromised process cannot make a ring of its own without it.
//!   giong sets `PR_SET_NO_NEW_PRIVS` on the thread first, as the kernel
//!   requires.
//! - [`Layer::OpenFilters`] (Linux 7.0, only for [`FileAccess::ReadOnly`]):
//!   classic BPF filters on `openat` and `openat2` that refuse an open for
//!   writing, creating or truncating, on the workers' rings and on new rings.
//! - `Layer::ConnectFilters` (Linux 7.2.11, feature `unstable-grants`, only
//!   on the io_uring driver and with an effect manifest whose connect rules
//!   are all addresses and ranges): a classic BPF filter on io_uring's
//!   `connect` that lets a ring reach only those addresses and ports (and
//!   Unix sockets), from start-up.
//!   [`seal`] then refuses `connect(2)` on an io_uring runtime, so that the
//!   rings are the only way to connect. Kernels from 7.2 to 7.2.10 gave the
//!   filter a zeroed end of some IPv6 addresses (CVE-2026-99042): giong uses
//!   no connect filter there, and Landlock keeps connects to the manifest's
//!   ports.
//!
//! Covered threads are the thread that calls [`Runtime::run`] or
//! [`Builder::block_on`], every worker, and every thread they or giong's
//! thread pools start after. The kernel keeps these restrictions for the life
//! of each thread: they outlive the runtime and cannot be lifted. Child
//! processes inherit the per-task restrictions too, except that `execve` on
//! Linux 7.0 to 7.1.7 drops them from a thread that has used io_uring
//! (CVE-2026-80713, fixed in 7.1.8 and 7.2; a sealed process cannot
//! `execve`). A child with a sandbox of its own that allows less adds
//! filters to what it inherited.
//!
//! What the sandbox allows:
//!
//! - every operation giong performs on a descriptor the process already has
//!   (sockets, files, pipes): receiving, sending, reading, writing, accepting,
//!   connecting, closing, `fsync`, `fallocate`, reading an open file's
//!   metadata (`statx`, which the kernel layers therefore allow by path too;
//!   giong refuses a `metadata` by path itself);
//! - operations by path (opening, `metadata`, creating directories, removing,
//!   renaming) only as far as [`FileAccess`] allows, [`FileAccess::None`] by
//!   default. giong refuses the others itself, before the kernel is asked,
//!   with [`Code::SandboxDenied`] and the rule that refused it.
//!
//! Until it is sealed, the sandbox restricts io_uring only: system calls
//! made directly (by `std::fs`, a C library, or the epoll driver's thread
//! pool) are not limited by it. Binding a Unix socket, which makes a file, is
//! such a call, refused before the seal only where an effect manifest names
//! the directories the process may change. [`seal`], called once start-up is done
//! (listeners bound, files and pools opened), adds the layers that cover
//! them, on every thread of the process at once, then proves them:
//!
//! - [`Layer::Landlock`] (Landlock ABI 8): access by path follows
//!   [`FileAccess`] wherever an operation runs, in a system call, inline in
//!   io_uring or on io_uring's kernel workers; [`Network::None`] also
//!   refuses binding and connecting TCP sockets;
//! - [`Layer::Seccomp`]: the system calls through which a process reaches
//!   past its rings are refused ("the ring is the only door"): running a
//!   program, reading another process, new rings, mounts, namespaces,
//!   modules and the rest of the kernel's administrative surface, operations
//!   by path beyond [`FileAccess`], changes of the mode, owner, times and
//!   extended attributes of a file that is open (without
//!   [`FileAccess::ReadWrite`]), and new sockets beyond [`Network`];
//! - [`Layer::SelfProof`]: [`seal`] then tries forbidden operations, by
//!   system call and on every worker's ring, inline and on io_uring's
//!   kernel workers, and fails with [`Code::SandboxProofFailed`] if any of
//!   them is not refused, so that "configured" becomes "checked on this
//!   machine".
//!
//! A sealed process cannot run another program, so [`seal`] also closes
//! CVE-2026-80713 (Linux 7.0 to 7.1.7 drop per-task io_uring restrictions
//! across `execve`); [`Report::advisories`] names the kernel bugs that
//! concern a sandbox on the running kernel, and whether they are closed.
//!
//! Three modes say what happens when a layer cannot be applied:
//! [`Sandbox::require`] fails start with [`Code::SandboxUnavailable`],
//! [`Sandbox::best_effort`] applies what it can and says on stderr what it
//! could not, and [`Sandbox::audit`] applies nothing and logs what would be
//! refused, to write the rules of a service without breaking it.
//! [`report`] says what a worker got.
//!
//! ```no_run
//! use giong::sandbox::{FileAccess, Sandbox};
//!
//! giong::Builder::new()
//!     .sandbox(Sandbox::best_effort().files(FileAccess::ReadOnly))
//!     .build()?
//!     .run(|_| async {
//!         // Serving static files works; writing one is refused.
//!         let _ = giong::fs::read("static/index.html").await;
//!         assert!(giong::fs::write("static/x", &b"no"[..]).await.is_err());
//!     })?;
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! Without [`Builder::sandbox`] nothing of this runs: the builder stores
//! `None`, and no operation pays for it.
//!
//! [`Code::SandboxDenied`]: crate::error::Code::SandboxDenied
//! [`Code::SandboxProofFailed`]: crate::error::Code::SandboxProofFailed
//! [`Code::SandboxUnavailable`]: crate::error::Code::SandboxUnavailable
//! [`Runtime::run`]: crate::Runtime::run
//! [`Builder::block_on`]: crate::Builder::block_on
//! [`Builder::sandbox`]: crate::Builder::sandbox

use std::collections::HashSet;
use std::ffi::CStr;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;

use crate::error::{Code, Error};

#[cfg(feature = "unstable-grants")]
pub(crate) mod effects;
#[cfg(target_os = "linux")]
mod landlock;
#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "linux")]
mod seal;
#[cfg(target_os = "linux")]
mod seccomp;

/// What a runtime's sandbox allows, and what happens when the kernel lacks
/// a layer. Given to [`Builder::sandbox`](crate::Builder::sandbox).
///
/// Built with [`require`](Self::require), [`best_effort`](Self::best_effort)
/// or [`audit`](Self::audit), then narrowed or widened with its methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "a sandbox does nothing until it is given to Builder::sandbox"]
pub struct Sandbox {
    mode: Mode,
    files: FileAccess,
    network: Network,
    /// Of a runtime with the effect manifest of the process: the
    /// [`FileAccess`] it was given, where `files` is what the start-up layers
    /// let through for the manifest. Set by [`effects`].
    #[cfg(feature = "unstable-grants")]
    own: Option<FileAccess>,
}

/// What a [`Sandbox`] does when the kernel lacks a layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// Every layer the sandbox needs must be applied, or the runtime does not
    /// start ([`Sandbox::require`]).
    Require,
    /// The layers the kernel has are applied; the others are reported
    /// ([`Sandbox::best_effort`]).
    BestEffort,
    /// Nothing is applied; what would be refused is logged
    /// ([`Sandbox::audit`]).
    Audit,
}

/// Which operations by path a [`Sandbox`] allows through giong.
///
/// Operations on descriptors the process already has (reading and writing an
/// open file) are not limited by it, with one exception: once [`seal`]ed, a
/// process sets the mode, owner, times and extended attributes of an open
/// file only with [`FileAccess::ReadWrite`] (see [`seal`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
#[non_exhaustive]
pub enum FileAccess {
    /// No operation by path: no open, no metadata, no change. The default.
    #[default]
    None,
    /// Opening files for reading and reading their metadata. Opening for
    /// writing, creating, truncating, removing, renaming and creating
    /// directories are refused. Enforced by the kernel through
    /// [`Layer::OpenFilters`] (Linux 7.0).
    ReadOnly,
    /// Every operation by path giong has.
    ReadWrite,
}

/// What a sealed process may still do on the network (see [`seal`]): the
/// sockets it has before [`seal`] keep working either way, listeners keep
/// accepting.
///
/// Before [`seal`] it changes nothing: io_uring's rings never create
/// sockets under a sandbox, and giong's own sockets come from system calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Network {
    /// New outgoing connections are allowed, on Unix, IPv4 and IPv6 sockets
    /// of the stream, datagram and sequenced-packet types: database pools
    /// can reconnect, HTTP clients can connect. Raw, packet and netlink
    /// sockets are refused. The default.
    #[default]
    Connect,
    /// No new socket after [`seal`]: no `socket`, `connect`, `bind` or
    /// `listen` (`EPERM`), nor a TCP bind or connect through io_uring
    /// (Landlock, `EACCES`). For a service whose connections all exist, or
    /// arrive, by then. A pair of connected Unix streams can still be made
    /// (`UnixStream::pair`), and leads nowhere else; one of datagram sockets
    /// cannot. Datagrams sent from an existing UDP or Unix datagram socket to
    /// a new address are not refused.
    None,
}

impl Sandbox {
    /// A sandbox that must be applied whole: the runtime fails to start, with
    /// [`Code::SandboxUnavailable`],
    /// on a kernel or platform that lacks a layer it needs. Allows
    /// [`FileAccess::None`] until [`files`](Self::files) says otherwise.
    ///
    /// Needs Linux 7.0 for now: without [`Layer::TaskRestrictions`] a
    /// compromised process could create a ring that is not restricted.
    pub fn require() -> Self {
        Self {
            mode: Mode::Require,
            files: FileAccess::None,
            network: Network::Connect,
            #[cfg(feature = "unstable-grants")]
            own: None,
        }
    }

    /// A sandbox applied as far as the kernel allows: each layer the kernel
    /// lacks is said once on stderr and shows as
    /// [`LayerState::Unavailable`] in [`report`]. Allows [`FileAccess::None`]
    /// until [`files`](Self::files) says otherwise.
    pub fn best_effort() -> Self {
        Self {
            mode: Mode::BestEffort,
            files: FileAccess::None,
            network: Network::Connect,
            #[cfg(feature = "unstable-grants")]
            own: None,
        }
    }

    /// A sandbox that refuses nothing and restricts nothing: each operation it
    /// would refuse is logged once on stderr as one JSON line
    /// (`{"giong":"sandbox-audit",...}`), with the rule and the path. Use it to
    /// find the [`FileAccess`] a service needs, then switch to
    /// [`require`](Self::require) or [`best_effort`](Self::best_effort).
    /// Those are the operations by path made through giong. System calls that
    /// a [`seal`] would refuse, such as a change of an open file's mode, go to
    /// the kernel's audit log instead.
    pub fn audit() -> Self {
        Self {
            mode: Mode::Audit,
            files: FileAccess::None,
            network: Network::Connect,
            #[cfg(feature = "unstable-grants")]
            own: None,
        }
    }

    /// Sets which operations by path are allowed (see [`FileAccess`]).
    pub fn files(mut self, access: FileAccess) -> Self {
        self.files = access;
        self
    }

    /// Sets what a sealed process may still do on the network (see
    /// [`Network`]); [`Network::Connect`] by default.
    pub fn network(mut self, network: Network) -> Self {
        self.network = network;
        self
    }

    /// What a sealed process may still do on the network.
    pub fn network_access(&self) -> Network {
        self.network
    }

    /// The mode this sandbox was built with.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The operations by path it allows.
    pub fn file_access(&self) -> FileAccess {
        self.files
    }
}

/// A layer of the sandbox (see the [module documentation](self)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Layer {
    /// The worker's own ring is limited to the operations giong submits
    /// (`IORING_REGISTER_RESTRICTIONS`).
    RingRestrictions,
    /// Every ring the thread creates from now on is limited the same way
    /// (Linux 7.0's per-task io_uring restrictions).
    TaskRestrictions,
    /// Opens for writing are refused by classic BPF filters on `openat` and
    /// `openat2` (Linux 7.0's `IORING_REGISTER_BPF_FILTER`).
    OpenFilters,
    /// Connects on the rings reach only the addresses of the effect
    /// manifest ([`Builder::effects`](crate::Builder::effects)), by a classic
    /// BPF filter on io_uring's `connect` (Linux 7.2.11), and the seal leaves
    /// no other way to connect. Only for a manifest whose connect rules are
    /// all addresses and ranges. `unstable-grants`.
    #[cfg(feature = "unstable-grants")]
    ConnectFilters,
    /// Access by path and TCP ports follow the sandbox in a Landlock domain
    /// on every thread ([`seal`]; Landlock ABI 8).
    Landlock,
    /// The system calls that reach past the rings are refused on every
    /// thread ([`seal`]).
    Seccomp,
    /// [`seal`] tried forbidden operations and each was refused.
    SelfProof,
}

/// How a [`Layer`] went.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LayerState {
    /// The kernel enforces it.
    Applied,
    /// Not needed here: a worker on the epoll driver has no ring to restrict,
    /// and only [`FileAccess::ReadOnly`] needs [`Layer::OpenFilters`].
    NotNeeded,
    /// The kernel or the platform does not have it. The detail says why.
    Unavailable,
    /// Not applied, because the sandbox is in audit mode.
    Audit,
}

/// One line of a [`Report`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LayerReport {
    /// The layer.
    pub layer: Layer,
    /// How it went.
    pub state: LayerState,
    /// What was done, or why it could not be, in a sentence.
    pub detail: String,
}

/// What the sandbox of the current worker's runtime got: see [`report`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Report {
    /// The sandbox's mode.
    pub mode: Mode,
    /// The operations by path it allows. In a sealed process with an effect
    /// manifest, which holds for all its runtimes, those that the seal left
    /// the process outside the manifest's directories: where these are more
    /// than this runtime's sandbox allows, giong refuses it the rest by the
    /// path, and the kernel does not.
    pub files: FileAccess,
    /// Every layer, applied or not, in the order of [`Layer`]. The layers
    /// of [`seal`] ([`Layer::Landlock`], [`Layer::Seccomp`],
    /// [`Layer::SelfProof`]) appear once it has run.
    pub layers: Vec<LayerReport>,
    /// What a sealed process may still do on the network.
    pub network: Network,
    /// The kernel bugs that concern this sandbox on the running kernel,
    /// going by its version (a distribution kernel may carry a fix without
    /// a new version), and whether a layer closes each.
    pub advisories: Vec<Advisory>,
}

/// A kernel bug that concerns a sandbox on the running kernel: see
/// [`Report::advisories`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Advisory {
    /// The advisory, such as `"CVE-2026-80713"`.
    pub id: &'static str,
    /// What the bug lets a compromised process do here, in a sentence.
    pub summary: &'static str,
    /// `true` when a layer that is applied closes the hole.
    pub mitigated: bool,
    /// What closes it, or what would, in a sentence.
    pub mitigation: &'static str,
}

impl Report {
    /// The line for `layer`.
    pub fn layer(&self, layer: Layer) -> Option<&LayerReport> {
        self.layers.iter().find(|l| l.layer == layer)
    }

    /// `true` when every layer is applied or not needed.
    pub fn is_complete(&self) -> bool {
        self.layers
            .iter()
            .all(|l| matches!(l.state, LayerState::Applied | LayerState::NotNeeded))
    }
}

/// What the sandbox of the current worker's runtime got, or `None` when the
/// runtime has no sandbox.
///
/// # Panics
///
/// Outside a giong runtime, with
/// [`Code::NotInRuntime`].
pub fn report() -> Option<Report> {
    let mut report = crate::runtime::with_worker(|w| w.sandbox().map(|s| s.report.clone()))?;
    let sealed = sealed_lines();
    #[cfg(feature = "unstable-grants")]
    if let (Some(_), Some(left)) = (effects::get(), LEFT.get()) {
        report.files = *left;
    }
    report.layers.extend(sealed);
    report.advisories = advisories(&report);
    Some(report)
}

/// The report lines of [`seal`], once it has run: Landlock and seccomp,
/// then the self-proof.
static SEALED: Mutex<Vec<LayerReport>> = Mutex::new(Vec::new());

/// What [`seal`] left the process outside a manifest's directories, if it took
/// anything away.
#[cfg(feature = "unstable-grants")]
static LEFT: std::sync::OnceLock<FileAccess> = std::sync::OnceLock::new();

fn sealed_lines() -> Vec<LayerReport> {
    SEALED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// `true` once [`seal`] has run in this process.
fn is_sealed() -> bool {
    !SEALED.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

/// Set by the seal that takes away the right to open files, before it does:
/// who is refused a file then always finds it set.
static FILES_CLOSED: AtomicBool = AtomicBool::new(false);

/// `true` once a [`seal`] with [`FileAccess::None`] has taken (or is about to
/// take) away the right to open files, other than those of an effect
/// manifest. For this workspace's crates, not part of the API.
#[doc(hidden)]
pub fn cannot_open_files() -> bool {
    FILES_CLOSED.load(Ordering::Acquire)
}

/// Whether a seal of `sandbox` takes away the right to open files.
fn closes_files(sandbox: &Sandbox) -> bool {
    cfg!(target_os = "linux")
        && sandbox.mode != Mode::Audit
        && baseline(sandbox) == FileAccess::None
}

/// What [`before_seal`] was given, with the capability grants of the work that
/// gave it.
type Asked = Vec<crate::companion::Kept<fn()>>;

/// `None` once a seal has called it.
static BEFORE_SEAL: Mutex<Option<Asked>> = Mutex::new(Some(Asked::new()));

/// Has [`seal`] call `f`, once, before it takes away the right to open files:
/// for what is read from files only when it is needed, which can be after the
/// seal. When it has called what it was given already, `f` is called here,
/// where it may open files no more ([`cannot_open_files`]). `f` runs on a
/// worker, so it must be quick, and it must not panic. It runs under the
/// capability grants that are in force here, not under those of whoever seals
/// the process: this function is anybody's to call. For this workspace's
/// crates, not part of the API.
#[doc(hidden)]
pub fn before_seal(f: fn()) {
    let mut asked = BEFORE_SEAL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(asked) = &mut *asked {
        return asked.push(crate::companion::Kept::new(f));
    }
    drop(asked);
    f();
}

/// Opens and reads what is asked for later, before a seal of `sandbox` takes
/// away the right to. Two seals at once: neither goes on before it is done.
fn keep_files(sandbox: &Sandbox) {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    if !closes_files(sandbox) || is_sealed() {
        return;
    }
    let _others_wait = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    crate::observe::keep_files();
    // Not under the lock of the list: `f` may call `before_seal` itself.
    let mut list = BEFORE_SEAL.lock().unwrap_or_else(|e| e.into_inner());
    let asked = list.take();
    drop(list);
    for mut f in asked.into_iter().flatten() {
        f.attempt(|f| f());
    }
}

/// Seals the current runtime's process: applies the sandbox's last layers
/// to every thread at once, then proves them. Call it once start-up is done,
/// when listeners are bound and the files and pools the service needs are
/// open: from then on the process cannot run another program, read another
/// process, create a ring, mount, load a module, or reach a path or open a
/// socket beyond what [`Builder::sandbox`](crate::Builder::sandbox) allows
/// ([`FileAccess`], [`Network`]).
///
/// Start every helper process the service needs before sealing: after it,
/// nothing can run a program, so a child started later (a TLS key process
/// for certificates kept out of the server, a `Command`) fails with `EPERM`.
/// Children started before keep running. The same holds for rings: the
/// workers' rings are made at start-up, but anything that would make one
/// later (a second runtime, a worker started after the seal) fails. A
/// process under LeakSanitizer cannot check for leaks at exit once sealed,
/// because LeakSanitizer attaches to the process with `ptrace`; run sealed
/// processes with `ASAN_OPTIONS=detect_leaks=0`.
///
/// With [`FileAccess::None`] the process can open no file from then on, so
/// the seal first sees to what giong's crates read later:
///
/// * What says how much memory is left (`/proc/meminfo` and the memory limits
///   and use of the process's cgroups) stays open for reading, so that a
///   server started after the seal still refuses new connections when memory
///   runs out (giong-http's `Server::min_free_memory`). So do the process's
///   figures in [`metrics`](crate::metrics).
/// * giong-mcp's figures and limits stay readable for a server started before
///   the seal.
/// * The machine's certificate authorities are read, if a client that may
///   need them was made before the seal: giong-http's client, a Postgres or
///   MySQL pool for a server on another machine, a `rediss://` URL, giong-web's
///   `Otlp` with an `https` collector, or
///   `giong_tls::TlsConnector::with_system_roots`. Each worker can then make
///   its own later. A service that makes its first one after the seal is told
///   so by the error.
///
/// With less than [`FileAccess::ReadWrite`], nothing sets the mode, owner,
/// times and extended attributes of a file any more, also of one that is
/// open: `File::set_permissions`, `File::set_times` and `fchown` fail with
/// `EPERM`, so call them before. An open file can still be read and written
/// as it was opened. An effect manifest with a directory to write in changes
/// this where Landlock is applied: Landlock has no rule for these changes, so
/// they are then allowed for every file, inside that directory or not.
///
/// Files of the service's own are its to read before: a database URL that
/// names a CA file (`sslrootcert`, `ssl-ca`, `cacert`) reads it when it is
/// parsed, so parse it once and clone the `Config` for each worker.
/// `giong_http::acme` writes each renewed certificate to its state directory
/// and needs [`FileAccess::ReadWrite`].
///
/// The layers ([`Layer::Landlock`], [`Layer::Seccomp`]) are those of the
/// [module documentation](self); like the others, they cannot be lifted.
/// Then the self-proof ([`Layer::SelfProof`]) tries what they forbid: by
/// system call (running a program, a new ring, reading the process's
/// memory, new namespaces, an open, a removal and a change of an open file's
/// mode beyond [`FileAccess`], a socket and a pair of sockets beyond
/// [`Network`]) and on every worker's ring, inline and with `IOSQE_ASYNC` on
/// io_uring's kernel workers (an open, a new socket). Each must fail with
/// `EPERM` or `EACCES`. None of them can do harm when it is not refused: they
/// name a path that does not exist, a descriptor that is not open,
/// `/dev/null`, and a directory such as `/dev`, which cannot be removed as a
/// file.
///
/// With [`Sandbox::require`] it fails with [`Code::SandboxUnavailable`] when
/// the kernel lacks a layer, and with [`Code::SandboxProofFailed`] when a
/// forbidden operation was not refused: the service should not run, and the
/// layers applied stay applied. With [`Sandbox::best_effort`] both are said
/// once on stderr and in the report; with [`Sandbox::audit`] the seccomp
/// filter logs to the kernel's audit log instead of refusing, and nothing is
/// proved. Sealing again returns the report and proves again.
///
/// Returns the current worker's [`report`], with the new layers.
///
/// Cancel safe in that dropping the future leaves nothing half done that
/// matters: the layers are applied in one step, whole or not at all, and
/// stay. Dropped before that step, it leaves the process unsealed; dropped
/// after, its proof is simply not reported (the next call proves again).
///
/// ```no_run
/// use giong::sandbox::{FileAccess, Network, Sandbox};
///
/// giong::Builder::new()
///     .sandbox(Sandbox::require().files(FileAccess::ReadOnly).network(Network::None))
///     .block_on(async {
///         let listener = giong::net::TcpListener::bind("0.0.0.0:8080")?;
///         // Start-up is done: from here on, the service cannot leave its
///         // sandbox, and has checked it cannot.
///         giong::sandbox::seal().await?;
///         # let _ = listener;
///         Ok::<(), std::io::Error>(())
///     })??;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// [`Code::SandboxNotConfigured`] in a runtime without a sandbox;
/// [`Code::SandboxUnavailable`] and [`Code::SandboxProofFailed`] as above.
///
/// # Panics
///
/// Outside a giong runtime, with [`Code::NotInRuntime`].
///
/// [`Code::SandboxNotConfigured`]: crate::error::Code::SandboxNotConfigured
pub async fn seal() -> io::Result<Report> {
    // The first sandbox to seal with is the one the process gets, and an
    // audit one forbids nothing.
    #[cfg(feature = "grants")]
    crate::grant::refuse_settling("the seal of the process")?;
    let Some(sandbox) = crate::runtime::with_worker(|w| w.sandbox().map(|s| s.sandbox)) else {
        return Err(Error::new(
            Code::SandboxNotConfigured,
            "giong::sandbox::seal was called in a runtime that has no sandbox",
            "give the runtime one with Builder::sandbox(Sandbox::require()...) (or set GIONG_SANDBOX), then seal it once start-up is done",
        )
        .into());
    };
    if sandbox.network == Network::Connect {
        warm_resolvers().await;
    }
    keep_files(&sandbox);
    seal_layers(&sandbox);
    let proof = prove(&sandbox).await;
    {
        let mut lines = SEALED.lock().unwrap_or_else(|e| e.into_inner());
        lines.retain(|l| l.layer != Layer::SelfProof);
        lines.push(proof.clone());
    }
    let report = report().expect("the runtime has a sandbox");
    let missing: Vec<&LayerReport> = report
        .layers
        .iter()
        .filter(|l| {
            matches!(l.layer, Layer::Landlock | Layer::Seccomp)
                && l.state == LayerState::Unavailable
        })
        .collect();
    match sandbox.mode {
        Mode::Require if !missing.is_empty() => return Err(unavailable(&missing)),
        Mode::Require if proof.state == LayerState::Unavailable => {
            return Err(proof_failed(&proof.detail))
        }
        Mode::BestEffort if !missing.is_empty() || proof.state == LayerState::Unavailable => {
            let mut all = missing;
            if proof.state == LayerState::Unavailable {
                all.push(&proof);
            }
            crate::error::say(format_args!(
                "giong: the sealed sandbox runs without {} (Sandbox::best_effort)",
                all.iter()
                    .map(|l| format!("{:?} ({})", l.layer, l.detail))
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
        _ => {}
    }
    Ok(report)
}

/// Reads the system's name-resolution configuration on every worker while
/// files can still be read: each worker keeps its own, and keeps using it
/// when a sealed sandbox refuses to read it again.
async fn warm_resolvers() {
    let handle = crate::runtime::handle();
    for worker in 0..handle.workers() {
        let _ = handle
            .spawn_on(worker, || async {
                let _ = crate::net::dns::system_resolver().await;
            })
            .await;
    }
}

/// Applies the process-wide layers once per process.
fn seal_layers(sandbox: &Sandbox) {
    let mut lines = SEALED.lock().unwrap_or_else(|e| e.into_inner());
    if lines
        .iter()
        .any(|l| matches!(l.layer, Layer::Landlock | Layer::Seccomp))
    {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        FILES_CLOSED.store(closes_files(sandbox), Ordering::Release);
        lines.extend(seal::apply(sandbox));
        // Neither layer, in audit mode or with Sandbox::best_effort: files stay
        // open to it.
        if lines.iter().all(|l| l.state != LayerState::Applied) {
            FILES_CLOSED.store(false, Ordering::Release);
        } else {
            #[cfg(feature = "unstable-grants")]
            let _ = LEFT.set(baseline(sandbox));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = sandbox;
        for layer in [Layer::Landlock, Layer::Seccomp] {
            lines.push(LayerReport {
                layer,
                state: LayerState::Unavailable,
                detail: "Landlock and seccomp are Linux only".into(),
            });
        }
    }
}

/// The self-proof: every forbidden operation, by system call here and on
/// every worker's ring.
async fn prove(sandbox: &Sandbox) -> LayerReport {
    if sandbox.mode == Mode::Audit {
        return audit_line(Layer::SelfProof);
    }
    #[cfg(target_os = "linux")]
    {
        let mut attempts = seal::try_calls(sandbox);
        let handle = crate::runtime::handle();
        let forbidden = seal::forbidden_dev_null(sandbox);
        let connect = seal::forbidden_connect();
        for worker in 0..handle.workers() {
            let ring = handle.spawn_on(worker, move || async move {
                seal::try_ring(forbidden, connect)
                    .await
                    .into_iter()
                    .map(|a| (a.what, a.result))
                    .collect::<Vec<_>>()
            });
            match ring.await {
                Ok(tried) => attempts.extend(
                    tried
                        .into_iter()
                        .map(|(what, result)| seal::Attempt { what, result }),
                ),
                Err(e) => attempts.push(seal::Attempt {
                    what: format!("worker {worker}'s ring: the proof could not run there ({e})"),
                    result: 0,
                }),
            }
        }
        let open: Vec<String> = attempts
            .iter()
            .filter(|a| !a.refused())
            .map(|a| format!("{} ({})", a.what, outcome(a.result)))
            .collect();
        if open.is_empty() {
            LayerReport {
                layer: Layer::SelfProof,
                state: LayerState::Applied,
                detail: format!(
                    "{} forbidden operations tried, each refused: {}",
                    attempts.len(),
                    attempts
                        .iter()
                        .map(|a| format!("{} ({})", a.what, outcome(a.result)))
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            }
        } else {
            LayerReport {
                layer: Layer::SelfProof,
                state: LayerState::Unavailable,
                detail: format!(
                    "{} of {} forbidden operations were not refused: {}",
                    open.len(),
                    attempts.len(),
                    open.join("; ")
                ),
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    LayerReport {
        layer: Layer::SelfProof,
        state: LayerState::Unavailable,
        detail: "nothing is sealed on this platform".into(),
    }
}

/// An attempt's result in words: `EPERM`, or `succeeded`.
#[cfg(target_os = "linux")]
fn outcome(result: i32) -> String {
    if result >= 0 {
        return "succeeded".into();
    }
    match -result {
        libc::EPERM => "EPERM".into(),
        libc::EACCES => "EACCES".into(),
        libc::ENOENT => "ENOENT: no layer refused it".into(),
        libc::EBADF => "EBADF: no layer refused it".into(),
        e => format!("error {e}"),
    }
}

fn proof_failed(detail: &str) -> io::Error {
    Error::new(
        Code::SandboxProofFailed,
        format!("the sandbox was sealed, but the kernel let through what it forbids: {detail}"),
        "do not run the service on this machine as it is: run it on a kernel that has every          layer (giong::sandbox::report() names what each worker got), or find what removes          the restriction here (a container runtime's seccomp profile, a kernel without          Landlock)",
    )
    .into()
}

/// The advisories of [`Report::advisories`] for `report` on this kernel.
fn advisories(report: &Report) -> Vec<Advisory> {
    #[cfg(target_os = "linux")]
    {
        let applied = |layer| {
            report
                .layer(layer)
                .is_some_and(|l| l.state == LayerState::Applied)
        };
        let mut out = Vec::new();
        let v = linux::kernel_version();
        // CVE-2026-80713: "io_uring: preserve task restrictions across
        // exec", affected from 7.0, fixed in 7.1.8 and 7.2.
        if applied(Layer::TaskRestrictions) && ((7, 0, 0)..(7, 1, 8)).contains(&v) {
            out.push(Advisory {
                id: "CVE-2026-80713",
                summary: "this kernel drops per-task io_uring restrictions across execve, so a                           program the process runs could create rings without them",
                mitigated: applied(Layer::Seccomp),
                mitigation: "giong::sandbox::seal() refuses execve and execveat; Linux 7.1.8                              and 7.2 fix the kernel",
            });
        }
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = report;
        Vec::new()
    }
}

/// The sandbox `GIONG_SANDBOX` asks for, for a runtime that has none of its
/// own: `none`, `read-only` or `read-write` give a [`Sandbox::best_effort`]
/// with that [`FileAccess`]; unset, empty or `off`, none.
pub(crate) fn from_env() -> io::Result<Option<Sandbox>> {
    let Ok(v) = std::env::var("GIONG_SANDBOX") else {
        return Ok(None);
    };
    let files = match v.trim() {
        "" | "off" => return Ok(None),
        "none" => FileAccess::None,
        "read-only" => FileAccess::ReadOnly,
        "read-write" => FileAccess::ReadWrite,
        other => {
            return Err(crate::error::raise(
                Code::InvalidConfig,
                format!("GIONG_SANDBOX is {other:?}, which is not a sandbox setting"),
                "set GIONG_SANDBOX to none, read-only or read-write (a best-effort sandbox \
                 allowing that file access), or unset it",
            ))
        }
    };
    Ok(Some(Sandbox::best_effort().files(files)))
}

/// The sandbox of one worker: what it allows and what it got.
#[derive(Debug)]
pub(crate) struct WorkerSandbox {
    pub(crate) sandbox: Sandbox,
    pub(crate) report: Report,
}

/// What an operation by path needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Need {
    /// Reading: an open for reading, metadata.
    Read,
    /// Changing: an open for writing, creating or truncating; removing,
    /// renaming, creating a directory.
    Write,
}

impl Need {
    /// What an open with `flags` needs.
    pub(crate) fn of_open(flags: i32) -> Need {
        if flags & write_open_flags() != 0 {
            Need::Write
        } else {
            Need::Read
        }
    }

    fn allowed_by(self, files: FileAccess) -> bool {
        match self {
            Need::Read => files >= FileAccess::ReadOnly,
            Need::Write => files >= FileAccess::ReadWrite,
        }
    }
}

/// The open flags that make an open one for writing: the access mode bits
/// (`O_WRONLY`, `O_RDWR`), `O_CREAT`, `O_TRUNC` and `O_TMPFILE` without the
/// `O_DIRECTORY` bit it shares (opening a directory is reading). The same
/// mask the kernel's [`Layer::OpenFilters`] test. Not `O_ACCMODE`: musl's
/// includes `O_PATH`, which only names a file.
pub(crate) const fn write_open_flags() -> i32 {
    #[cfg(target_os = "linux")]
    {
        libc::O_WRONLY
            | libc::O_RDWR
            | libc::O_CREAT
            | libc::O_TRUNC
            | (libc::O_TMPFILE & !libc::O_DIRECTORY)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        libc::O_WRONLY | libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC
    }
    #[cfg(windows)]
    {
        // Windows' opens do not go through these flags (see fs/windows.rs).
        0
    }
}

/// Checks an operation by path against the sandbox of the current worker's
/// runtime: `what` names it (`"open for writing"`), `path` is its path.
/// Without a sandbox this is one look at the worker.
pub(crate) fn check(need: Need, what: &'static str, path: &CStr) -> io::Result<()> {
    check_path(need, what, path, false)
}

/// [`check`], or [`check_made`] where the file is `made` otherwise than by an
/// operation by path: that asks the effect manifest and not the runtime's own
/// sandbox.
fn check_path(need: Need, what: &'static str, path: &CStr, made: bool) -> io::Result<()> {
    let Some(sandbox) =
        crate::runtime::try_with_worker(|w| w.sandbox().map(|s| s.sandbox)).flatten()
    else {
        return Ok(());
    };
    #[cfg(feature = "unstable-grants")]
    let sandbox = match effects::get() {
        Some(e) => {
            let access = match need {
                Need::Read => crate::grant::Access::ReadOnly,
                Need::Write => crate::grant::Access::ReadWrite,
            };
            #[cfg(unix)]
            let p = {
                use std::os::unix::ffi::OsStrExt;
                std::path::Path::new(std::ffi::OsStr::from_bytes(path.to_bytes()))
            };
            #[cfg(not(unix))]
            let p = std::path::PathBuf::from(path.to_string_lossy().into_owned());
            // The seal keeps every runtime of the process to the manifest. It
            // gives none that has another one more than its own sandbox does,
            // and outside its directories that holds for all.
            let files = match e.grant.dir_allows(p.as_ref(), access) {
                true if made || sandbox.own.is_some() => FileAccess::ReadWrite,
                true => sandbox.files,
                false if made => e.baseline,
                false => baseline(&sandbox),
            };
            Sandbox { files, ..sandbox }
        }
        None => sandbox,
    };
    #[cfg(not(feature = "unstable-grants"))]
    let _ = made;
    if need.allowed_by(sandbox.files) {
        return Ok(());
    }
    if sandbox.mode == Mode::Audit {
        audit_log(sandbox.files, need, what, path);
        return Ok(());
    }
    Err(Error::new(
        Code::SandboxDenied,
        format!(
            "the sandbox refused to {what} {}: it allows {} (FileAccess::{:?})",
            path.to_string_lossy(),
            describe(sandbox.files),
            sandbox.files,
        ),
        format!(
            "if the service needs this, allow it: Sandbox::files(FileAccess::{:?}) on the \
             Builder::sandbox; if it should not happen, find what asked for {}",
            needed_access(need),
            path.to_string_lossy(),
        ),
    )
    .into())
}

/// [`check`] of the file that something other than an operation by path makes
/// (binding a Unix socket). A sandbox by itself does not refuse that before
/// the seal, where the kernel does; an effect manifest names the directories
/// the process may change, and is asked.
#[cfg(all(unix, feature = "grants"))]
#[cfg_attr(not(feature = "unstable-grants"), allow(unused_variables))]
pub(crate) fn check_made(what: &'static str, path: &std::path::Path) -> io::Result<()> {
    #[cfg(feature = "unstable-grants")]
    if effects::get().is_some() {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        return check_path(Need::Write, what, &path, true);
    }
    Ok(())
}

/// [`check`] of `name` beneath the open directory at `dir`. An effect
/// manifest is asked about where that is: a relative path would be taken
/// from the process's own directory.
#[cfg(all(unix, feature = "grants"))]
#[cfg_attr(not(feature = "unstable-grants"), allow(unused_variables))]
pub(crate) fn check_beneath(
    need: Need,
    what: &'static str,
    dir: &std::path::Path,
    name: &CStr,
) -> io::Result<()> {
    #[cfg(feature = "unstable-grants")]
    if effects::get().is_some() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let path = dir.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
        let path = std::ffi::CString::new(path.into_os_string().into_vec())?;
        return check(need, what, &path);
    }
    check(need, what, name)
}

fn needed_access(need: Need) -> FileAccess {
    match need {
        Need::Read => FileAccess::ReadOnly,
        Need::Write => FileAccess::ReadWrite,
    }
}

fn describe(files: FileAccess) -> &'static str {
    match files {
        FileAccess::None => "no operation by path",
        FileAccess::ReadOnly => "reading files only",
        FileAccess::ReadWrite => "every operation by path",
    }
}

/// How many distinct refusals audit mode logs before it stops (with one
/// last line saying so), so that a service that opens a new path per
/// request cannot fill its log.
const AUDIT_LIMIT: usize = 256;

/// The cases audit mode logged: the operation and the path.
type Seen = HashSet<(&'static str, Vec<u8>)>;

fn audit_log(files: FileAccess, need: Need, what: &'static str, path: &CStr) {
    static SEEN: Mutex<Option<Seen>> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(HashSet::new);
    if seen.len() > AUDIT_LIMIT {
        return;
    }
    if seen.len() == AUDIT_LIMIT {
        seen.insert(("", Vec::new()));
        crate::error::say(format_args!(
            "{{\"giong\":\"sandbox-audit\",\"rule\":\"files\",\"note\":\"{AUDIT_LIMIT} distinct \
             cases logged; further ones are not\"}}"
        ));
        return;
    }
    if !seen.insert((what, path.to_bytes().to_vec())) {
        return;
    }
    crate::error::say(format_args!(
        "{{\"giong\":\"sandbox-audit\",\"rule\":\"files\",\"allowed\":\"{:?}\",\"needs\":\"{:?}\",\
         \"op\":\"{what}\",\"path\":{}}}",
        files,
        needed_access(need),
        json_string(&path.to_string_lossy()),
    ));
}

/// `s` as a JSON string, quotes included.
pub(crate) fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The [`FileAccess`] of the thread layer already applied in this process,
/// plus one (0: none yet), for [`cover_thread`] and for runtimes that start
/// later.
static THREAD_POLICY: AtomicU8 = AtomicU8::new(0);

fn encode(files: FileAccess) -> u8 {
    match files {
        FileAccess::None => 1,
        FileAccess::ReadOnly => 2,
        FileAccess::ReadWrite => 3,
    }
}

fn decode(v: u8) -> Option<FileAccess> {
    match v {
        1 => Some(FileAccess::None),
        2 => Some(FileAccess::ReadOnly),
        3 => Some(FileAccess::ReadWrite),
        _ => None,
    }
}

/// Applies the thread layers (per-task restrictions and their open
/// filters) to the calling thread. `ring` is what the worker's ring got,
/// if the calling thread is a worker on io_uring.
///
/// Returns the report lines for [`Layer::TaskRestrictions`] and
/// [`Layer::OpenFilters`] (merged with the ring's), or an error when another
/// runtime of this process already applied a different sandbox and this one
/// requires its own.
pub(crate) fn apply_thread(sandbox: &Sandbox) -> io::Result<Vec<LayerReport>> {
    if sandbox.mode == Mode::Audit {
        return Ok(vec![
            audit_line(Layer::TaskRestrictions),
            audit_line(Layer::OpenFilters),
        ]);
    }
    let files = sandbox.files;
    let (get, set) = (Ordering::Acquire, Ordering::AcqRel);
    // Work under a grant may start a runtime with a sandbox of its own, for
    // that runtime's threads: what the process gets is not its to choose.
    #[cfg(feature = "grants")]
    let own = crate::grant::enforced();
    #[cfg(not(feature = "grants"))]
    let own = false;
    let settled = match THREAD_POLICY.load(get) {
        0 if own => Ok(0),
        _ => THREAD_POLICY.compare_exchange(0, encode(files), set, get),
    };
    match settled {
        Ok(_) => {}
        Err(v) if decode(v) == Some(files) => {}
        Err(v) => {
            let other = decode(v).unwrap_or_default();
            if sandbox.mode == Mode::Require {
                return Err(conflict(files, other));
            }
            #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
            let mut lines = vec![LayerReport {
                layer: Layer::TaskRestrictions,
                state: LayerState::Unavailable,
                detail: format!(
                    "another runtime of this process already restricted its threads with \
                     FileAccess::{other:?}, and a thread keeps the first restriction it gets"
                ),
            }];
            #[cfg(target_os = "linux")]
            lines.extend(linux::apply_beside(files, other));
            return Ok(lines);
        }
    }
    Ok(apply_thread_here(files))
}

#[cfg(target_os = "linux")]
fn apply_thread_here(files: FileAccess) -> Vec<LayerReport> {
    linux::apply_thread(files)
}

#[cfg(not(target_os = "linux"))]
fn apply_thread_here(_files: FileAccess) -> Vec<LayerReport> {
    vec![
        LayerReport {
            layer: Layer::TaskRestrictions,
            state: LayerState::Unavailable,
            detail: "io_uring and its restrictions are Linux only".into(),
        },
        LayerReport {
            layer: Layer::OpenFilters,
            state: LayerState::Unavailable,
            detail: "io_uring and its filters are Linux only".into(),
        },
    ]
}

/// The [`FileAccess`] of the thread layer this process applied, if any.
fn thread_policy() -> Option<FileAccess> {
    decode(THREAD_POLICY.load(Ordering::Acquire))
}

/// What a thread that the caller starts has from it: for [`note_given`] or
/// [`cover_thread`], called on that thread.
pub(crate) fn given_to_threads() -> u8 {
    #[cfg(target_os = "linux")]
    return linux::thread_filters();
    #[cfg(not(target_os = "linux"))]
    0
}

/// Notes on a thread that giong starts what it has from the one that started
/// it, before a sandbox is applied to it.
pub(crate) fn note_given(given: u8) {
    #[cfg(target_os = "linux")]
    linux::note_given(given);
    #[cfg(not(target_os = "linux"))]
    let _ = given;
}

/// Gives a thread that giong starts (a blocking or compute thread) the
/// thread layer this process applied, if any. A thread started by a covered
/// thread already has it from its parent; this covers the others, and adds
/// what the parent did not have (`given`). Without a sandbox it is one
/// atomic load.
pub(crate) fn cover_thread(given: u8) {
    let Some(files) = thread_policy() else {
        return;
    };
    note_given(given);
    #[cfg(target_os = "linux")]
    let _ = linux::apply_thread(files);
    #[cfg(not(target_os = "linux"))]
    let _ = files;
}

fn audit_line(layer: Layer) -> LayerReport {
    LayerReport {
        layer,
        state: LayerState::Audit,
        detail: "audit mode: not applied; refusals are logged instead".into(),
    }
}

/// The report line for a worker without a ring (epoll, kqueue, IOCP).
pub(crate) fn no_ring(sandbox: &Sandbox) -> LayerReport {
    if sandbox.mode == Mode::Audit {
        return audit_line(Layer::RingRestrictions);
    }
    #[cfg(target_os = "linux")]
    let (state, detail) = (
        LayerState::NotNeeded,
        "this worker runs on the epoll driver: it has no ring to restrict",
    );
    #[cfg(not(target_os = "linux"))]
    let (state, detail) = (
        LayerState::Unavailable,
        "io_uring and its restrictions are Linux only",
    );
    LayerReport {
        layer: Layer::RingRestrictions,
        state,
        detail: detail.into(),
    }
}

/// Puts the report of a worker together from what its ring got (`ring`:
/// the [`Layer::RingRestrictions`] line and, when it had to filter opens,
/// its [`Layer::OpenFilters`] line) and what its thread got, and decides:
/// a [`Mode::Require`] sandbox missing a layer it needs is an error;
/// a [`Mode::BestEffort`] one says on stderr, once per process, what it
/// could not apply.
pub(crate) fn finish(
    sandbox: &Sandbox,
    ring: Vec<LayerReport>,
    thread: Vec<LayerReport>,
) -> io::Result<WorkerSandbox> {
    let mut layers: Vec<LayerReport> = Vec::with_capacity(4);
    for layer in [
        Layer::RingRestrictions,
        Layer::TaskRestrictions,
        Layer::OpenFilters,
        #[cfg(feature = "unstable-grants")]
        Layer::ConnectFilters,
    ] {
        let mut lines = ring
            .iter()
            .chain(thread.iter())
            .filter(|l| l.layer == layer);
        let line = match layer {
            // The filters must be wherever opens can be submitted: on the
            // worker's ring and on new rings. The worst of the two counts.
            Layer::OpenFilters => lines.max_by_key(|l| rank(l.state)).cloned(),
            #[cfg(feature = "unstable-grants")]
            Layer::ConnectFilters => {
                let line = lines.max_by_key(|l| rank(l.state)).cloned();
                // On the thread's new rings alone it says nothing of the
                // worker's own connects.
                let on_ring = ring.iter().any(|l| l.layer == layer);
                line.map(|l| match l.state {
                    LayerState::Applied if !on_ring => LayerReport {
                        state: LayerState::Unavailable,
                        detail: "this worker runs on the epoll driver and connects with \
                                 connect(2), which no ring's filter sees: Landlock keeps \
                                 connects to the manifest's ports"
                            .into(),
                        ..l
                    },
                    _ => l,
                })
            }
            _ => lines.next().cloned(),
        };
        layers.push(line.unwrap_or_else(|| LayerReport {
            layer,
            state: if sandbox.mode == Mode::Audit {
                LayerState::Audit
            } else {
                LayerState::NotNeeded
            },
            detail: "not needed for this sandbox".into(),
        }));
    }
    if sandbox.files != FileAccess::ReadOnly {
        let filters = &mut layers[2];
        if filters.state != LayerState::Audit {
            filters.state = LayerState::NotNeeded;
            filters.detail = "only FileAccess::ReadOnly needs open filters: the other \
                              settings allow or refuse opens whole"
                .into();
        }
    }
    let report = Report {
        mode: sandbox.mode,
        files: baseline(sandbox),
        layers,
        network: sandbox.network,
        advisories: Vec::new(),
    };
    // Connect filters narrow what Landlock's ports already keep: a kernel
    // without them is said in the report, and is no reason to refuse.
    let missing: Vec<&LayerReport> = report
        .layers
        .iter()
        .filter(|l| l.state == LayerState::Unavailable && !extra(l.layer))
        .collect();
    if !missing.is_empty() {
        match sandbox.mode {
            Mode::Require => return Err(unavailable(&missing)),
            Mode::BestEffort => say_missing_once(&missing),
            Mode::Audit => {}
        }
    }
    Ok(WorkerSandbox {
        sandbox: *sandbox,
        report,
    })
}

/// The rings' connect filter holds on the current worker (its report says
/// so).
#[cfg(feature = "unstable-grants")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn connect_filtered() -> bool {
    crate::runtime::try_with_worker(|w| {
        w.sandbox()
            .and_then(|s| s.report.layer(Layer::ConnectFilters))
            .is_some_and(|l| l.state == LayerState::Applied)
    })
    .unwrap_or(false)
}

/// A layer that only narrows another, whose absence [`Mode::Require`]
/// does not refuse.
fn extra(layer: Layer) -> bool {
    #[cfg(feature = "unstable-grants")]
    if layer == Layer::ConnectFilters {
        return true;
    }
    let _ = layer;
    false
}

/// Orders states from best to worst, for [`finish`].
fn rank(state: LayerState) -> u8 {
    match state {
        LayerState::NotNeeded => 0,
        LayerState::Applied => 1,
        LayerState::Audit => 2,
        LayerState::Unavailable => 3,
    }
}

fn say_missing_once(missing: &[&LayerReport]) {
    static SAID: AtomicU8 = AtomicU8::new(0);
    if SAID.swap(1, Ordering::Relaxed) != 0 {
        return;
    }
    let list: Vec<String> = missing
        .iter()
        .map(|l| format!("{:?} ({})", l.layer, l.detail))
        .collect();
    crate::error::say(format_args!(
        "giong: the sandbox runs without {} (Sandbox::best_effort; giong::sandbox::report() \
         tells what each worker got)",
        list.join("; ")
    ));
}

/// What the sandbox allows outside the effect manifest's directories: its own
/// [`FileAccess`], before [`effects`] widened it for the start-up layers, and no
/// more than the first runtime with the manifest has there.
pub(crate) fn baseline(sandbox: &Sandbox) -> FileAccess {
    #[cfg(feature = "unstable-grants")]
    if let Some(e) = effects::get() {
        return e.baseline.min(sandbox.own.unwrap_or(sandbox.files));
    }
    sandbox.files
}

/// The error of a [`Mode::Require`] sandbox missing `missing`.
pub(crate) fn unavailable(missing: &[&LayerReport]) -> io::Error {
    let list: Vec<String> = missing
        .iter()
        .map(|l| format!("{:?}: {}", l.layer, l.detail))
        .collect();
    Error::new(
        Code::SandboxUnavailable,
        format!(
            "the sandbox cannot be applied whole here, and Sandbox::require asks for it: {}",
            list.join("; ")
        ),
        "run on a kernel that has the missing layers (Linux 7.0 for per-task io_uring \
         restrictions and open filters), or use Sandbox::best_effort to run with the layers \
         this kernel has; giong::sandbox::report() then says which",
    )
    .into()
}

fn conflict(wanted: FileAccess, applied: FileAccess) -> io::Error {
    Error::new(
        Code::SandboxConflict,
        format!(
            "this runtime's sandbox allows FileAccess::{wanted:?}, but another runtime of this \
             process already restricted the threads with FileAccess::{applied:?}, and a thread \
             keeps the first restriction it gets"
        ),
        "give every runtime of the process the same Sandbox, or start the sandboxed runtime in \
         its own process",
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn needs_follow_the_open_flags() {
        assert_eq!(Need::of_open(libc::O_RDONLY), Need::Read);
        assert_eq!(Need::of_open(libc::O_RDONLY | libc::O_CLOEXEC), Need::Read);
        #[cfg(target_os = "linux")]
        assert_eq!(
            Need::of_open(libc::O_RDONLY | libc::O_DIRECTORY),
            Need::Read
        );
        assert_eq!(Need::of_open(libc::O_WRONLY), Need::Write);
        assert_eq!(Need::of_open(libc::O_RDWR), Need::Write);
        assert_eq!(Need::of_open(libc::O_RDONLY | libc::O_CREAT), Need::Write);
        assert_eq!(Need::of_open(libc::O_RDONLY | libc::O_TRUNC), Need::Write);
        #[cfg(target_os = "linux")]
        assert_eq!(Need::of_open(libc::O_RDWR | libc::O_TMPFILE), Need::Write);
        #[cfg(target_os = "linux")]
        assert_eq!(
            Need::of_open(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC),
            Need::Read
        );
    }

    #[test]
    fn access_levels_allow_what_they_say() {
        assert!(!Need::Read.allowed_by(FileAccess::None));
        assert!(Need::Read.allowed_by(FileAccess::ReadOnly));
        assert!(!Need::Write.allowed_by(FileAccess::ReadOnly));
        assert!(Need::Write.allowed_by(FileAccess::ReadWrite));
    }

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(json_string("a\"b\\c\nd"), "\"a\\\"b\\\\c\\u000ad\"");
    }

    #[test]
    fn require_fails_on_a_missing_layer_and_best_effort_does_not() {
        let missing = |sandbox: Sandbox| {
            finish(
                &sandbox,
                vec![LayerReport {
                    layer: Layer::RingRestrictions,
                    state: LayerState::Applied,
                    detail: String::new(),
                }],
                vec![LayerReport {
                    layer: Layer::TaskRestrictions,
                    state: LayerState::Unavailable,
                    detail: "test".into(),
                }],
            )
        };
        let e = missing(Sandbox::require()).unwrap_err();
        assert_eq!(crate::error::code(&e), Some(Code::SandboxUnavailable));
        let ok = missing(Sandbox::best_effort()).unwrap();
        assert!(!ok.report.is_complete());
        assert_eq!(
            ok.report.layer(Layer::OpenFilters).unwrap().state,
            LayerState::NotNeeded
        );
    }

    #[test]
    fn read_only_takes_the_worst_of_the_ring_and_thread_filters() {
        let line = |layer, state| LayerReport {
            layer,
            state,
            detail: String::new(),
        };
        let w = finish(
            &Sandbox::best_effort().files(FileAccess::ReadOnly),
            vec![
                line(Layer::RingRestrictions, LayerState::Applied),
                line(Layer::OpenFilters, LayerState::Applied),
            ],
            vec![
                line(Layer::TaskRestrictions, LayerState::Applied),
                line(Layer::OpenFilters, LayerState::Unavailable),
            ],
        )
        .unwrap();
        assert_eq!(
            w.report.layer(Layer::OpenFilters).unwrap().state,
            LayerState::Unavailable
        );
    }

    /// An epoll worker connects with connect(2): a filter on its thread's
    /// new rings is no filter on its connects.
    #[test]
    #[cfg(feature = "unstable-grants")]
    fn connect_filters_on_new_rings_alone_do_not_hold_a_worker() {
        let line = |layer, state| LayerReport {
            layer,
            state,
            detail: String::new(),
        };
        let connects = |ring, thread| {
            let lines = |state: Option<_>| {
                state
                    .map(|s| line(Layer::ConnectFilters, s))
                    .into_iter()
                    .collect()
            };
            finish(&Sandbox::best_effort(), lines(ring), lines(thread))
                .unwrap()
                .report
                .layer(Layer::ConnectFilters)
                .unwrap()
                .clone()
        };
        let applied = Some(LayerState::Applied);
        assert_eq!(connects(applied, applied).state, LayerState::Applied);
        let l = connects(None, applied);
        assert_eq!(l.state, LayerState::Unavailable);
        assert!(l.detail.contains("epoll"), "{}", l.detail);
        // What the thread says is otherwise kept.
        let l = connects(None, Some(LayerState::NotNeeded));
        assert_eq!(l.state, LayerState::NotNeeded);
        assert_eq!(l.detail, "");
    }
}
