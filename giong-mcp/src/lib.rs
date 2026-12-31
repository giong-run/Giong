//! # giong-mcp
//!
//! An [MCP](https://modelcontextprotocol.io) server that lets an AI agent
//! look inside a running giong service: what each worker is doing, which
//! tasks are alive and where they were spawned, what the connection pools
//! hold, and where the time goes.
//!
//! It is read-only, listens only on a loopback address or a Unix socket,
//! and runs only when the service turns it on. It runs on a thread and a
//! giong runtime of its own, so it keeps answering when every worker of the
//! service is busy or stuck, and says which task a stuck worker is in.
//!
//! ```no_run
//! fn main() -> std::io::Result<()> {
//!     let rt = giong::Builder::new().build()?;
//!     // On when GIONG_MCP is set, for example GIONG_MCP=127.0.0.1:7777 with
//!     // GIONG_MCP_TOKEN=$(openssl rand -hex 16). Keep the value: dropping it
//!     // stops the server.
//!     let _mcp = giong_mcp::start_from_env(&rt.handle());
//!     rt.run(|_worker| async {
//!         // the service
//!         giong::shutdown_signal().await;
//!     })
//! }
//! ```
//!
//! Then point the agent at it, for Claude Code:
//! `claude mcp add --transport http giong http://127.0.0.1:7777/mcp
//! --header "Authorization: Bearer $GIONG_MCP_TOKEN"`.
//!
//! ## Tools
//!
//! | Tool | What it answers |
//! |---|---|
//! | `overview` | the process (memory, threads, descriptors, uptime), each worker's state, driver and load, and warnings such as a blocked worker |
//! | `workers` | each worker in detail: rates over the last second, how busy it is, timers, I/O in flight, receive buffers, and the task it is blocked in |
//! | `tasks` | live tasks grouped by the line that spawned them, per worker |
//! | `sources` | what registered sources report: giong-postgres, giong-mysql and giong-redis pools, giong-gateway's models and engines |
//! | `profile` | times every task poll for a while and says which spawn sites the workers spent their time in |
//! | `slow_requests` | traces requests for a while and says, per route, where the time of the slowest went and why, with evidence and a confidence |
//!
//! Each answer is JSON, as `structuredContent` and as text.
//!
//! ## Transport and security
//!
//! MCP's Streamable HTTP transport over HTTP/1.1, at `/mcp`: one JSON-RPC
//! message per `POST`, answered with one JSON response (no event streams).
//! It speaks MCP 2026-07-28, which has no handshake, and the versions with
//! one from 2025-03-26 to 2025-11-25.
//! Requests whose `Host` is not a loopback name, or that carry an `Origin`
//! that is not one, are refused, which stops web pages from reaching the
//! server through DNS rebinding.
//!
//! On TCP, every request needs `Authorization: Bearer <token>`
//! ([`Config::token`], `GIONG_MCP_TOKEN`): any local process can connect to
//! a loopback port, so a TCP server without a token does not start
//! ([`Code::McpNoToken`]) unless the code says it should
//! ([`Config::allow_unauthenticated`]). A Unix socket is created readable
//! and writable by the service's user only, and needs no token. On Windows
//! the socket file takes the permissions of its directory, which giong-mcp
//! cannot narrow, so a Unix socket there needs a token as TCP does.
//!
//! What one request can cost is bounded, so that a client cannot make the
//! service's process run out of memory: a body of at most 64 KiB, a batch
//! of at most 16 messages (and none from clients of MCP 2025-06-18 and
//! later, which removed batches), an answer of at most 4 MiB, and 16
//! connections, each answered one request at a time.
//!
//! In a service that seals its process (`giong::sandbox::seal`), start the
//! server before the seal: what the seal closes to it, the figures and limits
//! of the process in `/proc` and the cgroups, it then keeps open.

#![warn(missing_docs)]
// `eprintln!` panics when nobody reads stderr any more.
#![cfg_attr(not(test), warn(clippy::print_stderr))]

mod http;
mod limits;
mod proc;
mod rpc;
mod schema;
mod slow;
mod stateless;
mod tools;
mod watch;

/// Entry points for the fuzz target in `giong-mcp/fuzz`, built only for it
/// (`cargo fuzz` sets `--cfg fuzzing`) and the tests. Not part of the API.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;

use std::fmt;
use std::io;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use giong::companion::{EntryAt, MadeUnder};
use giong::error::{Code, Error};
use giong::grant::{check, Effect};
use giong::net::{TcpListener, UnixListener};
use giong::Handle;

/// Where the server listens, and how.
#[derive(Clone)]
pub struct Config {
    addr: Addr,
    token: Option<String>,
    unauthenticated: bool,
    snapshot_timeout: Duration,
}

/// The longest [`Config::snapshot_timeout`].
const MAX_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
/// The shortest token [`Config::token`] accepts.
const MIN_TOKEN_LEN: usize = 16;

#[derive(Clone, Debug)]
enum Addr {
    /// Not parsed yet: errors are reported by `start`.
    Tcp(String),
    Unix(PathBuf),
}

impl Config {
    /// Listens on a loopback TCP address: `127.0.0.1:7777`, `[::1]:7777` or
    /// `localhost:7777`. Port 0 picks a free port ([`McpServer::url`] says
    /// which). Any other address is refused when the server starts
    /// ([`Code::McpNotLocal`]).
    pub fn tcp(addr: impl Into<String>) -> Self {
        Self::with(Addr::Tcp(addr.into()))
    }

    /// Listens on a Unix socket at `path`, created readable and writable by
    /// the process's user only (mode `0600`), so that it needs no token. A
    /// stale socket file left by a process that is gone is replaced; a live
    /// one is not ([`Code::McpBind`]).
    ///
    /// On Windows (10 version 1803 and later) the socket file takes the
    /// permissions of its directory, so there a token is required as on TCP
    /// ([`Code::McpNoToken`]); a stale socket file is replaced as on Unix,
    /// and any other file at `path` is left alone.
    ///
    /// Most MCP clients speak HTTP over TCP only; to reach the socket from
    /// one, bridge it to a loopback port with a token-less forwarder the
    /// same user runs, for example `socat
    /// TCP-LISTEN:7777,bind=127.0.0.1,fork UNIX-CONNECT:/run/giong/mcp.sock`
    /// (which lets every local process in, as
    /// [`allow_unauthenticated`](Self::allow_unauthenticated) does), or
    /// `ssh -L 7777:/run/giong/mcp.sock host` from another machine.
    pub fn unix(path: impl Into<PathBuf>) -> Self {
        Self::with(Addr::Unix(path.into()))
    }

    fn with(addr: Addr) -> Self {
        Self {
            addr,
            token: None,
            unauthenticated: false,
            snapshot_timeout: Duration::from_millis(500),
        }
    }

    /// The configuration in the environment, or `None` when `GIONG_MCP` is
    /// unset or empty: `GIONG_MCP` is the address (`127.0.0.1:7777`, or
    /// `unix:` and a path), and `GIONG_MCP_TOKEN`, when set, the token. A
    /// `GIONG_MCP_TOKEN` that is set but empty is a mistake that
    /// [`start`](Self::start) reports ([`Code::McpBadToken`]), not a way to
    /// turn the token off.
    pub fn from_env() -> io::Result<Option<Self>> {
        let addr = match std::env::var("GIONG_MCP") {
            Ok(v) if !v.trim().is_empty() => v.trim().to_owned(),
            Ok(_) | Err(std::env::VarError::NotPresent) => return Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(bad_address("GIONG_MCP is not valid UTF-8".into()))
            }
        };
        let mut cfg = match addr.strip_prefix("unix:") {
            Some(path) => Self::unix(path),
            None => Self::tcp(addr),
        };
        match std::env::var("GIONG_MCP_TOKEN") {
            Ok(token) => cfg = cfg.token(token),
            Err(std::env::VarError::NotPresent) => {}
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(bad_token("GIONG_MCP_TOKEN is not valid UTF-8".into()))
            }
        }
        Ok(Some(cfg))
    }

    /// Requires `Authorization: Bearer <token>` on every request. The token
    /// must be at least 16 characters of the kinds a bearer token can carry
    /// (letters, digits and `-._~+/`, `=` at the end), or
    /// [`start`](Self::start) fails with [`Code::McpBadToken`]; `openssl
    /// rand -hex 16` makes one.
    ///
    /// On TCP a token is required: any process on the machine can connect
    /// to a loopback port. On a Unix socket it is optional, since the
    /// socket's file permissions already keep other users out, except on
    /// Windows, where giong-mcp cannot set them and requires it.
    pub fn token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Serves requests without a token on TCP: every process on the
    /// machine, whichever user runs it, and every container sharing the
    /// network namespace, can then read what the server shows and run its
    /// profiler. For a development machine; without it, a TCP server with
    /// no [`token`](Self::token) does not start ([`Code::McpNoToken`]). A
    /// token, when one is given, is still required.
    pub fn allow_unauthenticated(mut self) -> Self {
        self.unauthenticated = true;
        self
    }

    /// How long the server waits for a worker to describe itself before
    /// reporting it as not answering (default: 500 ms, at least 1 ms, at
    /// most 10 s). A worker blocked in a task cannot answer; the server then
    /// reports which task it is in.
    pub fn snapshot_timeout(mut self, timeout: Duration) -> Self {
        self.snapshot_timeout = timeout.clamp(Duration::from_millis(1), MAX_SNAPSHOT_TIMEOUT);
        self
    }

    /// Starts the server on a thread of its own, looking at the runtime
    /// `runtime` belongs to. Returns once it is listening; dropping the
    /// returned [`McpServer`] stops it.
    ///
    /// Started by work under a capability grant (`giong::grant`), it answers
    /// under that grant, which must let it listen. Of what concerns the whole
    /// service it then shows less: no grants and refusals of other work, and
    /// the tools `profile` and `slow_requests` answer with an error. So start
    /// it where the service starts, outside every grant.
    ///
    /// # Errors
    ///
    /// [`Code::McpBadAddress`] and [`Code::McpNotLocal`] for the address,
    /// [`Code::McpNoToken`] and [`Code::McpBadToken`] for the token, and
    /// [`Code::McpBind`] when the address cannot be listened on.
    pub fn start(self, runtime: &Handle) -> io::Result<McpServer> {
        let target = runtime.clone();
        let listen = match &self.addr {
            Addr::Tcp(addr) => Listen::Tcp(parse_local(addr)?),
            // Found here, where an error can still say what the caller did.
            Addr::Unix(path) => Listen::Unix(
                EntryAt::new(path, "create")
                    .map_err(|e| bind_error(e, &format!("unix:{}", path.display())))?,
            ),
        };
        if let Listen::Tcp(addr) = &listen {
            check(Effect::listen(*addr))?;
        }
        if let Some(token) = &self.token {
            check_token(token)?;
        } else if (matches!(listen, Listen::Tcp(_)) || cfg!(windows)) && !self.unauthenticated {
            #[cfg(unix)]
            let what = "giong-mcp will not serve TCP without a token: every local process could \
                        read the service's internals";
            #[cfg(windows)]
            let what = "giong-mcp will not serve without a token on Windows: every local process \
                        could read the service's internals, over TCP or a Unix socket whose \
                        file it cannot restrict to one user";
            return Err(Error::new(
                Code::McpNoToken,
                what,
                format!(
                    "set GIONG_MCP_TOKEN (or call Config::token) to a secret of at least \
                     {MIN_TOKEN_LEN} characters, such as the output of `openssl rand -hex 16`, \
                     and give clients `Authorization: Bearer <token>`; {}or, on a trusted \
                     machine, call Config::allow_unauthenticated.",
                    if cfg!(unix) {
                        "or listen on a Unix socket; "
                    } else {
                        ""
                    }
                ),
            )
            .into());
        }
        #[cfg(target_os = "linux")]
        {
            static ASKED: std::sync::Once = std::sync::Once::new();
            ASKED.call_once(|| giong::sandbox::before_seal(tools::keep_files));
        }
        let (tx, rx) = mpsc::channel::<io::Result<(Handle, Bound)>>();
        let settings = http::Settings {
            token: self.token.clone(),
            check_host: matches!(listen, Listen::Tcp(_)),
            snapshot_timeout: self.snapshot_timeout,
        };
        // The thread has no grants, as it binds an address that they were asked
        // for above. The server answers for whoever started it: what such work
        // may not see itself, it does not show.
        let grants = MadeUnder::new();
        let thread = thread::Builder::new()
            .name("giong-mcp".into())
            .spawn(move || {
                let fail = tx.clone();
                let ran = giong::Builder::new()
                    .ring_entries(64)
                    .recv_buffers(32, 16 * 1024)
                    .block_on(async move {
                        let bound = match listen.bind() {
                            Ok(bound) => bound,
                            Err(e) => {
                                let _ = tx.send(Err(e));
                                return;
                            }
                        };
                        let (listener, info) = bound;
                        let _ = tx.send(Ok((giong::handle(), info)));
                        drop(tx);
                        grants.run(http::serve(listener, target, settings)).await;
                    });
                if let Err(e) = ran {
                    let _ = fail.send(Err(e));
                }
            })?;
        match rx.recv() {
            Ok(Ok((handle, bound))) => Ok(McpServer {
                handle,
                thread: Some(thread),
                bound,
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(io::Error::other(
                    "giong-mcp: the server thread stopped before listening",
                ))
            }
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("addr", &self.addr)
            .field("token", &self.token.as_ref().map(|_| "<set>"))
            .field("allow_unauthenticated", &self.unauthenticated)
            .field("snapshot_timeout", &self.snapshot_timeout)
            .field("max_connections", &http::MAX_CONNECTIONS)
            .field("max_body_bytes", &http::MAX_BODY)
            .field("max_batch", &rpc::MAX_BATCH)
            .field("max_answer_bytes", &rpc::MAX_ANSWER)
            .finish()
    }
}

/// Starts the server described by the environment (see
/// [`Config::from_env`]) and says on stderr what happened: one line with
/// its URL, or with the error that kept it from starting. Starts nothing
/// when `GIONG_MCP` is unset or empty.
///
/// It never stops the service: the server is a debugging aid, so a busy
/// port or a bad `GIONG_MCP` leaves the service running without it, and the
/// error stays in the returned value. Keep that value for as long as the
/// server should run (`let _mcp = ...`); dropping it stops the server.
///
/// To write the line yourself, as JSON for example, or to stop the service
/// when the server cannot start, use [`Config::from_env`] and
/// [`Config::start`] instead.
pub fn start_from_env(runtime: &Handle) -> FromEnv {
    let started = match Config::from_env() {
        Ok(None) => return FromEnv::Off,
        Ok(Some(cfg)) => cfg.start(runtime),
        Err(e) => Err(e),
    };
    match started {
        Ok(server) => {
            let _ = writeln!(
                std::io::stderr(),
                "giong-mcp: listening on {}",
                server.place()
            );
            FromEnv::Running(server)
        }
        Err(e) => {
            let _ = writeln!(
                std::io::stderr(),
                "giong-mcp: not started, the service runs without it: {e}"
            );
            FromEnv::Failed(e)
        }
    }
}

/// What [`start_from_env`] did. Dropping it stops the server, if one runs.
///
/// So bind it to a name that lives as long as the service, `let _mcp =
/// start_from_env(&handle);` (not `let _ = ...`, which drops it at once).
/// The statement form is a warning:
///
/// ```compile_fail
/// # #![deny(unused_must_use)]
/// # fn service(handle: &giong::Handle) {
/// giong_mcp::start_from_env(handle); // the server would stop right here
/// # }
/// ```
#[must_use = "dropping it stops the MCP server at once: keep it, `let _mcp = start_from_env(..);`"]
#[derive(Debug)]
#[non_exhaustive]
pub enum FromEnv {
    /// `GIONG_MCP` is unset or empty: nothing was started.
    Off,
    /// The server is listening.
    Running(McpServer),
    /// `GIONG_MCP` is set, but the server could not start (a coded error
    /// such as [`Code::McpBind`]); the service runs without it. The error
    /// was written to stderr.
    Failed(io::Error),
}

impl FromEnv {
    /// The running server, if one was started.
    pub fn server(&self) -> Option<&McpServer> {
        match self {
            FromEnv::Running(server) => Some(server),
            _ => None,
        }
    }

    /// Why the server did not start, if `GIONG_MCP` asked for one.
    pub fn error(&self) -> Option<&io::Error> {
        match self {
            FromEnv::Failed(e) => Some(e),
            _ => None,
        }
    }
}

/// A running MCP server. Dropping it stops the server and waits for its
/// thread, so dropping it at once is a warning:
///
/// ```compile_fail
/// # #![deny(unused_must_use)]
/// # fn service(handle: &giong::Handle) -> std::io::Result<()> {
/// giong_mcp::Config::unix("/run/giong/mcp.sock").start(handle)?; // stopped at once
/// # Ok(())
/// # }
/// ```
#[must_use = "dropping McpServer stops the server at once: keep it, `let _mcp = ...;`"]
pub struct McpServer {
    handle: Handle,
    thread: Option<thread::JoinHandle<()>>,
    bound: Bound,
}

#[derive(Clone, Debug)]
enum Bound {
    Tcp(SocketAddr),
    /// Its place, and the socket file this server created there.
    Unix(EntryAt, FileId),
}

/// Tells one file from another at the same path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileId {
    dev: u64,
    ino: u64,
}

impl FileId {
    #[cfg(unix)]
    fn of(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }

    #[cfg(unix)]
    fn at(path: &Path) -> Option<Self> {
        std::fs::symlink_metadata(path).ok().map(|m| Self::of(&m))
    }

    /// Windows: the volume's serial number and the file's index, read from
    /// the socket file itself (not what a reparse point leads to). The
    /// creation time would not do: NTFS gives a file created under a name
    /// deleted moments before the old file's creation time.
    #[cfg(windows)]
    fn at(path: &Path) -> Option<Self> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: a NUL-terminated path; no access is asked for, only the
        // file's attributes, and the handle is checked and closed.
        let file = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if file == INVALID_HANDLE_VALUE {
            return None;
        }
        // SAFETY: all-zero is a valid value of this plain structure.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: an open handle and a structure to fill.
        let ok = unsafe { GetFileInformationByHandle(file, &mut info) };
        // SAFETY: the handle is open and closed once.
        unsafe { CloseHandle(file) };
        (ok != 0).then(|| Self {
            dev: u64::from(info.dwVolumeSerialNumber),
            ino: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        })
    }
}

impl McpServer {
    /// Where to point an MCP client, such as `http://127.0.0.1:7777/mcp`;
    /// `None` for a Unix socket, which has no URL MCP clients understand:
    /// see [`unix_path`](Self::unix_path) and [`Config::unix`].
    pub fn url(&self) -> Option<String> {
        match &self.bound {
            Bound::Tcp(addr) => Some(format!("http://{addr}/mcp")),
            Bound::Unix(..) => None,
        }
    }

    /// Where it listens, for a log line: the URL, or the socket's path.
    fn place(&self) -> String {
        match &self.bound {
            Bound::Tcp(addr) => format!("http://{addr}/mcp"),
            Bound::Unix(entry, _) => format!("the Unix socket {}", entry.path().display()),
        }
    }

    /// The TCP address it listens on; `None` for a Unix socket.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        match self.bound {
            Bound::Tcp(addr) => Some(addr),
            Bound::Unix(..) => None,
        }
    }

    /// The path of the Unix socket it listens on; `None` on TCP.
    pub fn unix_path(&self) -> Option<&Path> {
        match &self.bound {
            Bound::Tcp(_) => None,
            Bound::Unix(entry, _) => Some(entry.path()),
        }
    }

    /// Stops the server and waits for its thread. Requests being answered
    /// are dropped.
    pub fn stop(mut self) {
        self.shut_down();
    }

    fn shut_down(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.handle.shutdown();
            let _ = thread.join();
            if let Bound::Unix(entry, ours) = &self.bound {
                // Only the socket this server created: a later process may
                // have replaced it since.
                let _ = entry.with(|path| {
                    remove_if(path, *ours);
                    Ok(())
                });
            }
        }
    }
}

impl Drop for McpServer {
    fn drop(&mut self) {
        self.shut_down();
    }
}

impl fmt::Debug for McpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServer")
            .field("listening_on", &self.place())
            .finish()
    }
}

enum Listen {
    Tcp(SocketAddr),
    Unix(EntryAt),
}

pub(crate) enum Listener {
    Tcp(TcpListener),
    Unix(UnixListener),
}

impl Listen {
    fn bind(self) -> io::Result<(Listener, Bound)> {
        match self {
            Listen::Tcp(addr) => {
                let listener =
                    TcpListener::bind(addr).map_err(|e| bind_error(e, &addr.to_string()))?;
                let bound = listener.local_addr()?;
                bound_where_asked(addr, bound).map_err(|e| bind_error(e, &addr.to_string()))?;
                Ok((Listener::Tcp(listener), Bound::Tcp(bound)))
            }
            Listen::Unix(entry) => {
                let given = entry.path();
                let (listener, id) = entry
                    .with(|path| bind_unix(path, given))
                    .map_err(|e| bind_error(e, &format!("unix:{}", given.display())))?;
                Ok((Listener::Unix(listener), Bound::Unix(entry, id)))
            }
        }
    }
}

/// Refuses a listener that is not on the address it was asked for.
///
/// Linux 6.0.19 answers `bind` to an address in use with success and leaves
/// the socket unbound; listening then gives it a free port on every
/// interface. Without this check the server would start there, reachable
/// from other machines, instead of failing.
fn bound_where_asked(asked: SocketAddr, bound: SocketAddr) -> io::Result<()> {
    if bound.ip() == asked.ip() && (asked.port() == 0 || bound.port() == asked.port()) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        format!(
            "the kernel reported no error but left the socket on {bound}, as Linux 6.0.19 \
             does when the address is in use"
        ),
    ))
}

fn bind_error(e: io::Error, addr: &str) -> io::Error {
    // Already explained (a live socket in the way).
    if giong::error::code(&e).is_some() {
        return e;
    }
    io::Error::new(
        e.kind(),
        Error::new(
            Code::McpBind,
            format!("giong-mcp cannot listen on {addr} ({e})"),
            "give every process its own GIONG_MCP address (another port, port 0 for any free \
             one, or a socket path per process), stop whatever holds this one (`ss -ltnp` shows \
             it), or unset GIONG_MCP where the endpoint is not needed.",
        )
        .with_source(e),
    )
}

fn in_use(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AddrInUse,
        Error::new(
            Code::McpBind,
            format!(
                "giong-mcp cannot listen on unix:{}: another process is listening there",
                path.display()
            ),
            "give every process its own socket path, or stop the process that listens there.",
        ),
    )
}

/// Binds a Unix socket at `path`, replacing a stale socket file but no
/// other file. An error calls it `given`. Windows cannot restrict the file here (see [`Config::unix`]).
#[cfg(windows)]
fn bind_unix(path: &Path, given: &Path) -> io::Result<(UnixListener, FileId)> {
    if std::fs::symlink_metadata(path).is_ok() {
        if !is_socket_file(path) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", given.display()),
            ));
        }
        if !is_stale(path) {
            return Err(in_use(given));
        }
        let _ = std::fs::remove_file(path);
    }
    let listener = UnixListener::bind(path)?;
    let id = FileId::at(path).ok_or_else(|| io::Error::other("the socket file vanished"))?;
    Ok((listener, id))
}

/// Whether the file at `path` is a Unix socket: on Windows a reparse point
/// tagged `IO_REPARSE_TAG_AF_UNIX`.
#[cfg(windows)]
fn is_socket_file(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindFirstFileW, FILE_ATTRIBUTE_REPARSE_POINT, WIN32_FIND_DATAW,
    };
    const IO_REPARSE_TAG_AF_UNIX: u32 = 0x8000_0023;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: all-zero is a valid value of this plain structure.
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a structure to fill; the handle is
    // checked and closed.
    let find = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if find == INVALID_HANDLE_VALUE {
        return false;
    }
    // SAFETY: an open search handle, closed once.
    unsafe { FindClose(find) };
    data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        && data.dwReserved0 == IO_REPARSE_TAG_AF_UNIX
}

/// Binds a Unix socket at `path` that only this user can use. It is bound
/// under a temporary name in the same directory, restricted to mode `0600`,
/// and then linked to `path`, so it is never reachable with looser
/// permissions, and a live socket at `path` is never replaced: linking
/// fails if anything is there. A stale socket (nobody listening) is
/// removed first. An error calls it `given`.
#[cfg(unix)]
fn bind_unix(path: &Path, given: &Path) -> io::Result<(UnixListener, FileId)> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let tmp = dir.join(format!(
        ".giong-mcp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    // A Unix socket path holds at most 107 bytes.
    if tmp.as_os_str().len() > 107 {
        return bind_in_place(path, given);
    }
    // Left by an earlier process with the same pid that died right here.
    let _ = std::fs::remove_file(&tmp);
    let listener = UnixListener::bind(&tmp)?;
    let linked = only_ours(&tmp).and_then(|()| link_over_stale(&tmp, path, given));
    let _ = std::fs::remove_file(&tmp);
    let id = linked?;
    Ok((listener, id))
}

/// Mode `0600` for the socket file `path`, and for nothing else: work that may
/// write in its directory can put a link in its place at any moment.
#[cfg(target_os = "linux")]
fn only_ours(path: &Path) -> io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
    let at = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // Not through `custom_flags` of the standard library, which takes `O_PATH`
    // for a part of the access mode on musl and leaves it out.
    let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: the path ends in a NUL.
    let file = match unsafe { libc::open(at.as_ptr(), flags) } {
        -1 => return Err(io::Error::last_os_error()),
        // SAFETY: the descriptor is new and nobody else has it.
        fd => unsafe { std::fs::File::from_raw_fd(fd) },
    };
    if !file.metadata()?.file_type().is_socket() {
        return Err(io::Error::other("something took the socket file's place"));
    }
    // `fchmod` takes no such descriptor.
    let open = format!("/proc/thread-self/fd/{}", file.as_raw_fd());
    let mode = std::fs::Permissions::from_mode(0o600);
    match std::fs::set_permissions(open, mode.clone()) {
        // No `/proc`: then no work is under a grant that lets it write.
        Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::set_permissions(path, mode),
        done => done,
    }
}

/// As on Linux, where the system has a call for it.
#[cfg(all(unix, not(target_os = "linux")))]
fn only_ours(path: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let flags = libc::AT_SYMLINK_NOFOLLOW;
    // SAFETY: the path ends in a NUL.
    match unsafe { libc::fchmodat(libc::AT_FDCWD, path.as_ptr(), 0o600, flags) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(unix)]
fn link_over_stale(tmp: &Path, path: &Path, given: &Path) -> io::Result<FileId> {
    let id = FileId::at(tmp).ok_or_else(|| io::Error::other("the socket file vanished"))?;
    for _ in 0..2 {
        match std::fs::hard_link(tmp, path) {
            Ok(()) => return Ok(id),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let meta = std::fs::symlink_metadata(path)?;
                if !meta.file_type().is_socket() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("{} exists and is not a socket", given.display()),
                    ));
                }
                if !is_stale(path) {
                    return Err(in_use(given));
                }
                remove_if(path, FileId::of(&meta));
            }
            Err(e) => return Err(e),
        }
    }
    // Replaced again since: someone else is starting on the same path.
    Err(in_use(given))
}

/// Where the temporary name would be too long for a socket address: bind
/// at `path` itself and restrict it right after.
#[cfg(unix)]
fn bind_in_place(path: &Path, given: &Path) -> io::Result<(UnixListener, FileId)> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
        if !is_stale(path) {
            return Err(in_use(given));
        }
        let _ = std::fs::remove_file(path);
    }
    let listener = UnixListener::bind(path)?;
    only_ours(path)?;
    let id = FileId::at(path).ok_or_else(|| io::Error::other("the socket file vanished"))?;
    Ok((listener, id))
}

/// Nobody listens on the socket at `path`.
#[cfg(unix)]
fn is_stale(path: &Path) -> bool {
    matches!(
        std::os::unix::net::UnixStream::connect(path),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused
    )
}

/// Nobody listens on the socket at `path`: a blocking connect refused
/// (Windows' standard library has no Unix sockets, so Winsock's own).
#[cfg(windows)]
fn is_stale(path: &Path) -> bool {
    use std::sync::{Mutex, PoisonError};
    use windows_sys::Win32::Networking::WinSock::{
        closesocket, connect, WSAGetLastError, WSASocketW, WSAStartup, AF_UNIX, INVALID_SOCKET,
        SOCKADDR, SOCKADDR_UN, SOCKET_ERROR, SOCK_STREAM, WSADATA, WSAECONNREFUSED,
        WSA_FLAG_NO_HANDLE_INHERIT,
    };
    // Winsock paths are UTF-8, with room for a terminating NUL.
    let Some(text) = path.to_str() else {
        return false;
    };
    // SAFETY: an all-zero `SOCKADDR_UN` is a valid value.
    let mut addr: SOCKADDR_UN = unsafe { std::mem::zeroed() };
    if text.len() >= addr.sun_path.len() || text.as_bytes().contains(&0) {
        return false;
    }
    addr.sun_family = AF_UNIX;
    for (to, &from) in addr.sun_path.iter_mut().zip(text.as_bytes()) {
        *to = from as _;
    }
    // Winsock counts its users; this one stays for the life of the process,
    // as the standard library's does. A start that failed is tried again.
    static STARTED: Mutex<bool> = Mutex::new(false);
    let mut started = STARTED.lock().unwrap_or_else(PoisonError::into_inner);
    if !*started {
        // SAFETY: `data` is written by the call.
        let mut data: WSADATA = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        *started = unsafe { WSAStartup(0x202, &mut data) } == 0;
    }
    drop(started);
    // SAFETY: no protocol info pointer.
    let sock = unsafe {
        WSASocketW(
            i32::from(AF_UNIX),
            SOCK_STREAM,
            0,
            std::ptr::null(),
            0,
            WSA_FLAG_NO_HANDLE_INHERIT,
        )
    };
    if sock == INVALID_SOCKET {
        return false;
    }
    // SAFETY: the address and its length.
    let res = unsafe {
        connect(
            sock,
            (&addr as *const SOCKADDR_UN).cast::<SOCKADDR>(),
            std::mem::size_of::<SOCKADDR_UN>() as i32,
        )
    };
    // SAFETY: no precondition; read before the close can change it.
    let refused = res == SOCKET_ERROR && unsafe { WSAGetLastError() } == WSAECONNREFUSED;
    // SAFETY: the socket made above, closed once.
    unsafe { closesocket(sock) };
    refused
}

/// Removes the file at `path` if it is still `id`.
fn remove_if(path: &Path, id: FileId) {
    if FileId::at(path) == Some(id) {
        let _ = std::fs::remove_file(path);
    }
}

fn bad_token(what: String) -> io::Error {
    Error::new(
        Code::McpBadToken,
        what,
        format!(
            "use a secret of at least {MIN_TOKEN_LEN} letters, digits or -._~+/ characters, such \
             as the output of `openssl rand -hex 16`, in GIONG_MCP_TOKEN or Config::token."
        ),
    )
    .into()
}

/// A token must be one a client can send as `Bearer <token>` (RFC 6750's
/// `b64token`) and long enough not to be guessed.
fn check_token(token: &str) -> io::Result<()> {
    if token.trim().is_empty() {
        return Err(bad_token(
            "the MCP token is empty, which would let in requests with no token at all".into(),
        ));
    }
    let body = token.trim_end_matches('=');
    let allowed = |c: char| c.is_ascii_alphanumeric() || "-._~+/".contains(c);
    if body.is_empty() || !body.chars().all(allowed) {
        return Err(bad_token(
            "the MCP token has characters a bearer token cannot carry (only letters, digits, \
             -._~+/ and a final =)"
                .into(),
        ));
    }
    if token.len() < MIN_TOKEN_LEN {
        return Err(bad_token(format!(
            "the MCP token is {} characters long, too short to keep others out",
            token.len()
        )));
    }
    Ok(())
}

fn bad_address(what: String) -> io::Error {
    Error::new(
        Code::McpBadAddress,
        what,
        "write a loopback address with a port (127.0.0.1:7777, [::1]:7777, localhost:7777) or \
         unix: and a socket path (unix:/run/giong/mcp.sock).",
    )
    .into()
}

/// Parses a loopback address. Names other than `localhost` are not
/// resolved: the point is to be sure where the server listens.
fn parse_local(addr: &str) -> io::Result<SocketAddr> {
    let parsed = match addr.parse::<SocketAddr>() {
        Ok(a) => a,
        Err(_) => {
            let port = addr
                .strip_prefix("localhost:")
                .and_then(|p| p.parse::<u16>().ok())
                .ok_or_else(|| bad_address(format!("{addr:?} is not an IP address and port")))?;
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
        }
    };
    if !parsed.ip().is_loopback() {
        return Err(Error::new(
            Code::McpNotLocal,
            format!("giong-mcp will not listen on {parsed}, which other machines can reach"),
            "listen on 127.0.0.1, [::1] or a Unix socket, and forward the port to reach it from \
             elsewhere (ssh -L, kubectl port-forward).",
        )
        .into());
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_addresses_are_accepted() {
        assert_eq!(
            parse_local("127.0.0.1:7777").unwrap(),
            "127.0.0.1:7777".parse().unwrap()
        );
        assert_eq!(parse_local("[::1]:0").unwrap(), "[::1]:0".parse().unwrap());
        assert_eq!(
            parse_local("localhost:80").unwrap(),
            "127.0.0.1:80".parse().unwrap()
        );
        for addr in ["0.0.0.0:7777", "10.1.2.3:7777", "[::]:7777"] {
            let err = parse_local(addr).unwrap_err();
            assert_eq!(giong::error::code(&err), Some(Code::McpNotLocal), "{addr}");
        }
        for addr in ["example.com:7777", "127.0.0.1", "localhost", ":7777"] {
            let err = parse_local(addr).unwrap_err();
            assert_eq!(
                giong::error::code(&err),
                Some(Code::McpBadAddress),
                "{addr}"
            );
        }
    }

    /// Work that may write in the socket's directory can put a link there
    /// between the bind and the change of the mode.
    #[cfg(unix)]
    #[test]
    fn a_link_in_the_place_of_the_socket_changes_no_other_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("giong-mcp-mode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mode = |name: &str| std::fs::metadata(dir.join(name)).unwrap().mode() & 0o777;
        std::fs::write(dir.join("page"), "").unwrap();
        std::fs::set_permissions(dir.join("page"), PermissionsExt::from_mode(0o644)).unwrap();
        let other = std::os::unix::net::UnixListener::bind(dir.join("other")).unwrap();
        std::fs::set_permissions(dir.join("other"), PermissionsExt::from_mode(0o666)).unwrap();
        for (name, before) in [("page", 0o644), ("other", 0o666)] {
            let link = dir.join(format!("to-{name}"));
            std::os::unix::fs::symlink(dir.join(name), &link).unwrap();
            // macOS changes the mode of the link itself.
            assert_eq!(only_ours(&link).is_ok(), cfg!(not(target_os = "linux")));
            assert_eq!(mode(name), before);
        }
        let socket = std::os::unix::net::UnixListener::bind(dir.join("s")).unwrap();
        only_ours(&dir.join("s")).unwrap();
        assert_eq!(mode("s"), 0o600);
        drop((other, socket));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tokens_must_be_long_and_sendable() {
        for good in [
            "0123456789abcdef",
            "b2RkLXRva2VuLW9mLTI0LWJ5dGVz",
            "abc-DEF_ghi.jkl~mno+pqr/stu==",
        ] {
            check_token(good).unwrap();
        }
        for bad in [
            "",
            "   ",
            "short",
            "0123456789abcde",
            "0123456789 abcdef",
            "0123456789abcdef\n",
            "0123456789abcdef\r\nX-Evil: 1",
            "0123456789abcdé",
            "==0123456789abcdef",
            "================",
        ] {
            let err = check_token(bad).unwrap_err();
            assert_eq!(giong::error::code(&err), Some(Code::McpBadToken), "{bad:?}");
        }
    }

    #[test]
    fn a_listener_elsewhere_than_asked_is_refused() {
        let asked: SocketAddr = "127.0.0.1:7777".parse().unwrap();
        assert!(bound_where_asked(asked, asked).is_ok());
        let any_port: SocketAddr = "127.0.0.1:0".parse().unwrap();
        assert!(bound_where_asked(any_port, asked).is_ok());
        // What Linux 6.0.19 leaves after a `bind` to a busy address.
        for bound in ["0.0.0.0:40199", "127.0.0.1:7778", "0.0.0.0:7777"] {
            let err = bound_where_asked(asked, bound.parse().unwrap()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
            let err = bind_error(err, "127.0.0.1:7777");
            assert_eq!(giong::error::code(&err), Some(Code::McpBind));
            assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
            assert!(err.to_string().contains(bound), "{err}");
        }
        let wildcard: SocketAddr = "0.0.0.0:41000".parse().unwrap();
        assert!(bound_where_asked(any_port, wildcard).is_err());
    }

    #[test]
    fn snapshot_timeout_is_finite() {
        let cfg = Config::tcp("127.0.0.1:0").snapshot_timeout(Duration::MAX);
        assert_eq!(cfg.snapshot_timeout, MAX_SNAPSHOT_TIMEOUT);
        let cfg = Config::tcp("127.0.0.1:0").snapshot_timeout(Duration::ZERO);
        assert_eq!(cfg.snapshot_timeout, Duration::from_millis(1));
    }
}
