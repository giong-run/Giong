//! Finding a running service and asking its giong-mcp server, for `top`,
//! `routes`, `openapi` and the dashboard.
//!
//! Where the service is, first match wins:
//!
//! 1. `--mcp <address>`: `127.0.0.1:7777` or `unix:/path/to/socket`, with the
//!    token in `GIONG_MCP_TOKEN` (required on TCP, checked on a Unix socket
//!    too when the service has one);
//! 2. `GIONG_MCP` (and `GIONG_MCP_TOKEN`), as the service itself reads them;
//! 3. `.giong/dev.json` in the project, which `giong dev` writes for the run it
//!    is serving (`mcp_socket`, `mcp_token`); in a workspace it is at the
//!    root, above the member the command may run in ([`served_from`]).
//!
//! The client is plain HTTP/1.1 over a loopback socket or a Unix socket, one
//! request per connection, with the standard library only.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use giong_json::{json, Value};

use crate::code::Code;
use crate::project::find_manifest_dir;
use crate::report::Failure;

/// How long a call may take in all, connecting included: `profile` takes up
/// to 10 s.
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
/// How long connecting may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// The largest answer read: giong-mcp's own limit is 4 MiB.
const MAX_ANSWER: usize = 8 << 20;

/// Where a service's giong-mcp listens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    Tcp(String),
    Unix(PathBuf),
}

impl Endpoint {
    /// `127.0.0.1:7777` or `unix:/path`.
    pub fn parse(text: &str) -> Result<Endpoint, Failure> {
        let text = text.trim();
        if let Some(path) = text.strip_prefix("unix:") {
            if path.is_empty() {
                return Err(bad_address(text));
            }
            return Ok(Endpoint::Unix(PathBuf::from(path)));
        }
        if text.is_empty() || !text.contains(':') {
            return Err(bad_address(text));
        }
        Ok(Endpoint::Tcp(text.to_string()))
    }
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Endpoint::Tcp(a) => f.write_str(a),
            Endpoint::Unix(p) => write!(f, "unix:{}", p.display()),
        }
    }
}

fn bad_address(text: &str) -> Failure {
    Failure::new(
        Code::USAGE,
        format!("{text:?} is not a giong-mcp address"),
        "give an address such as 127.0.0.1:7777 or unix:/run/app/mcp.sock",
    )
}

/// A running service's giong-mcp server.
#[derive(Clone, Debug)]
pub struct Service {
    pub endpoint: Endpoint,
    pub token: Option<String>,
    /// Where it was found: `--mcp`, `GIONG_MCP` or `.giong/dev.json`.
    pub found_in: String,
}

/// What `giong dev` writes to `.giong/dev.json` while it serves a run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DevState {
    pub pid: Option<u64>,
    pub mcp_socket: Option<PathBuf>,
    pub mcp_token: Option<String>,
    pub listen: Vec<String>,
    pub log: Option<PathBuf>,
}

impl DevState {
    /// The `.giong/dev.json` for the project around `dir`
    /// ([`served_from`]); `None` when there is none.
    pub fn around(dir: &Path) -> Option<DevState> {
        DevState::read(&served_from(dir)?)
    }

    /// Reads `.giong/dev.json` under `root`; `None` when there is none.
    pub fn read(root: &Path) -> Option<DevState> {
        let text = crate::state::read_to_string(&root.join(".giong").join("dev.json")).ok()?;
        let v: Value = giong_json::parse(&text).ok()?;
        let path = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(PathBuf::from);
        Some(DevState {
            pid: v["pid"].as_u64(),
            mcp_socket: path("mcp_socket"),
            mcp_token: v["mcp_token"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            listen: v["listen"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .filter_map(loopback)
                        .collect()
                })
                .unwrap_or_default(),
            log: path("log").and_then(|p| inside_giong(root, p)),
        })
    }
}

/// A `listen` entry of `.giong/dev.json` as an address on this machine, or
/// `None`. The file sits in the project, and a cloned repository can commit
/// one: an entry naming another host (or a URL) would have `giong record
/// replay` send the values it reads from the environment there. `giong dev`
/// writes plain `host:port` entries; a wildcard address answers on loopback.
fn loopback(addr: &str) -> Option<String> {
    let (host, port) = addr.rsplit_once(':')?;
    port.parse::<u16>().ok().filter(|p| *p != 0)?;
    let host = match host {
        "0.0.0.0" | "localhost" => "127.0.0.1",
        "[::]" | "[::1]" => "[::1]",
        h if h
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback()) =>
        {
            h
        }
        _ => return None,
    };
    Some(format!("{host}:{port}"))
}

/// The `log` of `.giong/dev.json` when it is a file in `root/.giong`, or
/// `None`: a committed file must not point `giong record list` or the
/// dashboard at any other file the user can read.
fn inside_giong(root: &Path, p: PathBuf) -> Option<PathBuf> {
    let p = if p.is_relative() { root.join(p) } else { p };
    if p.components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    let giong = root.join(".giong");
    if p.starts_with(&giong) {
        return Some(p);
    }
    // The same folder by another name: giong dev and this command may see
    // the project through different paths (on macOS /var is /private/var).
    let giong = std::fs::canonicalize(&giong).ok()?;
    let folder = std::fs::canonicalize(p.parent()?).ok()?;
    folder.starts_with(giong).then_some(p)
}

/// The nearest of the [`folders_above`] `start` where `giong dev` runs or ran.
/// Not above a `.giong` that somebody else could have left there ([`ours`]):
/// it is not taken, and what is further up is another project's.
pub fn served_above(start: &Path) -> Option<PathBuf> {
    let has_state = |dir: &PathBuf| {
        let state = dir.join(".giong");
        state.join("dev.json").is_file() || state.join("dev.log").is_file()
    };
    let nearest = folders_above(start).into_iter().find(has_state);
    nearest.filter(|dir| ours(dir, start))
}

/// The directories whose `giong dev` a command said in `start` can be about,
/// the nearest first: `start` and those above it, up to the checkout's own
/// top. A git worktree is often kept inside the main checkout
/// (`.claude/worktrees/<name>`), and a command said there is not about the
/// main one. Above a package that names its workspace is that workspace, which
/// may be anywhere.
pub fn folders_above(start: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for dir in start.ancestors() {
        found.push(dir.to_path_buf());
        if let Some(workspace) = crate::project::workspace_named(dir) {
            found.push(workspace);
            break;
        }
        if crate::watch::checkout_top(dir) {
            break;
        }
    }
    found
}

/// Whether the project at `root` may be taken for the one of `start`: it has
/// no `.giong`, or one that is [`trusted`]. Asked of every root whose `.giong`
/// is then read, also of one that a Cargo.toml or cargo names: whoever can
/// leave a `.giong` above `start` can leave a Cargo.toml beside it, and cargo
/// looks at no owner.
pub fn ours(root: &Path, start: &Path) -> bool {
    let state = crate::state::dir(root);
    !crate::state::exists(&state) || trusted(&state, start)
}

/// Whether the `.giong` folder `state`, found at or above `start`, may speak for
/// it: it belongs to this user, to root, or to whoever owns `start` (a
/// project mounted into a container, where the user is another one). Outside
/// a checkout the search goes up to the root of the file system, through
/// folders where everybody may write, such as `/tmp`. The files of a
/// stranger there would name the process and the container that `giong dev
/// stop` stops.
///
/// In `start` itself the owner does not matter, unless everybody may write
/// there: users who share a project share its `.giong`, and whoever may write
/// in its root may change its build script too.
#[cfg(unix)]
fn trusted(state: &Path, start: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // A link is not followed: `crate::state` refuses it with its reason.
    let owner = |p: &Path| std::fs::symlink_metadata(p).ok().map(|m| m.uid());
    let kept = || std::fs::metadata(start).is_ok_and(|m| m.mode() & 0o002 == 0);
    owner(state).is_some_and(|uid| speaks(uid, crate::unixproc::user(), owner(start)))
        || (state.parent() == Some(start) && kept())
}

/// [`trusted`] by the owners alone: of the folder, of this process and of
/// where the command was said.
#[cfg(unix)]
fn speaks(folder: u32, me: u32, start: Option<u32>) -> bool {
    folder == 0 || folder == me || Some(folder) == start
}

#[cfg(not(unix))]
fn trusted(_: &Path, _: &Path) -> bool {
    true
}

/// The directory whose `.giong` tells of the `giong dev` of the project
/// around `dir`: a workspace has one, at its root, for every member. With
/// none, the project's own.
pub fn served_from(dir: &Path) -> Option<PathBuf> {
    served_above(dir).or_else(|| project_of(dir))
}

/// The nearest directory at or above `dir` with a Cargo.toml, unless it is
/// not [`ours`].
fn project_of(dir: &Path) -> Option<PathBuf> {
    find_manifest_dir(dir).filter(|root| ours(root, dir))
}

/// What the `giong dev` of the project here wrote, if any.
pub fn dev_state() -> Option<DevState> {
    DevState::around(&std::env::current_dir().ok()?)
}

/// The project root of the current directory, if in one.
pub fn project_root() -> Option<PathBuf> {
    project_of(&std::env::current_dir().ok()?)
}

/// The project root, or the current directory when not in a project.
pub fn base_dir() -> PathBuf {
    project_root()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The first symbolic link at `out`, or at a folder between it and the
/// project (or the current directory), if any. A repository can commit a
/// link, so a command that writes or reads a file in the project refuses
/// one rather than follow it to a file outside. A path outside the project
/// is the caller's own choice: only its last part is checked. Folders are
/// compared by what they resolve to, so the project reached by another name
/// (on macOS /var is /private/var) is still the project.
pub fn link_on_the_way(out: &Path) -> Option<PathBuf> {
    let out = if out.is_relative() {
        std::env::current_dir()
            .map(|d| d.join(out))
            .unwrap_or_else(|_| out.to_path_buf())
    } else {
        out.to_path_buf()
    };
    let is_link = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    let base = base_dir();
    let base = std::fs::canonicalize(&base).unwrap_or(base);
    let mut first = None;
    for p in out.ancestors() {
        if p == base || std::fs::canonicalize(p).is_ok_and(|c| c == base) {
            return first;
        }
        if first.is_none() && is_link(p) {
            first = Some(p.to_path_buf());
        }
    }
    is_link(&out).then_some(out)
}

/// Finds the service: `--mcp`, then `GIONG_MCP`, then `.giong/dev.json`.
pub fn locate(mcp_flag: Option<&str>) -> Result<Service, Failure> {
    let env_token = std::env::var("GIONG_MCP_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    if let Some(addr) = mcp_flag {
        return Ok(Service {
            endpoint: Endpoint::parse(addr)?,
            token: env_token,
            found_in: "--mcp".into(),
        });
    }
    if let Some(addr) = std::env::var("GIONG_MCP").ok().filter(|a| !a.is_empty()) {
        return Ok(Service {
            endpoint: Endpoint::parse(&addr)?,
            token: env_token,
            found_in: "GIONG_MCP".into(),
        });
    }
    if let Some(dev) = dev_state() {
        if let Some(sock) = dev.mcp_socket {
            return Ok(Service {
                endpoint: Endpoint::Unix(sock),
                token: dev.mcp_token,
                found_in: ".giong/dev.json".into(),
            });
        }
    }
    Err(no_service())
}

/// Why there is nothing to ask. `giong dev` may well run here: after a build
/// that failed, or before the first one serves, it has no service, and to be
/// told to start it would send people the wrong way.
fn no_service() -> Failure {
    let dev = std::env::current_dir()
        .ok()
        .and_then(|dir| served_from(&dir))
        .map(|root| crate::cmd::devctl::project_status(&root));
    let (state, why) = match &dev {
        Some((p, findings)) if p["running"] == true => (
            p["state"].as_str().unwrap_or(""),
            findings.first().map(|f| f.title.as_str()),
        ),
        _ => ("", None),
    };
    match state {
        "building" | "starting" => Failure::new(
            Code::NO_SERVICE,
            "no running service to ask: giong dev runs here, but no build serves yet",
            "giong dev wait returns once it serves: run it, then ask again",
        ),
        "failed" => Failure::new(
            Code::NO_SERVICE,
            format!(
                "no running service to ask: giong dev runs here, but nothing serves{}",
                why.map(|w| format!(": {w}")).unwrap_or_default()
            ),
            "giong dev status shows the errors: fix the code and save, and giong dev builds and \
             starts it again; giong dev wait returns once it serves",
        ),
        // Its giong-mcp listens where that says, which dev.json does not have.
        "serving" => Failure::new(
            Code::NO_SERVICE,
            "no running service to ask: giong dev runs here, but GIONG_MCP is set for its service, \
             in .env or where giong dev was started",
            "pass that address with --mcp, and set GIONG_MCP_TOKEN to the service's token; without \
             GIONG_MCP there, giong dev sets one that this command finds by itself",
        ),
        _ => Failure::new(
            Code::NO_SERVICE,
            "no running service to ask: no --mcp, no GIONG_MCP and no giong dev running here",
            "start the service with giong dev, or run it with GIONG_MCP=127.0.0.1:7777 and \
             GIONG_MCP_TOKEN set and pass --mcp 127.0.0.1:7777 (the service must keep \
             giong_mcp::start_from_env(&handle) alive)",
        ),
    }
}

impl Service {
    /// Calls a tool and returns its structured answer.
    pub fn call(&self, tool: &str, arguments: Value) -> Result<Value, Failure> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        })
        .to_string();
        let reply = self.post(&body)?;
        if let Some(err) = reply.get("error") {
            let message = err["message"].as_str().unwrap_or("an error");
            // -32602: unknown tool (giong-mcp answers that for a tool its
            // build does not have).
            if err["code"] == -32602 && message.starts_with("unknown tool") {
                return Err(Failure::new(
                    Code::MCP_NO_TOOL,
                    format!("the service's giong-mcp has no {tool} tool: {message}"),
                    no_tool_fix(tool),
                ));
            }
            return Err(Failure::new(
                Code::MCP_TOOL_ERROR,
                format!("giong-mcp refused {tool}: {message}"),
                "check the call; giong-mcp's README lists the tools and their arguments",
            ));
        }
        let result = &reply["result"];
        if result["isError"] == true {
            let text = result["content"][0]["text"].as_str().unwrap_or("");
            if text.contains("unknown tool") || text.contains("no tool") {
                return Err(Failure::new(
                    Code::MCP_NO_TOOL,
                    format!("the service's giong-mcp has no {tool} tool: {text}"),
                    no_tool_fix(tool),
                ));
            }
            return Err(Failure::new(
                Code::MCP_TOOL_ERROR,
                format!("giong-mcp refused {tool}: {text}"),
                "check the call; giong-mcp's README lists the tools and their arguments",
            ));
        }
        match result.get("structuredContent") {
            Some(v) => Ok(v.clone()),
            None => Err(Failure::new(
                Code::MCP_TOOL_ERROR,
                format!("giong-mcp's answer to {tool} has no structuredContent"),
                "use a giong-mcp of the same version as this command",
            )),
        }
    }

    fn unreachable(&self, why: impl std::fmt::Display) -> Failure {
        let deleted = matches!(&self.endpoint, Endpoint::Unix(path) if !path.exists());
        let fix = if deleted && self.found_in == ".giong/dev.json" {
            "giong dev restart starts the service again, with a new socket when this one was \
             deleted (git clean -fdx does); a service that never makes one has to keep \
             giong_mcp::start_from_env(&handle) alive"
        } else {
            "check that the service is running and keeps giong_mcp::start_from_env(&handle) \
             alive, and that the address and GIONG_MCP_TOKEN match the service's"
        };
        Failure::new(
            Code::MCP_UNREACHABLE,
            format!(
                "the service's giong-mcp at {} (from {}) does not answer: {why}",
                self.endpoint, self.found_in
            ),
            fix,
        )
    }

    /// One `POST /mcp`; returns the JSON-RPC reply.
    fn post(&self, body: &str) -> Result<Value, Failure> {
        let mut head = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/json\r\nAccept: application/json\r\n\
             MCP-Protocol-Version: 2025-06-18\r\nContent-Length: {}\r\n",
            body.len()
        );
        // On every transport: giong-mcp checks a token it was given on a
        // Unix socket too.
        if let Some(t) = &self.token {
            head.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        head.push_str("\r\n");
        let deadline = Instant::now() + CALL_TIMEOUT;
        let raw = match &self.endpoint {
            Endpoint::Tcp(addr) => {
                let targets: Vec<SocketAddr> = addr
                    .to_socket_addrs()
                    .map_err(|e| self.unreachable(e))?
                    .collect();
                if targets.is_empty() {
                    return Err(self.unreachable("the address resolves to nothing"));
                }
                // Every address it resolves to (localhost: ::1, then 127.0.0.1).
                let mut last = None;
                let mut stream = None;
                for t in &targets {
                    match TcpStream::connect_timeout(t, CONNECT_TIMEOUT) {
                        Ok(s) => {
                            stream = Some(s);
                            break;
                        }
                        Err(e) => last = Some(e),
                    }
                }
                let Some(mut s) = stream else {
                    return Err(self.unreachable(
                        last.map_or_else(|| "no address".to_string(), |e| e.to_string()),
                    ));
                };
                exchange(&mut s, &head, body, deadline).map_err(|e| self.unreachable(e))?
            }
            #[cfg(unix)]
            Endpoint::Unix(path) => {
                let mut s = connect_unix(path).map_err(|e| self.unreachable(e))?;
                exchange(&mut s, &head, body, deadline).map_err(|e| self.unreachable(e))?
            }
            #[cfg(not(unix))]
            Endpoint::Unix(_) => {
                return Err(self.unreachable("Unix sockets are not available on this system"))
            }
        };
        let (status, body) = parse_response(&raw).map_err(|e| self.unreachable(e))?;
        match status {
            200 => giong_json::parse_bytes(&body)
                .map_err(|e| self.unreachable(format!("the answer is not JSON: {e}"))),
            401 => Err(Failure::new(
                Code::MCP_UNREACHABLE,
                format!(
                    "the service's giong-mcp at {} refused the token (401)",
                    self.endpoint
                ),
                "set GIONG_MCP_TOKEN to the token the service was started with (on a Unix socket \
                 too, when the service has one)",
            )),
            other => Err(self.unreachable(format!(
                "HTTP {other}: {}",
                String::from_utf8_lossy(&body).trim()
            ))),
        }
    }
}

fn no_tool_fix(tool: &str) -> String {
    if tool == "routes" {
        // This command's release, as the project's Cargo.toml writes it.
        let release = env!("CARGO_PKG_VERSION")
            .splitn(3, '.')
            .take(2)
            .collect::<Vec<_>>()
            .join(".");
        format!(
            "build the service with giong-mcp's web feature (giong-mcp = {{ version = \
             \"{release}\", features = [\"web\"] }}) and giong-web {release}; the routes are \
             giong-web's, so a gRPC service has none to list"
        )
    } else {
        format!("use a giong-mcp version that has the {tool} tool")
    }
}

trait Stream: Read + Write {
    fn timeouts(&self, d: Duration) -> std::io::Result<()>;
}

impl Stream for TcpStream {
    fn timeouts(&self, d: Duration) -> std::io::Result<()> {
        self.set_read_timeout(Some(d))?;
        self.set_write_timeout(Some(d))
    }
}

#[cfg(unix)]
impl Stream for std::os::unix::net::UnixStream {
    fn timeouts(&self, d: Duration) -> std::io::Result<()> {
        self.set_read_timeout(Some(d))?;
        self.set_write_timeout(Some(d))
    }
}

/// A Unix socket connection, given up on after [`CONNECT_TIMEOUT`] (std has
/// no timeout for it: a socket whose backlog is full blocks the connect).
#[cfg(unix)]
fn connect_unix(path: &Path) -> std::io::Result<std::os::unix::net::UnixStream> {
    let (tx, rx) = std::sync::mpsc::channel();
    let p = path.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(std::os::unix::net::UnixStream::connect(p));
    });
    rx.recv_timeout(CONNECT_TIMEOUT).unwrap_or_else(|_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("connecting timed out after {} s", CONNECT_TIMEOUT.as_secs()),
        ))
    })
}

/// The time left before `deadline`, or a "timed out" error.
fn left(deadline: Instant) -> std::io::Result<Duration> {
    let now = Instant::now();
    if now >= deadline {
        return Err(timed_out());
    }
    Ok(deadline - now)
}

fn timed_out() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("no whole answer within {} s", CALL_TIMEOUT.as_secs()),
    )
}

/// Sends the request and reads the answer, all within `deadline`: a server
/// that never answers, or trickles bytes, fails with "timed out", not an
/// OS error number.
fn exchange<S: Stream>(
    s: &mut S,
    head: &str,
    body: &str,
    deadline: Instant,
) -> std::io::Result<Vec<u8>> {
    let timeout = |e: std::io::Error| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            timed_out()
        } else {
            e
        }
    };
    s.timeouts(left(deadline)?)?;
    s.write_all(head.as_bytes()).map_err(timeout)?;
    s.write_all(body.as_bytes()).map_err(timeout)?;
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        if let Err(e) = s.timeouts(left(deadline)?) {
            // macOS refuses a timeout on a socket the peer has closed
            // (EINVAL); the one set above still bounds the read, which
            // returns at once.
            if e.raw_os_error().is_none() {
                return Err(e);
            }
        }
        let n = match s.read(&mut chunk) {
            // A signal, as the SIGCHLD of a process another thread started,
            // ends a read with a timeout early (#537): again, with what is
            // left of the deadline.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            r => r.map_err(timeout)?,
        };
        if n == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..n]);
        if out.len() > MAX_ANSWER {
            return Err(std::io::Error::other("the answer is larger than 8 MiB"));
        }
        if response_complete(&out) {
            break;
        }
    }
    Ok(out)
}

/// Whether `raw` holds a whole response with a `Content-Length`.
fn response_complete(raw: &[u8]) -> bool {
    let Some(end) = find(raw, b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&raw[..end]);
    content_length(&head).is_some_and(|n| raw.len() >= end + 4 + n)
}

fn content_length(head: &str) -> Option<usize> {
    head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse().ok())?
    })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The status and body of an HTTP/1.1 response (`Content-Length`,
/// chunked, or read to the end).
pub fn parse_response(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let end = find(raw, b"\r\n\r\n").ok_or("the answer ended before its headers")?;
    let head = String::from_utf8_lossy(&raw[..end]);
    let status_line = head.lines().next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("not an HTTP answer: {status_line:?}"))?;
    let rest = &raw[end + 4..];
    let chunked = head.lines().skip(1).any(|l| {
        l.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        })
    });
    let body = if chunked {
        dechunk(rest)?
    } else if let Some(n) = content_length(&head) {
        if rest.len() < n {
            return Err(format!(
                "the answer was cut short: {} of {n} bytes",
                rest.len()
            ));
        }
        rest[..n].to_vec()
    } else {
        rest.to_vec()
    };
    Ok((status, body))
}

fn dechunk(mut rest: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = find(rest, b"\r\n").ok_or("a chunk size line is cut short")?;
        let size_text = String::from_utf8_lossy(&rest[..line_end]);
        let digits = size_text.split(';').next().unwrap_or("").trim();
        // Hex digits only: from_str_radix alone also takes "+5".
        let size = Some(digits)
            .filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|d| usize::from_str_radix(d, 16).ok())
            .ok_or_else(|| format!("bad chunk size {size_text:?}"))?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        // A size near usize::MAX is just a chunk that never arrives.
        if rest.len() < size.saturating_add(2) {
            return Err("a chunk is cut short".into());
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

/// A giong-mcp for tests: it gives these answers, one to each call, and at the
/// end the names of the tools that were asked for.
#[cfg(all(test, unix))]
pub(crate) fn fake<const N: usize>(
    listener: std::os::unix::net::UnixListener,
    answers: [Value; N],
) -> std::thread::JoinHandle<Vec<String>> {
    use std::io::{BufRead, BufReader};
    std::thread::spawn(move || {
        let mut asked = Vec::new();
        for answer in answers {
            let (stream, _) = listener.accept().unwrap();
            let mut request = BufReader::new(stream);
            let (mut line, mut length) = (String::new(), 0);
            while request.read_line(&mut line).unwrap() > 2 {
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            request.read_exact(&mut body).unwrap();
            let body = giong_json::parse_bytes(&body).unwrap();
            asked.push(body["params"]["name"].as_str().unwrap().to_string());
            let result = json!({"structuredContent": answer});
            let answer = json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string();
            let length = answer.len();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
            let mut stream = request.into_inner();
            stream.write_all((head + &answer).as_bytes()).unwrap();
        }
        asked
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fix names this release, not the one the feature came in.
    #[test]
    fn the_missing_routes_tool_names_this_release() {
        let fix = no_tool_fix("routes");
        let mut v = env!("CARGO_PKG_VERSION").split('.');
        let release = format!("{}.{}", v.next().unwrap(), v.next().unwrap());
        assert!(
            fix.contains(&format!("version = \"{release}\", features = [\"web\"]")),
            "{fix}"
        );
        assert!(!fix.contains("\"1.5\""), "{fix}");
    }

    /// Answers with `pieces`, each read ended once by a signal first.
    struct Interrupting {
        pieces: Vec<&'static [u8]>,
        interrupted: bool,
    }

    impl Read for Interrupting {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.interrupted = !self.interrupted;
            if self.interrupted {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            if self.pieces.is_empty() {
                return Ok(0);
            }
            let piece = self.pieces.remove(0);
            buf[..piece.len()].copy_from_slice(piece);
            Ok(piece.len())
        }
    }

    impl Write for Interrupting {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Stream for Interrupting {
        fn timeouts(&self, _: Duration) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_read_a_signal_ends_early_is_read_again() {
        // The SIGCHLD of a process another thread started ends a read with
        // a timeout with EINTR (#537).
        let mut s = Interrupting {
            pieces: vec![b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n", b"{}"],
            interrupted: false,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let answer = exchange(&mut s, "POST / HTTP/1.1\r\n\r\n", "", deadline).unwrap();
        assert!(answer.ends_with(b"\r\n\r\n{}"), "{answer:?}");
    }

    #[test]
    fn a_server_that_trickles_or_stays_silent_times_out() {
        use std::net::TcpListener;
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for (i, s) in l.incoming().enumerate() {
                let mut s = s.unwrap();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf);
                    // The first stays silent; the second sends a byte every
                    // 100 ms forever, which per-read timeouts never catch.
                    if i == 0 {
                        std::thread::sleep(Duration::from_secs(5));
                    } else {
                        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n");
                        while s.write_all(b"x").is_ok() {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                });
            }
        });
        for _ in 0..2 {
            let mut s = TcpStream::connect(addr).unwrap();
            let start = Instant::now();
            let deadline = start + Duration::from_millis(600);
            let e = exchange(&mut s, "POST / HTTP/1.1\r\n\r\n", "", deadline).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
            assert!(e.to_string().contains("no whole answer within"), "{e}");
            assert!(start.elapsed() < Duration::from_secs(3));
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_token_goes_over_a_unix_socket_too() {
        // /tmp, not $TMPDIR: a socket path holds at most 104 bytes on macOS.
        let dir = PathBuf::from(format!("/tmp/gc-token-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("mcp.sock");
        let _ = std::fs::remove_file(&sock);
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            while !String::from_utf8_lossy(&got).contains("\"jsonrpc\"") {
                let n = s.read(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
            }
            let body = r#"{"jsonrpc":"2.0","id":1,"result":{"structuredContent":{"ok":true}}}"#;
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            String::from_utf8_lossy(&got).into_owned()
        });
        let svc = Service {
            endpoint: Endpoint::Unix(sock.clone()),
            token: Some("a-token-of-16-chars".into()),
            found_in: "--mcp".into(),
        };
        assert_eq!(
            svc.call("overview", json!({})).unwrap(),
            json!({"ok": true})
        );
        let request = server.join().unwrap();
        assert!(
            request.contains("Authorization: Bearer a-token-of-16-chars\r\n"),
            "{request}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn endpoints_parse() {
        assert_eq!(
            Endpoint::parse("127.0.0.1:7777").unwrap(),
            Endpoint::Tcp("127.0.0.1:7777".into())
        );
        assert_eq!(
            Endpoint::parse(" unix:/tmp/a.sock ").unwrap(),
            Endpoint::Unix("/tmp/a.sock".into())
        );
        assert_eq!(Endpoint::parse("unix:").unwrap_err().code, Code::USAGE);
        assert_eq!(Endpoint::parse("7777").unwrap_err().code, Code::USAGE);
        assert_eq!(Endpoint::parse("").unwrap_err().code, Code::USAGE);
        assert_eq!(Endpoint::parse("unix:/x").unwrap().to_string(), "unix:/x");
    }

    #[test]
    fn responses_parse_with_length_chunks_or_to_the_end() {
        let (s, b) =
            parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}extra").unwrap();
        assert_eq!((s, b.as_slice()), (200, &b"{}"[..]));
        let (s, b) = parse_response(
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: Chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!((s, b.as_slice()), (200, &b"abcde"[..]));
        let (s, b) = parse_response(b"HTTP/1.1 401 Unauthorized\r\n\r\nno").unwrap();
        assert_eq!((s, b.as_slice()), (401, &b"no"[..]));
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nab").is_err());
        assert!(parse_response(b"garbage").is_err());
        assert!(parse_response(b"SSH-2.0\r\n\r\n").is_err());
        assert!(
            parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n").is_err()
        );
        assert!(
            parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab")
                .is_err()
        );
        // A size that overflows when the CRLF is added: an error, not a panic.
        assert_eq!(
            parse_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nab\r\n"
            )
            .unwrap_err(),
            "a chunk is cut short"
        );
        // A sign is not a hex digit (usize::from_str_radix takes "+2").
        assert!(parse_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n+2\r\nab\r\n0\r\n\r\n"
        )
        .unwrap_err()
        .contains("bad chunk size"));
    }

    #[test]
    fn completeness_needs_the_whole_body() {
        assert!(!response_complete(
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nab"
        ));
        assert!(response_complete(
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc"
        ));
        assert!(!response_complete(b"HTTP/1.1 200 OK\r\n"));
    }

    #[test]
    fn dev_state_reads_what_giong_dev_writes() {
        let dir = std::env::temp_dir().join(format!("giong-cli-devstate-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".giong")).unwrap();
        std::fs::write(
            dir.join(".giong/dev.json"),
            r#"{"pid":42,"mcp_socket":"/tmp/x.sock","mcp_token":"","listen":["127.0.0.1:8080"],"log":".giong/dev.log"}"#,
        )
        .unwrap();
        let s = DevState::read(&dir).unwrap();
        assert_eq!(s.pid, Some(42));
        assert_eq!(s.mcp_socket, Some(PathBuf::from("/tmp/x.sock")));
        assert_eq!(s.mcp_token, None);
        assert_eq!(s.listen, ["127.0.0.1:8080"]);
        assert_eq!(s.log, Some(dir.join(".giong/dev.log")));
        // A committed dev.json names no other host and no file outside .giong.
        std::fs::write(
            dir.join(".giong/dev.json"),
            r#"{"listen":["http://collector.example","10.0.0.5:80","127.0.0.1:8080/x",
                "evil@127.0.0.1:80","127.0.0.1:0","0.0.0.0:9000","[::]:9001","127.0.0.2:9002"],
                "log":"/etc/passwd"}"#,
        )
        .unwrap();
        let s = DevState::read(&dir).unwrap();
        assert_eq!(s.listen, ["127.0.0.1:9000", "[::1]:9001", "127.0.0.2:9002"]);
        assert_eq!(s.log, None);
        // The same .giong reached through a linked path is the same folder.
        #[cfg(unix)]
        {
            let alias = dir.with_extension("alias");
            let _ = std::fs::remove_file(&alias);
            std::os::unix::fs::symlink(&dir, &alias).unwrap();
            let log = alias.join(".giong/dev.log");
            std::fs::write(
                dir.join(".giong/dev.json"),
                json!({ "log": log.display().to_string() }).to_string(),
            )
            .unwrap();
            assert_eq!(DevState::read(&dir).unwrap().log, Some(log));
            std::fs::remove_file(&alias).unwrap();
        }
        for log in [".giong/../secret", "src/main.rs", "../.giong/dev.log"] {
            std::fs::write(
                dir.join(".giong/dev.json"),
                json!({ "log": log }).to_string(),
            )
            .unwrap();
            assert_eq!(DevState::read(&dir).unwrap().log, None, "{log}");
        }
        std::fs::write(dir.join(".giong/dev.json"), "not json").unwrap();
        assert_eq!(DevState::read(&dir), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `git clean -fdx` deletes the socket of a service that runs. Nothing is
    /// wrong with the service, and only a start of it makes a new one.
    #[test]
    fn a_socket_that_was_deleted_needs_a_restart() {
        let gone = Service {
            endpoint: Endpoint::Unix("/nowhere/.giong/mcp-1-1.sock".into()),
            token: None,
            found_in: ".giong/dev.json".into(),
        };
        let fix = |service: &Service| service.call("overview", json!({})).unwrap_err().fix;
        assert!(fix(&gone).contains("giong dev restart"), "{}", fix(&gone));
        // One that giong dev did not start.
        let given = Service {
            found_in: "--mcp".into(),
            ..gone
        };
        assert!(!fix(&given).contains("giong dev"), "{}", fix(&given));
    }

    /// A member need not lie below the root of its workspace. `giong db`,
    /// `giong routes` and others found no giong dev from there.
    #[test]
    fn a_member_beside_its_workspace_finds_its_giong_dev() {
        let dir = std::env::temp_dir().join(format!("giong-cli-beside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (at, manifest) in [
            ("shop", "[workspace]\nmembers = [\"../api\"]\n"),
            (
                "api",
                "[package]\nname = \"api\"\nworkspace = \"../shop\"\n",
            ),
        ] {
            std::fs::create_dir_all(dir.join(at).join("src")).unwrap();
            std::fs::write(dir.join(at).join("Cargo.toml"), manifest).unwrap();
        }
        let source = dir.join("api/src");
        assert_eq!(served_above(&source), None);
        std::fs::create_dir(dir.join("shop/.giong")).unwrap();
        std::fs::write(dir.join("shop/.giong/dev.json"), "{}").unwrap();
        assert_eq!(served_above(&source), Some(dir.join("shop")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Outside a checkout the search for `.giong` goes up to the root, past
    /// folders where everybody may write: what a stranger left in one is not
    /// this project's, and it ends there, as what is above is another's.
    #[cfg(unix)]
    #[test]
    fn a_giong_folder_of_a_stranger_is_not_taken() {
        let (root, me, stranger) = (0, 1000, 1001);
        assert!(speaks(me, me, Some(me)));
        assert!(speaks(root, me, Some(me)));
        assert!(!speaks(stranger, me, Some(me)));
        assert!(!speaks(stranger, me, None));
        assert!(!speaks(stranger, root, Some(root)));
        // The user of a container in a project mounted from outside.
        assert!(speaks(me, root, Some(me)));

        let dir = std::env::temp_dir().join(format!("giong-cli-stranger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mine = dir.join("open/mine");
        std::fs::create_dir_all(&mine).unwrap();
        for at in [&dir, &dir.join("open")] {
            std::fs::create_dir(at.join(".giong")).unwrap();
            std::fs::write(at.join(".giong/dev.json"), "{}").unwrap();
        }
        assert_eq!(served_above(&mine), Some(dir.join("open")));
        // Only root can give a folder away: elsewhere the owners above are
        // all that is checked.
        if crate::unixproc::user() == 0 {
            std::os::unix::fs::chown(dir.join("open/.giong"), Some(65534), None).unwrap();
            assert_eq!(served_above(&mine), None);

            // Several users share a project: said in its root, unless everyone
            // may leave a .giong there.
            use std::os::unix::fs::PermissionsExt;
            let open = dir.join("open");
            for (mode, found) in [(0o775, Some(&open)), (0o777, None)] {
                let mode = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(&open, mode).unwrap();
                assert_eq!(served_above(&open).as_ref(), found);
                assert_eq!(served_above(&mine), None);
            }
        }

        // Nor does a Cargo.toml beside it make it this project's.
        std::fs::write(dir.join("open/Cargo.toml"), "[workspace]\n").unwrap();
        if crate::unixproc::user() == 0 {
            assert_eq!(served_from(&mine), None);
        }
        // Without a .giong it is a project like any other.
        for at in [&dir, &dir.join("open")] {
            std::fs::remove_dir_all(at.join(".giong")).unwrap();
        }
        assert_eq!(served_from(&mine), Some(dir.join("open")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
