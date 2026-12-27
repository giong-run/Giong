//! Capability grants: limit what a piece of work may do to the world.
//! `unstable-grants`: not part of the 1.x API until it is stabilised.
//!
//! A [`Grant`] is the set of effects a piece of work may have: the hosts it
//! may connect to, the directories it may read or change, the programs it
//! may start, the addresses it may listen on, the secrets it may use and
//! where. Given to a [`Scope`](crate::task::Scope) with
//! [`Scope::grant`](crate::task::Scope::grant), it holds for everything the
//! scope runs: its body, its children, every task they start (with
//! [`spawn`](crate::spawn), a [`TaskGroup`](crate::task::TaskGroup),
//! [`Handle::spawn_on`](crate::Handle::spawn_on)), and every library they
//! call, since the check is made where giong itself resolves the name,
//! opens the socket or the file, or starts the process. An effect outside
//! the grant fails with [`GIONG-E0053`](crate::error::Code::GrantDenied)
//! before anything happens.
//!
//! ```no_run
//! use giong::grant::{Access, Grant};
//! use giong::task::Scope;
//!
//! # async fn tool() -> std::io::Result<()> { Ok(()) }
//! # async fn f() -> std::io::Result<()> {
//! let grant = Grant::builder("tool:weather")
//!     .connect("api.weather.example:443")
//!     .files("/srv/cache/weather", Access::ReadWrite)
//!     .build()?;
//! Scope::new().grant(grant).run(tool()).await?;
//! # Ok(())
//! # }
//! ```
//!
//! Scopes nest: a scope inside a granted scope can only narrow what the
//! outer one allows, because an effect must be allowed by every grant in
//! force. Without a grant, nothing is checked.
//!
//! What a grant does **not** cover, and why, is in
//! `docs/design/capability-grants.md`: code that bypasses giong (`std::net`,
//! a C library), memory the process can read anyway, and what a process it
//! allows does. Those are the job of the kernel layers of
//! [`sandbox`](crate::sandbox).
//!
//! # Names and addresses
//!
//! A rule names a host exactly (`"api.example.com:443"`), by suffix
//! (`"*.example.com:443"`, one or more labels, not the apex), or by address
//! (`"10.0.0.7:5432"`, [`GrantBuilder::connect_net`] for a range); `*` as
//! the port allows any port. A name is checked before it is resolved, as
//! the program wrote it. The addresses it resolves to are remembered, so a
//! library that resolves first and connects to each address after passes
//! the check for them. A name that resolves to a loopback, link-local
//! (`169.254.169.254`, the cloud metadata service), unspecified, broadcast
//! or multicast address is refused unless a rule names that address or the
//! host is `localhost`: DNS rebinding and server-side request forgery
//! cannot reach them through a granted name.
//!
//! # Files
//!
//! [`GrantBuilder::files`] grants a directory tree. The directory is made
//! canonical when the grant is built, and on Linux opened (`O_PATH`): an
//! open beneath it is made by the kernel beneath that descriptor without
//! following any symbolic link (`openat2` with `RESOLVE_BENEATH` and
//! `RESOLVE_NO_SYMLINKS`, as [`fs::Root`](crate::fs::Root) does), so a link
//! planted in the tree cannot lead out of it.
//!
//! # Secrets
//!
//! A [`Secret`] is bound to destinations by the code that builds the grant.
//! Work inside gets a [`SecretRef`] with [`secret`], never the bytes, and
//! [`SecretRef::reveal_to`] hands the bytes only to a write on a connection
//! that giong made, by name, to a destination the secret is bound to.
//!
//! # Journal
//!
//! Each decision is kept in a log of the last 1024 ([`decisions`]), with the
//! grant's label, the effect, the target and the verdict.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::future::Future;
use std::hash::BuildHasherDefault;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::SystemTime;

use crate::error::{raise, Code};

// ------------------------------------------------------------------ rules

/// How much of a directory tree [`GrantBuilder::files`] grants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Access {
    /// Opening files for reading and reading metadata.
    ReadOnly,
    /// Every operation by path: opening for writing, creating, removing,
    /// renaming, creating directories.
    ReadWrite,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HostPat {
    /// A host name, lower case, without a trailing dot.
    Exact(String),
    /// `.example.com` for `*.example.com`.
    Suffix(String),
}

#[derive(Clone, Debug)]
struct HostRule {
    host: HostPat,
    /// `None`: any port.
    port: Option<u16>,
}

#[derive(Clone, Copy, Debug)]
struct NetRule {
    net: IpAddr,
    prefix: u8,
    port: Option<u16>,
}

#[derive(Clone, Copy, Debug)]
struct ListenRule {
    ip: IpAddr,
    port: Option<u16>,
}

struct FileRule {
    dir: PathBuf,
    access: Access,
    /// The directory, opened with `O_PATH`, for opens beneath it.
    #[cfg(target_os = "linux")]
    fd: Arc<std::os::fd::OwnedFd>,
}

struct SecretRule {
    secret: Secret,
    to: Vec<HostRule>,
}

/// How many addresses a grant remembers granted names resolved to. When it
/// is full the set starts again empty: a library that resolves and then
/// connects by address may then see one refusal in a very busy grant, and
/// resolves again.
const RESOLVED_LIMIT: usize = 1024;

/// FNV-1a over an address's bytes: the resolution set is keyed by
/// addresses the program's own names resolved to, so it needs no
/// protection from chosen collisions, and SipHash costs more than the rest
/// of a check.
#[derive(Default)]
struct IpHasher(u64);

impl std::hash::Hasher for IpHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut h = if self.0 == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            self.0
        };
        for &b in bytes {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        self.0 = h;
    }
}

struct Rules {
    label: Arc<str>,
    audit: bool,
    /// The grant of a learning run (`GIONG_EFFECTS_LEARN`): in audit mode,
    /// and what it lets through is recorded as manifest lines.
    learn: bool,
    hosts: Vec<HostRule>,
    nets: Vec<NetRule>,
    unix: Vec<PathBuf>,
    listen: Vec<ListenRule>,
    files: Vec<FileRule>,
    programs: Vec<OsString>,
    secrets: Vec<SecretRule>,
    /// Address -> the host rules (indices into `hosts`) a name it was
    /// resolved from matched.
    resolved: Mutex<Resolved>,
    allowed: AtomicU64,
    refused: AtomicU64,
    audited: AtomicU64,
}

/// A set of effects a piece of work may have: see the [module
/// documentation](self). Made with [`Grant::builder`]; immutable, and cheap
/// to clone and to send to another worker.
#[derive(Clone)]
pub struct Grant {
    rules: Arc<Rules>,
}

impl Grant {
    /// Starts a grant. `label` names it in refusals and in the [journal]
    /// (`"tool:web_fetch"`, `"tenant:42"`).
    ///
    /// [journal]: decisions
    pub fn builder(label: impl Into<String>) -> GrantBuilder {
        GrantBuilder {
            label: label.into(),
            audit: false,
            learn: false,
            rules: Vec::new(),
        }
    }

    /// The label given to [`builder`](Self::builder).
    pub fn label(&self) -> &str {
        &self.rules.label
    }

    /// The grant every task of a learning run runs under: no rules, in
    /// audit mode, and recording what it lets through (see
    /// `sandbox::effects`).
    pub(crate) fn learner() -> Grant {
        let mut b = Grant::builder("learn").audit();
        b.learn = true;
        b.build().expect("a grant without rules builds")
    }

    /// `true` for a grant built with [`GrantBuilder::audit`].
    pub fn is_audit(&self) -> bool {
        self.rules.audit
    }

    /// How many effects this grant allowed, refused and let through in
    /// audit mode, since it was built (clones share the counts).
    pub fn stats(&self) -> GrantStats {
        let r = &self.rules;
        GrantStats {
            allowed: r.allowed.load(Ordering::Relaxed),
            refused: r.refused.load(Ordering::Relaxed),
            audited: r.audited.load(Ordering::Relaxed),
        }
    }
}

/// Every grant built and not yet dropped, for [`live`]. Building a grant
/// is rare next to the checks it makes, so a lock here costs nothing that
/// matters.
static LIVE: Mutex<Vec<std::sync::Weak<Rules>>> = Mutex::new(Vec::new());

/// The grants built in this process that something still holds (a scope
/// running under one, a task it spawned, a clone kept for later), oldest
/// first: for tools that show what a service's work may do, such as
/// giong-mcp's `grants`.
pub fn live() -> Vec<Grant> {
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    live.retain(|w| w.strong_count() > 0);
    live.iter()
        .filter_map(std::sync::Weak::upgrade)
        .map(|rules| Grant { rules })
        .collect()
}

impl Grant {
    /// The grant's rules, one line each, in the builder's terms:
    /// `connect api.example.com:443`, `connect_net 10.0.0.0/8 port 5432`,
    /// `files /srv/data read-only`, `secret KEY to api.example.com:443`.
    /// A secret's bytes are never shown.
    pub fn rules(&self) -> Vec<String> {
        fn port(p: Option<u16>) -> String {
            p.map_or_else(|| "*".to_owned(), |p| p.to_string())
        }
        fn host(h: &HostRule) -> String {
            let name = match &h.host {
                HostPat::Exact(n) => n.clone(),
                HostPat::Suffix(s) => format!("*{s}"),
            };
            if name.contains(':') {
                format!("[{name}]:{}", port(h.port))
            } else {
                format!("{name}:{}", port(h.port))
            }
        }
        let r = &self.rules;
        let mut out = Vec::new();
        out.extend(r.hosts.iter().map(|h| format!("connect {}", host(h))));
        out.extend(r.nets.iter().map(|n| match n.port {
            Some(p) => format!("connect_net {}/{} port {p}", n.net, n.prefix),
            None => format!("connect_net {}/{} any port", n.net, n.prefix),
        }));
        out.extend(r.unix.iter().map(|p| format!("unix {}", p.display())));
        out.extend(r.listen.iter().map(|l| match l.ip {
            IpAddr::V6(ip) => format!("listen [{ip}]:{}", port(l.port)),
            IpAddr::V4(ip) => format!("listen {ip}:{}", port(l.port)),
        }));
        out.extend(r.files.iter().map(|f| {
            let access = match f.access {
                Access::ReadOnly => "read-only",
                Access::ReadWrite => "read-write",
            };
            format!("files {} {access}", f.dir.display())
        }));
        out.extend(
            r.programs
                .iter()
                .map(|p| format!("run {}", p.to_string_lossy())),
        );
        for s in &r.secrets {
            for to in &s.to {
                out.push(format!("secret {} to {}", s.secret.name(), host(to)));
            }
        }
        out
    }

    /// Reads an effect manifest: one rule per line, in the words
    /// [`rules`](Self::rules) prints them (`connect api.example.com:443`,
    /// `connect_net 10.0.0.0/8 port 5432`, `connect_net fd00::/8 any port`,
    /// `unix /run/app.sock`, `listen 0.0.0.0:8080`,
    /// `files /srv/data read-write`, `run /usr/bin/convert`). `#` starts a
    /// comment; blank lines are skipped. The grant is labelled `"manifest"`.
    ///
    /// For [`Builder::effects`](crate::Builder::effects), and for the lines a
    /// learning run writes (`GIONG_EFFECTS_LEARN`). A `secret` line is
    /// refused, as a manifest does not hold a secret's bytes: build such a
    /// grant with [`GrantBuilder::secret`]. Fails with
    /// [`GIONG-E0004`](Code::InvalidConfig) naming the first line that is not
    /// valid, as [`GrantBuilder::build`] does (a directory must exist).
    ///
    /// ```no_run
    /// use giong::grant::Grant;
    ///
    /// # fn main() -> std::io::Result<()> {
    /// let manifest = Grant::parse(
    ///     "# the API service\n\
    ///      files /srv/data read-write\n\
    ///      listen 0.0.0.0:8080\n\
    ///      connect db.internal:5432\n",
    /// )?;
    /// assert_eq!(manifest.rules().len(), 3);
    /// # Ok(())
    /// # }
    /// ```
    pub fn parse(text: &str) -> io::Result<Grant> {
        let mut b = Grant::builder("manifest");
        for (i, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            b.rules.push(parse_line(line).map_err(|why| {
                raise(
                    Code::InvalidConfig,
                    format!(
                        "line {} of the effect manifest, {line:?}, is not a rule: {why}",
                        i + 1
                    ),
                    "write one rule per line, as Grant::rules prints them: connect host:port, \
                     connect_net 10.0.0.0/8 port 5432 (or any port), unix /path, listen \
                     0.0.0.0:8080, files /dir read-only (or read-write), run /path/to/program",
                )
            })?);
        }
        b.build()
    }
}

/// One line of a manifest (comment and blank lines already removed) as the
/// builder rule it names. The targets themselves are checked by `build`.
fn parse_line(line: &str) -> Result<Pending, &'static str> {
    let (word, rest) = line
        .split_once(char::is_whitespace)
        .map_or((line, ""), |(w, r)| (w, r.trim()));
    let one = |rest: &str| {
        if rest.is_empty() {
            Err("the rule needs what it allows after its first word")
        } else if rest.split_whitespace().nth(1).is_some() {
            Err("the rule takes one target, with no spaces")
        } else {
            Ok(rest.to_string())
        }
    };
    Ok(match word {
        "connect" => Pending::Connect(one(rest)?),
        "listen" => Pending::Listen(one(rest)?),
        "unix" if !rest.is_empty() => Pending::Unix(PathBuf::from(rest)),
        "run" if !rest.is_empty() => Pending::Run(OsString::from(rest)),
        "files" => {
            let (dir, access) = rest
                .rsplit_once(char::is_whitespace)
                .ok_or("write files /dir read-only, or files /dir read-write")?;
            let access = match access {
                "read-only" => Access::ReadOnly,
                "read-write" => Access::ReadWrite,
                _ => return Err("the access is read-only or read-write"),
            };
            Pending::Files(PathBuf::from(dir.trim_end()), access)
        }
        "connect_net" => {
            let mut words = rest.split_whitespace();
            let cidr = words
                .next()
                .ok_or("write connect_net 10.0.0.0/8 port 5432")?;
            let port = match (words.next(), words.next(), words.next()) {
                (Some("port"), Some(p), None) => Some(
                    p.parse::<u16>()
                        .map_err(|_| "the port is a number from 0 to 65535")?,
                ),
                (Some("any"), Some("port"), None) => None,
                _ => return Err("the range is followed by port N, or by any port"),
            };
            Pending::ConnectNet(cidr.to_string(), port)
        }
        "secret" => {
            return Err(
                "a manifest does not hold a secret's bytes: add the secret where the \
                        grant is built, with GrantBuilder::secret",
            )
        }
        "unix" | "run" => return Err("the rule needs a path after its first word"),
        _ => return Err("the first word is connect, connect_net, unix, listen, files or run"),
    })
}

/// What the kernel layers of [`sandbox::seal`](crate::sandbox::seal) can
/// enforce of a grant used as the process's effect manifest
/// ([`Builder::effects`](crate::Builder::effects)).
#[cfg(target_os = "linux")]
pub(crate) struct KernelRules {
    /// Each granted directory (opened `O_PATH`) and what it allows.
    pub(crate) dirs: Vec<(Arc<std::os::fd::OwnedFd>, Access, PathBuf)>,
    /// The TCP ports listening may bind, or `None` when a rule allows any.
    pub(crate) bind_ports: Option<Vec<u16>>,
    /// The TCP ports connecting may reach, or `None` when a rule allows any
    /// (Landlock matches a port, not "every port").
    pub(crate) connect_ports: Option<Vec<u16>>,
    /// Every address connecting may reach, as ranges and ports (`None`:
    /// any port), or `None` when a rule names a host, whose addresses are
    /// not known in advance.
    pub(crate) connect_nets: Option<Vec<(IpAddr, u8, Option<u16>)>>,
}

impl Grant {
    /// The rules the kernel can enforce at the seal.
    #[cfg(target_os = "linux")]
    pub(crate) fn kernel_rules(&self) -> KernelRules {
        fn ports(list: impl Iterator<Item = Option<u16>>) -> Option<Vec<u16>> {
            let mut out = Vec::new();
            for p in list {
                out.push(p?);
            }
            out.sort_unstable();
            out.dedup();
            Some(out)
        }
        let r = &self.rules;
        KernelRules {
            dirs: r
                .files
                .iter()
                .map(|f| (f.fd.clone(), f.access, f.dir.clone()))
                .collect(),
            bind_ports: ports(r.listen.iter().map(|l| l.port)),
            connect_ports: ports(
                r.hosts
                    .iter()
                    .map(|h| h.port)
                    .chain(r.nets.iter().map(|n| n.port))
                    .chain(r.secrets.iter().flat_map(|s| s.to.iter().map(|h| h.port))),
            ),
            connect_nets: (r.hosts.is_empty() && r.secrets.is_empty())
                .then(|| r.nets.iter().map(|n| (n.net, n.prefix, n.port)).collect()),
        }
    }

    /// The widest access any directory of the grant allows.
    pub(crate) fn widest_files(&self) -> Option<Access> {
        self.rules.files.iter().map(|f| f.access).max()
    }

    /// `path` (made absolute against the current directory, `.` and `..`
    /// removed by their names) is a granted directory or beneath one that
    /// allows `access`. A lexical check, for giong's own refusals before the
    /// seal; the kernel checks the real path after it.
    pub(crate) fn dir_allows(&self, path: &Path, access: Access) -> bool {
        let Ok(path) = normalize(path) else {
            return false;
        };
        self.rules
            .files
            .iter()
            .any(|f| f.access >= access && path.starts_with(&f.dir))
    }

    /// The same grant: built once, cloned since.
    pub(crate) fn same(&self, other: &Grant) -> bool {
        Arc::ptr_eq(&self.rules, &other.rules)
    }
}

/// What a grant decided so far: see [`Grant::stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct GrantStats {
    /// Effects every grant in force allowed, counted on the innermost one.
    pub allowed: u64,
    /// Effects this grant refused.
    pub refused: u64,
    /// Effects this grant, in audit mode, would have refused.
    pub audited: u64,
}

impl fmt::Debug for Grant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = &self.rules;
        f.debug_struct("Grant")
            .field("label", &r.label)
            .field("audit", &r.audit)
            .field("hosts", &r.hosts)
            .field("nets", &r.nets)
            .field("unix", &r.unix)
            .field("listen", &r.listen)
            .field(
                "files",
                &r.files
                    .iter()
                    .map(|f| (&f.dir, f.access))
                    .collect::<Vec<_>>(),
            )
            .field("programs", &r.programs)
            .field(
                "secrets",
                &r.secrets
                    .iter()
                    .map(|s| s.secret.name())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

enum Pending {
    Connect(String),
    ConnectNet(String, Option<u16>),
    Unix(PathBuf),
    Listen(String),
    Files(PathBuf, Access),
    Run(OsString),
    Secret(Secret, String),
}

/// Builds a [`Grant`]: each method adds what it names, and
/// [`build`](Self::build) checks every rule at once.
#[must_use = "a grant builder does nothing until it is built"]
pub struct GrantBuilder {
    label: String,
    audit: bool,
    learn: bool,
    rules: Vec<Pending>,
}

impl GrantBuilder {
    /// Allows resolving and connecting to `target` (TCP, and UDP datagrams):
    /// `"host:port"`, `"*.suffix:port"`, `"host:*"`, `"10.0.0.7:5432"` or
    /// `"[::1]:443"`.
    pub fn connect(mut self, target: &str) -> Self {
        self.rules.push(Pending::Connect(target.to_string()));
        self
    }

    /// Allows connecting to every address of the range `cidr`
    /// (`"10.0.0.0/8"`, `"fd00::/8"`), on `port`, or on any port for `None`.
    pub fn connect_net(mut self, cidr: &str, port: Option<u16>) -> Self {
        self.rules.push(Pending::ConnectNet(cidr.to_string(), port));
        self
    }

    /// Allows connecting to the Unix socket at `path`.
    pub fn unix(mut self, path: impl AsRef<Path>) -> Self {
        self.rules.push(Pending::Unix(path.as_ref().to_path_buf()));
        self
    }

    /// Allows listening on `local`: binding a TCP listener, or a UDP socket
    /// to a port other than 0 (a UDP socket bound to port 0 only sends and
    /// needs no rule). `"127.0.0.1:8080"`, `"[::]:*"`.
    pub fn listen(mut self, local: &str) -> Self {
        self.rules.push(Pending::Listen(local.to_string()));
        self
    }

    /// Allows the operations by path that `access` names beneath the
    /// directory `dir`. `dir` must exist when the grant is built.
    pub fn files(mut self, dir: impl AsRef<Path>, access: Access) -> Self {
        self.rules
            .push(Pending::Files(dir.as_ref().to_path_buf(), access));
        self
    }

    /// Allows starting `program` with [`process::Command`]: compared with the
    /// program given to `Command::new` as written (`"git"` and
    /// `"/usr/bin/git"` are different rules). A started process does what
    /// its own code does; the grant does not follow it.
    ///
    /// [`process::Command`]: https://docs.rs/giong/latest/giong/process/struct.Command.html
    pub fn run(mut self, program: impl AsRef<OsStr>) -> Self {
        self.rules
            .push(Pending::Run(program.as_ref().to_os_string()));
        self
    }

    /// Lets the work use `secret` (by [`secret`] and
    /// its name) on connections to `to` (`"host:port"`, `"*.suffix:port"`).
    /// Several calls bind it to several destinations.
    pub fn secret(mut self, secret: &Secret, to: &str) -> Self {
        self.rules
            .push(Pending::Secret(secret.clone(), to.to_string()));
        self
    }

    /// Refuses nothing: each effect the grant would refuse is allowed,
    /// logged in the [journal](decisions) as audited, and said once on stderr
    /// as a JSON line. To find the rules a piece of work needs.
    pub fn audit(mut self) -> Self {
        self.audit = true;
        self
    }

    /// The grant, or [`GIONG-E0004`](Code::InvalidConfig) naming the first
    /// rule that is not valid (a malformed target, a directory that does not
    /// exist).
    pub fn build(self) -> io::Result<Grant> {
        let mut r = Rules {
            label: Arc::from(self.label),
            audit: self.audit,
            learn: self.learn,
            hosts: Vec::new(),
            nets: Vec::new(),
            unix: Vec::new(),
            listen: Vec::new(),
            files: Vec::new(),
            programs: Vec::new(),
            secrets: Vec::new(),
            resolved: Mutex::new(HashMap::default()),
            allowed: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            audited: AtomicU64::new(0),
        };
        for rule in self.rules {
            match rule {
                Pending::Connect(t) => match parse_target(&t)? {
                    Target::Host(host) => r.hosts.push(host),
                    Target::Addr(ip, port) => r.nets.push(NetRule {
                        net: ip,
                        prefix: full_prefix(ip),
                        port,
                    }),
                },
                Pending::ConnectNet(cidr, port) => {
                    let (net, prefix) = parse_cidr(&cidr)?;
                    r.nets.push(NetRule { net, prefix, port });
                }
                Pending::Unix(p) => r.unix.push(normalize(&p)?),
                Pending::Listen(t) => match parse_target(&t)? {
                    Target::Addr(ip, port) => r.listen.push(ListenRule { ip, port }),
                    Target::Host(_) => {
                        return Err(invalid(
                            &t,
                            "a listening address is an IP address and a port",
                        ))
                    }
                },
                Pending::Files(dir, access) => r.files.push(file_rule(&dir, access)?),
                Pending::Run(p) => r.programs.push(p),
                Pending::Secret(secret, to) => {
                    let host = match parse_target(&to)? {
                        Target::Host(h) => h,
                        Target::Addr(..) => {
                            return Err(invalid(
                                &to,
                                "a secret is bound to a host name, which the connection's \
                                 certificate is checked against, not to an address",
                            ))
                        }
                    };
                    match r
                        .secrets
                        .iter_mut()
                        .find(|s| Arc::ptr_eq(&s.secret.inner, &secret.inner))
                    {
                        Some(s) => s.to.push(host),
                        None => r.secrets.push(SecretRule {
                            secret,
                            to: vec![host],
                        }),
                    }
                }
            }
        }
        let rules = Arc::new(r);
        let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        live.retain(|w| w.strong_count() > 0);
        live.push(Arc::downgrade(&rules));
        Ok(Grant { rules })
    }
}

fn invalid(rule: &str, why: &str) -> io::Error {
    raise(
        Code::InvalidConfig,
        format!("the grant rule {rule:?} is not valid: {why}"),
        "write targets as \"host:port\", \"*.example.com:443\", \"host:*\", \"10.0.0.7:5432\" or \
         \"[::1]:443\", ranges as \"10.0.0.0/8\", and give directories that exist",
    )
}

enum Target {
    Host(HostRule),
    Addr(IpAddr, Option<u16>),
}

fn parse_port(s: &str, rule: &str) -> io::Result<Option<u16>> {
    if s == "*" {
        return Ok(None);
    }
    s.parse::<u16>()
        .map(Some)
        .map_err(|_| invalid(rule, "the port is not a number from 0 to 65535 or *"))
}

fn parse_target(t: &str) -> io::Result<Target> {
    let (host, port) = if let Some(rest) = t.strip_prefix('[') {
        let (ip, port) = rest
            .split_once("]:")
            .ok_or_else(|| invalid(t, "an IPv6 address is written [address]:port"))?;
        (ip, port)
    } else {
        t.rsplit_once(':')
            .ok_or_else(|| invalid(t, "it has no port (write host:port, or host:* for any)"))?
    };
    let port = parse_port(port, t)?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(Target::Addr(ip, port));
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let (pat, name) = match host.strip_prefix("*.") {
        Some(rest) => (HostPat::Suffix(format!(".{rest}")), rest),
        None => (HostPat::Exact(host.clone()), host.as_str()),
    };
    let valid = !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        });
    if !valid {
        return Err(invalid(t, "the host is not a valid host name"));
    }
    Ok(Target::Host(HostRule { host: pat, port }))
}

fn full_prefix(ip: IpAddr) -> u8 {
    match ip {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    }
}

fn parse_cidr(s: &str) -> io::Result<(IpAddr, u8)> {
    let (ip, prefix) = match s.split_once('/') {
        Some((ip, p)) => (ip, Some(p)),
        None => (s, None),
    };
    let ip: IpAddr = ip
        .parse()
        .map_err(|_| invalid(s, "the range does not start with an IP address"))?;
    let max = full_prefix(ip);
    let prefix = match prefix {
        None => max,
        Some(p) => p
            .parse::<u8>()
            .ok()
            .filter(|p| *p <= max)
            .ok_or_else(|| invalid(s, "the prefix length is not valid for the address"))?,
    };
    Ok((ip, prefix))
}

#[inline]
fn in_net(ip: IpAddr, net: IpAddr, prefix: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            u32::from(a) & mask == u32::from(n) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(n)) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            u128::from(a) & mask == u128::from(n) & mask
        }
        (IpAddr::V6(a), IpAddr::V4(_)) => match a.to_ipv4_mapped() {
            Some(a) => in_net(IpAddr::V4(a), net, prefix),
            None => false,
        },
        (IpAddr::V4(_), IpAddr::V6(_)) => false,
    }
}

/// `path` made absolute against the current directory and without `.` and
/// `..` components (lexically).
fn normalize(path: &Path) -> io::Result<PathBuf> {
    let joined;
    let path = if path.is_absolute() {
        path
    } else {
        joined = std::env::current_dir()?.join(path);
        &joined
    };
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

fn file_rule(dir: &Path, access: Access) -> io::Result<FileRule> {
    let canonical = std::fs::canonicalize(dir).map_err(|e| {
        invalid(
            &dir.to_string_lossy(),
            &format!("the directory cannot be opened ({e})"),
        )
    })?;
    #[cfg(target_os = "linux")]
    let fd = {
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(canonical.as_os_str().as_bytes())
            .map_err(|_| invalid(&dir.to_string_lossy(), "the path contains a NUL byte"))?;
        // SAFETY: `c` is a valid C string; the descriptor returned is ours.
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let e = io::Error::last_os_error();
            return Err(invalid(
                &dir.to_string_lossy(),
                &format!("the directory cannot be opened ({e})"),
            ));
        }
        // SAFETY: `fd` was just opened and is owned by nothing else.
        Arc::new(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    };
    Ok(FileRule {
        dir: canonical,
        access,
        #[cfg(target_os = "linux")]
        fd,
    })
}

// ---------------------------------------------------------------- secrets

struct SecretInner {
    name: String,
    bytes: Box<[u8]>,
}

impl Drop for SecretInner {
    fn drop(&mut self) {
        for b in self.bytes.iter_mut() {
            // SAFETY: `b` is a valid, aligned byte of the box; a volatile
            // write keeps the compiler from dropping the zeroing as dead.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

/// A credential (an API key, a password) that work under a grant may use
/// without seeing it: see the [module documentation](self#secrets).
///
/// Its bytes are zeroed when the last clone is dropped; `Debug` shows only
/// its name.
#[derive(Clone)]
pub struct Secret {
    inner: Arc<SecretInner>,
}

impl Secret {
    /// A secret named `name` (the name work asks for it by, with
    /// [`secret`]).
    pub fn new(name: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            inner: Arc::new(SecretInner {
                name: name.into(),
                bytes: bytes.into().into_boxed_slice(),
            }),
        }
    }

    /// Its name.
    pub fn name(&self) -> &str {
        &self.inner.name
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Secret")
            .field("name", &self.inner.name)
            .finish_non_exhaustive()
    }
}

/// Where a connection made by giong goes: the host name and port it was
/// connected to by name, inside a grant. Only giong makes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    host: Box<str>,
    port: u16,
}

impl Peer {
    pub(crate) fn new(host: &str, port: u16) -> Self {
        Self {
            host: clean_host(host).into_boxed_str(),
            port,
        }
    }

    /// The host name, lower case, without a trailing dot.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The port.
    pub fn port(&self) -> u16 {
        self.port
    }
}

/// A connection that can say where it goes, for [`SecretRef::reveal_to`].
/// giong's [`TcpStream`](crate::net::TcpStream) implements it; a protocol
/// over one (TLS, an HTTP client connection, a database client) implements
/// it by returning its stream's [`Peer`].
pub trait Destination {
    /// Where the connection goes, if giong connected it by name inside a
    /// grant.
    fn peer(&self) -> Option<&Peer>;
}

/// A handle to a [`Secret`] the grants in force let the work use: see
/// [`secret`] and [`reveal_to`](Self::reveal_to).
#[derive(Clone)]
pub struct SecretRef {
    secret: Secret,
    chain: Arc<Node>,
}

impl SecretRef {
    /// The secret's name.
    pub fn name(&self) -> &str {
        self.secret.name()
    }

    /// Calls `f` with the secret's bytes, to write them into `conn`, when
    /// every grant that was in force at [`secret`] binds the secret to
    /// `conn`'s destination; otherwise
    /// [`GIONG-E0054`](Code::SecretDenied), and `f` is not called.
    ///
    /// The guarantee is about where the program sends the secret: a request
    /// steered to another host cannot carry it. Code that copies the bytes
    /// out of `f` keeps them; do not.
    pub fn reveal_to<D, R>(&self, conn: &D, f: impl FnOnce(&[u8]) -> R) -> io::Result<R>
    where
        D: Destination + ?Sized,
    {
        let name = self.secret.name();
        let Some(peer) = conn.peer() else {
            log(&self.chain.grant, "reveal secret", name, Verdict::Refused);
            return Err(raise(
                Code::SecretDenied,
                format!(
                    "the secret {name:?} was not revealed: the connection was not made by giong \
                     by host name inside a grant, so where it goes is not known"
                ),
                "connect with TcpStream::connect(\"host:port\") (or a giong client) inside the \
                 granted scope, and pass that connection",
            ));
        };
        let mut node = Some(&*self.chain);
        while let Some(n) = node {
            let bound = n.grant.rules.secrets.iter().any(|s| {
                Arc::ptr_eq(&s.secret.inner, &self.secret.inner)
                    && s.to
                        .iter()
                        .any(|h| host_matches(h, &peer.host, Some(peer.port)))
            });
            if !bound {
                let target = format!("{name} to {}:{}", peer.host, peer.port);
                if n.grant.rules.audit {
                    log(&n.grant, "reveal secret", &target, Verdict::Audited);
                } else {
                    log(&n.grant, "reveal secret", &target, Verdict::Refused);
                    return Err(raise(
                        Code::SecretDenied,
                        format!(
                            "grant {:?} does not let the secret {name:?} go to {}:{}",
                            n.grant.label(),
                            peer.host,
                            peer.port
                        ),
                        format!(
                            "if this destination should get it, bind it: \
                             .secret(&{name}, \"{}:{}\") on the grant; if not, find what \
                             sent the request there",
                            peer.host, peer.port
                        ),
                    ));
                }
            }
            node = n.parent.as_deref();
        }
        self.chain
            .grant
            .rules
            .allowed
            .fetch_add(1, Ordering::Relaxed);
        Ok(f(&self.secret.inner.bytes))
    }
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretRef")
            .field("name", &self.secret.name())
            .finish_non_exhaustive()
    }
}

/// A handle to the secret named `name`, which every grant in force must
/// let the work use; [`GIONG-E0054`](Code::SecretDenied) otherwise, or
/// outside any grant (secrets exist only in grants).
pub fn secret(name: &str) -> io::Result<SecretRef> {
    let Some(chain) = current_node() else {
        return Err(raise(
            Code::SecretDenied,
            format!("the secret {name:?} was asked for outside any grant"),
            "secrets are given to work through a grant: build one with \
             Grant::builder(..).secret(&secret, \"host:port\") and run the work in \
             Scope::new().grant(grant)",
        ));
    };
    let mut found = None;
    let mut node = Some(&*chain);
    while let Some(n) = node {
        match n
            .grant
            .rules
            .secrets
            .iter()
            .find(|s| s.secret.name() == name)
        {
            Some(s) => {
                found.get_or_insert_with(|| s.secret.clone());
            }
            None if n.grant.rules.audit => log(&n.grant, "use secret", name, Verdict::Audited),
            None => {
                log(&n.grant, "use secret", name, Verdict::Refused);
                return Err(raise(
                    Code::SecretDenied,
                    format!("grant {:?} has no secret named {name:?}", n.grant.label()),
                    format!(
                        "add it where the grant is built: .secret(&{name}, \"host:port\"); \
                         a grant inside another can only use the secrets both have"
                    ),
                ));
            }
        }
        node = n.parent.as_deref();
    }
    match found {
        Some(secret) => Ok(SecretRef { secret, chain }),
        None => Err(raise(
            Code::SecretDenied,
            format!("no grant in force has a secret named {name:?}"),
            "add it where the grant is built: .secret(&secret, \"host:port\")",
        )),
    }
}

// ---------------------------------------------------------------- context

/// One grant of the chain in force, innermost first.
pub(crate) struct Node {
    grant: Grant,
    parent: Option<Arc<Node>>,
}

impl Node {
    /// `grant` alone, whatever is in force now.
    pub(crate) fn push_root(grant: Grant) -> Arc<Node> {
        Arc::new(Node {
            grant,
            parent: None,
        })
    }

    /// `grant` on top of the chain in force now.
    pub(crate) fn push(grant: Grant) -> Arc<Node> {
        Arc::new(Node {
            grant,
            parent: current_node(),
        })
    }
}

thread_local! {
    /// The innermost grant in force on this thread: an `Arc<Node>` held by
    /// the poll that set it (see `enter`), or null.
    static CURRENT: std::cell::Cell<*const Node> = const { std::cell::Cell::new(std::ptr::null()) };
}

/// `true` when a grant is in force: the one test every checked operation
/// makes when no grant is.
#[inline]
pub(crate) fn active() -> bool {
    CURRENT.try_with(|c| !c.get().is_null()).unwrap_or(false)
}

/// The chain in force, owned.
pub(crate) fn current_node() -> Option<Arc<Node>> {
    let ptr = CURRENT.try_with(|c| c.get()).unwrap_or(std::ptr::null());
    if ptr.is_null() {
        return None;
    }
    // SAFETY: a non-null pointer was set by `enter` from an `Arc<Node>`
    // that the guard's owner keeps alive until the guard puts the old value
    // back, which happens before that owner can drop it.
    unsafe {
        Arc::increment_strong_count(ptr);
        Some(Arc::from_raw(ptr))
    }
}

/// Runs `f` with the chain in force, borrowed, or returns `None` when there
/// is none.
#[inline]
fn with_chain<R>(f: impl FnOnce(&Node) -> R) -> Option<R> {
    let ptr = CURRENT.try_with(|c| c.get()).unwrap_or(std::ptr::null());
    if ptr.is_null() {
        return None;
    }
    // SAFETY: as in `current_node`: the node is kept alive by the poll that
    // set it, which is still running further up this thread's stack.
    Some(f(unsafe { &*ptr }))
}

/// Puts the previous grant back when dropped.
pub(crate) struct Entered {
    prev: *const Node,
}

impl Drop for Entered {
    fn drop(&mut self) {
        let _ = CURRENT.try_with(|c| c.set(self.prev));
    }
}

/// Makes `node` the chain in force until the guard drops. `node` must
/// outlive the guard.
pub(crate) fn enter(node: &Arc<Node>) -> Entered {
    Entered {
        prev: CURRENT.with(|c| c.replace(Arc::as_ptr(node))),
    }
}

/// Clears the chain until the guard drops: for giong's own work done on
/// behalf of an effect already checked (the resolver's queries).
pub(crate) fn suspend() -> Entered {
    Entered {
        prev: CURRENT
            .try_with(|c| c.replace(std::ptr::null()))
            .unwrap_or(std::ptr::null()),
    }
}

/// A future polled with no grant in force: giong's own work on behalf of
/// an effect already checked.
pub(crate) struct Suspended<F>(pub(crate) F);

impl<F: Future> Future for Suspended<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let _out = suspend();
        // SAFETY: the field is structurally pinned and never moved.
        unsafe { self.map_unchecked_mut(|s| &mut s.0) }.poll(cx)
    }
}

/// A future polled with `node` in force, when there is one: a runtime's
/// main future in a learning run.
pub(crate) struct InForce<F> {
    pub(crate) node: Option<Arc<Node>>,
    pub(crate) fut: F,
}

impl<F: Future> Future for InForce<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        // SAFETY: `fut` is structurally pinned and never moved; `node` is
        // not pinned and only read.
        let this = unsafe { self.get_unchecked_mut() };
        let _in = this.node.as_ref().map(enter);
        // SAFETY: as above.
        unsafe { Pin::new_unchecked(&mut this.fut) }.poll(cx)
    }
}

/// The innermost grant in force, if any.
pub fn current() -> Option<Grant> {
    current_node().map(|n| n.grant.clone())
}

// ----------------------------------------------------------------- checks

/// An effect giong checks against the grants in force. Companion crates
/// and libraries with effects of their own pass theirs to [`check`].
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum Effect<'a> {
    /// Resolving `host`, to connect on `port` if known.
    Resolve {
        /// The name as the program wrote it.
        host: &'a str,
        /// The port the connection will use, if known.
        port: Option<u16>,
    },
    /// Connecting or sending to an address.
    ConnectAddr(SocketAddr),
    /// Connecting to a Unix socket.
    ConnectUnix(&'a Path),
    /// Listening on a local address.
    Listen(SocketAddr),
    /// An operation by path.
    Path {
        /// The path, as given.
        path: &'a Path,
        /// `true` for an operation that changes something.
        write: bool,
        /// What the operation is, for messages (`"open for writing"`).
        what: &'static str,
    },
    /// Starting a program.
    Run(&'a OsStr),
}

impl Effect<'_> {
    fn kind(&self) -> &'static str {
        match self {
            Effect::Resolve { .. } => "resolve",
            Effect::ConnectAddr(_) => "connect to",
            Effect::ConnectUnix(_) => "connect to",
            Effect::Listen(_) => "listen on",
            Effect::Path { what, .. } => what,
            Effect::Run(_) => "run",
        }
    }

    fn target(&self) -> String {
        match self {
            Effect::Resolve {
                host,
                port: Some(p),
            } => format!("{host}:{p}"),
            Effect::Resolve { host, port: None } => (*host).to_string(),
            Effect::ConnectAddr(a) | Effect::Listen(a) => a.to_string(),
            Effect::ConnectUnix(p) | Effect::Path { path: p, .. } => p.display().to_string(),
            Effect::Run(p) => p.to_string_lossy().into_owned(),
        }
    }
}

/// Checks `effect` against every grant in force: `Ok` when each allows it
/// (or there is none), [`GIONG-E0053`](Code::GrantDenied) naming the grant
/// and the rule that would allow it otherwise. A refusal, and an effect a
/// grant in audit mode lets through, go to the [journal](decisions); an
/// allowed effect is counted ([`Grant::stats`]).
#[inline]
pub fn check(effect: &Effect<'_>) -> io::Result<()> {
    if !active() {
        return Ok(());
    }
    check_slow(effect)
}

/// [`check`] of a connect to (or a datagram sent to) `addr`: the same
/// decision, in a function of its own, which costs a fraction of the
/// general one (that one loads what every kind of effect needs first).
#[inline]
pub(crate) fn check_connect(addr: SocketAddr) -> io::Result<()> {
    if !active() {
        return Ok(());
    }
    check_connect_slow(addr)
}

#[inline(never)]
fn check_connect_slow(addr: SocketAddr) -> io::Result<()> {
    with_chain(|chain| {
        let mut node = Some(chain);
        while let Some(n) = node {
            let r = &n.grant.rules;
            if !net_allows(r, addr) && !resolved_allows(r, addr) {
                refused(&n.grant, &Effect::ConnectAddr(addr))?;
            }
            node = n.parent.as_deref();
        }
        chain.grant.rules.allowed.fetch_add(1, Ordering::Relaxed);
        Ok(())
    })
    .unwrap_or(Ok(()))
}

#[inline(never)]
fn check_slow(effect: &Effect<'_>) -> io::Result<()> {
    with_chain(|chain| decide(chain, effect, |r| allows(r, effect))).unwrap_or(Ok(()))
}

/// Runs `allowed` on every grant of `chain`, innermost first: the first
/// one (not in audit mode) that refuses ends it with `GIONG-E0053`.
fn decide(chain: &Node, effect: &Effect<'_>, allowed: impl Fn(&Rules) -> bool) -> io::Result<()> {
    let mut node = Some(chain);
    while let Some(n) = node {
        if !allowed(&n.grant.rules) {
            refused(&n.grant, effect)?;
        }
        node = n.parent.as_deref();
    }
    chain.grant.rules.allowed.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// A refusal by `grant`: an error, or, in audit mode, a journal entry and
/// `Ok`.
#[cold]
#[inline(never)]
fn refused(grant: &Grant, effect: &Effect<'_>) -> io::Result<()> {
    if grant.rules.learn {
        grant.rules.audited.fetch_add(1, Ordering::Relaxed);
        crate::sandbox::effects::learned(effect);
        return Ok(());
    }
    let target = effect.target();
    if grant.rules.audit {
        grant.rules.audited.fetch_add(1, Ordering::Relaxed);
        log(grant, effect.kind(), &target, Verdict::Audited);
        return Ok(());
    }
    grant.rules.refused.fetch_add(1, Ordering::Relaxed);
    log(grant, effect.kind(), &target, Verdict::Refused);
    Err(denied(grant, effect, &target))
}

fn port_ok(rule: Option<u16>, port: Option<u16>) -> bool {
    match (rule, port) {
        (None, _) => true,
        (Some(r), Some(p)) => r == p,
        // A resolution without a port: any rule for the host allows it.
        (Some(_), None) => true,
    }
}

/// `host` lower case and without a trailing dot is `name`.
fn name_eq(host: &str, name: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    // Names are almost always written in lower case already: compare the
    // bytes first, which is one `memcmp`.
    host.len() == name.len() && (host == name || host.eq_ignore_ascii_case(name))
}

/// `host` (any case, with or without a trailing dot) ends with `suffix`
/// (lower case, starting with a dot) and has at least one label before it.
fn suffix_eq(host: &str, suffix: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    host.len() > suffix.len() && host.is_char_boundary(host.len() - suffix.len()) && {
        let end = &host[host.len() - suffix.len()..];
        end == suffix || end.eq_ignore_ascii_case(suffix)
    }
}

fn host_matches(rule: &HostRule, host: &str, port: Option<u16>) -> bool {
    let ok = match &rule.host {
        HostPat::Exact(h) => name_eq(host, h),
        HostPat::Suffix(s) => suffix_eq(host, s),
    };
    ok && port_ok(rule.port, port)
}

/// `host` as an IP address, if it is one. Names are told apart first by
/// their characters, so that the usual case (a name) skips the parser.
fn ip_literal(host: &str) -> Option<IpAddr> {
    // Most names end with a letter no address can end with (g to z): the
    // usual case needs no scan.
    if host
        .as_bytes()
        .last()
        .is_some_and(|&c| c.to_ascii_lowercase() > b'f' && c.is_ascii_alphabetic())
    {
        return None;
    }
    let looks_like_ip = host.contains(':') || host.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    if looks_like_ip {
        host.parse().ok()
    } else {
        None
    }
}

/// `host` without IPv6 brackets.
fn unbracket(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

fn clean_host(host: &str) -> String {
    unbracket(host).trim_end_matches('.').to_ascii_lowercase()
}

fn net_allows(r: &Rules, addr: SocketAddr) -> bool {
    r.nets
        .iter()
        .any(|n| in_net(addr.ip(), n.net, n.prefix) && port_ok(n.port, Some(addr.port())))
}

/// `addr` is one a name of `r`'s host rules resolved to (its resolution
/// set), with a port the rule allows.
fn resolved_allows(r: &Rules, addr: SocketAddr) -> bool {
    if r.hosts.is_empty() {
        return false;
    }
    let resolved = r.resolved.lock().unwrap_or_else(|e| e.into_inner());
    resolved.get(&canonical_ip(addr.ip())).is_some_and(|rules| {
        rules
            .iter()
            .any(|&i| port_ok(r.hosts[i as usize].port, Some(addr.port())))
    })
}

fn allows(r: &Rules, effect: &Effect<'_>) -> bool {
    match *effect {
        Effect::Resolve { host, port } => {
            let host = unbracket(host);
            if let Some(ip) = ip_literal(host) {
                return match port {
                    Some(p) => net_allows(r, SocketAddr::new(ip, p)),
                    None => r.nets.iter().any(|n| in_net(ip, n.net, n.prefix)),
                };
            }
            r.hosts.iter().any(|h| host_matches(h, host, port))
        }
        Effect::ConnectAddr(addr) => net_allows(r, addr) || resolved_allows(r, addr),
        Effect::ConnectUnix(path) => match lexical(path) {
            Ok(p) => r.unix.iter().any(|u| *u == *p),
            Err(_) => false,
        },
        Effect::Listen(addr) => r.listen.iter().any(|l| {
            canonical_ip(l.ip) == canonical_ip(addr.ip()) && port_ok(l.port, Some(addr.port()))
        }),
        Effect::Path { path, write, .. } => match lexical(path) {
            Ok(p) => file_rule_for(r, &p, write).is_some(),
            Err(_) => false,
        },
        Effect::Run(program) => r.programs.iter().any(|p| p == program),
    }
}

/// An IPv4-mapped IPv6 address as the IPv4 address.
fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

/// `path` absolute and without `.`, `..`, empty components or a trailing
/// slash: borrowed when it already is (the usual case, which then neither
/// allocates nor walks `Path::components`, which costs hundreds of
/// instructions per component), made so otherwise.
fn lexical(path: &Path) -> io::Result<Cow<'_, Path>> {
    if is_plain(path) {
        Ok(Cow::Borrowed(path))
    } else {
        normalize(path).map(Cow::Owned)
    }
}

#[cfg(unix)]
fn is_plain(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let b = path.as_os_str().as_bytes();
    if b.first() != Some(&b'/') {
        return false;
    }
    if b.len() == 1 {
        return true;
    }
    b[1..]
        .split(|&c| c == b'/')
        .all(|seg| !seg.is_empty() && seg != b"." && seg != b"..")
}

#[cfg(not(unix))]
fn is_plain(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|c| !matches!(c, Component::CurDir | Component::ParentDir))
}

/// `path` (plain, see `is_plain`) is `dir` or beneath it (`dir` is
/// canonical, so plain too).
#[cfg(unix)]
fn beneath(path: &Path, dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let (p, d) = (path.as_os_str().as_bytes(), dir.as_os_str().as_bytes());
    d == b"/" || (p.starts_with(d) && (p.len() == d.len() || p[d.len()] == b'/'))
}

#[cfg(not(unix))]
fn beneath(path: &Path, dir: &Path) -> bool {
    path.starts_with(dir)
}

/// The rule of `r` that grants `path` (plain, see `is_plain`) with enough
/// access.
fn file_rule_for<'r>(r: &'r Rules, path: &Path, write: bool) -> Option<&'r FileRule> {
    r.files
        .iter()
        .find(|f| (!write || f.access >= Access::ReadWrite) && beneath(path, &f.dir))
}

/// Loopback, link-local, unspecified, broadcast and multicast addresses:
/// reachable through a granted name only when a rule names them.
fn is_special(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_special(IpAddr::V4(v4));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // fe80::/10, link-local
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                // fd00:ec2::254, the EC2 metadata service over IPv6
                || v6 == Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)
        }
    }
}

/// Filters the addresses `host` resolved to, for `port`, through every
/// grant in force: the special ones are kept only for the host `localhost`
/// or under an address rule. Fails with `GIONG-E0053` when none is kept.
/// With `keep_in_set`, remembers the ones kept in each grant's resolution
/// set, for a later connect by address: `lookup_host` and
/// `Resolver::lookup_ip` do, `TcpStream::connect` by name (which connects
/// to the addresses itself) does not need to.
pub(crate) fn admit_resolved(
    host: &str,
    port: Option<u16>,
    mut ips: Vec<IpAddr>,
    keep_in_set: bool,
) -> io::Result<Vec<IpAddr>> {
    with_chain(|chain| {
        let host = unbracket(host);
        let mut refused_by: Option<(&Grant, IpAddr)> = None;
        // At most 64 addresses, one bit each: a name has a handful.
        ips.truncate(64);
        let mut keep: u64 = u64::MAX >> (64 - ips.len().max(1));
        if ips.is_empty() {
            keep = 0;
        }
        let mut node = Some(chain);
        while let Some(n) = node {
            let r = &n.grant.rules;
            if r.learn {
                crate::sandbox::effects::learned_resolution(&ips);
            }
            // The host rules the name matches, found once for all its
            // addresses (up to 16 remembered; more is not a real grant).
            let mut matched = [0u32; 16];
            let mut count = 0;
            let mut localhost = false;
            for (i, h) in r.hosts.iter().enumerate() {
                if host_matches(h, host, port) {
                    if count < matched.len() {
                        matched[count] = i as u32;
                        count += 1;
                    }
                    localhost |= matches!(&h.host, HostPat::Exact(x) if x == "localhost");
                }
            }
            let mut resolved = (keep_in_set && count > 0)
                .then(|| r.resolved.lock().unwrap_or_else(|e| e.into_inner()));
            for (k, &ip) in ips.iter().enumerate() {
                if keep & (1 << k) == 0 {
                    continue;
                }
                let ip = canonical_ip(ip);
                let by_name = count > 0 && (localhost || !is_special(ip));
                if by_name {
                    if let Some(resolved) = resolved.as_mut() {
                        remember(resolved, ip, &matched[..count]);
                    }
                } else if !r.nets.iter().any(|x| in_net(ip, x.net, x.prefix)) && !r.audit {
                    keep &= !(1 << k);
                    refused_by.get_or_insert((&n.grant, ip));
                }
            }
            node = n.parent.as_deref();
        }
        let mut k = 0;
        ips.retain(|_| {
            k += 1;
            keep & (1 << (k - 1)) != 0
        });
        if ips.is_empty() {
            if let Some((grant, ip)) = refused_by {
                return Err(rebind_refused(grant, host, ip));
            }
        }
        Ok(())
    })
    .unwrap_or(Ok(()))?;
    Ok(ips)
}

/// The refusal of a name all of whose addresses are special (see
/// [`is_special`]).
#[cold]
#[inline(never)]
fn rebind_refused(grant: &Grant, host: &str, ip: IpAddr) -> io::Error {
    let target = format!("{host} -> {ip}");
    grant.rules.refused.fetch_add(1, Ordering::Relaxed);
    log(grant, "resolve", &target, Verdict::Refused);
    raise(
        Code::GrantDenied,
        format!(
            "grant {:?} refused {host}: it resolves to {ip}, a loopback, \
             link-local, unspecified, broadcast or multicast address, which a \
             granted name cannot reach (this is how DNS rebinding and request \
             forgery reach internal services)",
            grant.label()
        ),
        format!(
            "if {host} really is a local service, grant its address: \
             .connect_net(\"{ip}\", ..) on the grant"
        ),
    )
}

/// What the grants in force decided about a connect to a name, before it
/// is resolved: made in one walk of the chain, so that the addresses it
/// resolves to need no second look at the host rules (see
/// [`check_name`]).
pub(crate) struct NameTicket {
    /// Bit `i`: the `i`th grant of the chain (innermost first) takes any
    /// address of the name, special ones too (its rule for the name is
    /// `localhost`, or it is in audit mode).
    open: u64,
    /// Grants in the chain.
    depth: u32,
    /// A grant in force has secrets (see [`has_secrets`]).
    pub(crate) secrets: bool,
    /// The chain holds the grant of a learning run.
    learn: bool,
}

/// Checks a connect to `host` (a name, not an address) and `port` against
/// every grant in force. `Ok(None)` when the walk does not apply (an
/// address, or a chain deeper than 64): the caller then makes the full
/// checks.
pub(crate) fn check_name(host: &str, port: u16) -> io::Result<Option<NameTicket>> {
    with_chain(|chain| {
        let host = unbracket(host);
        if ip_literal(host).is_some() {
            return Ok(None);
        }
        let mut t = NameTicket {
            open: 0,
            depth: 0,
            secrets: false,
            learn: false,
        };
        let mut node = Some(chain);
        while let Some(n) = node {
            if t.depth == 64 {
                return Ok(None);
            }
            let r = &n.grant.rules;
            let mut matched = false;
            let mut localhost = false;
            for h in &r.hosts {
                if host_matches(h, host, Some(port)) {
                    matched = true;
                    localhost |= matches!(&h.host, HostPat::Exact(x) if x == "localhost");
                }
            }
            if !matched {
                refused(
                    &n.grant,
                    &Effect::Resolve {
                        host,
                        port: Some(port),
                    },
                )?;
            }
            if localhost || r.audit {
                t.open |= 1 << t.depth;
            }
            t.secrets |= !r.secrets.is_empty();
            t.learn |= r.learn;
            t.depth += 1;
            node = n.parent.as_deref();
        }
        chain.grant.rules.allowed.fetch_add(1, Ordering::Relaxed);
        Ok(Some(t))
    })
    .unwrap_or(Ok(None))
}

impl NameTicket {
    /// Keeps the addresses `host` resolved to that every grant takes:
    /// all but the special ones, which only a grant that is open to the
    /// name or has an address rule for them takes. Fails with
    /// `GIONG-E0053` when none is kept.
    pub(crate) fn admit(&self, host: &str, mut ips: Vec<IpAddr>) -> io::Result<Vec<IpAddr>> {
        if self.learn {
            crate::sandbox::effects::learned_resolution(&ips);
        }
        let all = if self.depth == 64 {
            u64::MAX
        } else {
            (1u64 << self.depth) - 1
        };
        if self.open == all || !ips.iter().any(|&ip| is_special(canonical_ip(ip))) {
            return Ok(ips);
        }
        with_chain(|chain| {
            let mut refused_by: Option<(&Grant, IpAddr)> = None;
            ips.retain(|&ip| {
                let ip = canonical_ip(ip);
                if !is_special(ip) {
                    return true;
                }
                let mut node = Some(chain);
                let mut i = 0;
                while let Some(n) = node {
                    let r = &n.grant.rules;
                    if self.open & (1 << i) == 0
                        && !r.nets.iter().any(|x| in_net(ip, x.net, x.prefix))
                    {
                        refused_by.get_or_insert((&n.grant, ip));
                        return false;
                    }
                    i += 1;
                    node = n.parent.as_deref();
                }
                true
            });
            match refused_by {
                Some((grant, ip)) if ips.is_empty() => {
                    Err(rebind_refused(grant, unbracket(host), ip))
                }
                _ => Ok(()),
            }
        })
        .unwrap_or(Ok(()))?;
        Ok(ips)
    }
}

type Resolved = HashMap<IpAddr, Vec<u32>, BuildHasherDefault<IpHasher>>;

/// Remembers that `ip` was resolved from a name the host rules `rules`
/// matched.
fn remember(resolved: &mut Resolved, ip: IpAddr, rules: &[u32]) {
    if let Some(known) = resolved.get_mut(&ip) {
        for r in rules {
            if !known.contains(r) {
                known.push(*r);
            }
        }
        return;
    }
    if resolved.len() >= RESOLVED_LIMIT {
        resolved.clear();
    }
    resolved.insert(ip, rules.to_vec());
}

/// `true` when a grant in force has secrets: only then does a connection
/// made by name keep its destination (a [`Peer`]), which costs an
/// allocation per connection.
pub(crate) fn has_secrets() -> bool {
    with_chain(|chain| {
        let mut node = Some(chain);
        while let Some(n) = node {
            if !n.grant.rules.secrets.is_empty() {
                return true;
            }
            node = n.parent.as_deref();
        }
        false
    })
    .unwrap_or(false)
}

/// Where an open allowed under a grant is made: beneath the directory of
/// the innermost grant's rule, at `rel`.
#[cfg(target_os = "linux")]
pub(crate) struct Beneath {
    pub(crate) dir: Arc<std::os::fd::OwnedFd>,
    /// The path relative to the directory: `Offset(n)` when it is the end
    /// of the path as given, from byte `n` on (no copy needed).
    pub(crate) rel: Rel,
}

#[cfg(target_os = "linux")]
pub(crate) enum Rel {
    Offset(usize),
    Owned(PathBuf),
}

/// Checks an open of `path` against every grant in force, and says where
/// to make it: beneath the directory descriptor of the innermost grant's
/// rule, so that the kernel follows no link out of it. `Ok(None)` when no
/// grant is in force.
#[cfg(target_os = "linux")]
pub(crate) fn open_beneath(
    path: &Path,
    write: bool,
    what: &'static str,
) -> io::Result<Option<Beneath>> {
    with_chain(|chain| {
        use std::os::unix::ffi::OsStrExt;
        if let Some(fast) = open_beneath_fast(chain, path.as_os_str().as_bytes(), write) {
            return Ok(Some(fast));
        }
        let effect = Effect::Path { path, write, what };
        let lex = match lexical(path) {
            Ok(p) => p,
            Err(_) => {
                refused(&chain.grant, &effect)?;
                return Ok(None);
            }
        };
        decide(chain, &effect, |r| file_rule_for(r, &lex, write).is_some())?;
        // Audit mode may have let an open through that no rule covers.
        let Some(rule) = file_rule_for(&chain.grant.rules, &lex, write) else {
            return Ok(None);
        };
        let (p, d) = (lex.as_os_str().as_bytes(), rule.dir.as_os_str().as_bytes());
        // Past the directory and the slash after it (the root has its own).
        let start = if d == b"/" { 1 } else { d.len() + 1 };
        let rel = if start >= p.len() {
            Rel::Owned(PathBuf::from("."))
        } else {
            match &lex {
                Cow::Borrowed(_) => Rel::Offset(start),
                Cow::Owned(_) => Rel::Owned(PathBuf::from(OsStr::from_bytes(&p[start..]))),
            }
        };
        Ok(Some(Beneath {
            dir: rule.fd.clone(),
            rel,
        }))
    })
    .unwrap_or(Ok(None))
}

/// [`open_beneath`] for the usual open: an absolute path whose bytes
/// start with a directory each grant of the chain grants, none in audit
/// mode. No lexical walk: the open is made beneath the deepest of those
/// directories (all the others contain it), and the kernel resolves `.`
/// and `..` itself, refusing (`EXDEV`) one that would leave it. `None`
/// sends the open to the full check.
#[cfg(target_os = "linux")]
#[inline]
fn open_beneath_fast(chain: &Node, p: &[u8], write: bool) -> Option<Beneath> {
    use std::os::unix::ffi::OsStrExt;
    if p.first() != Some(&b'/') {
        return None;
    }
    let mut deepest: Option<&FileRule> = None;
    let mut node = Some(chain);
    while let Some(n) = node {
        let r = &n.grant.rules;
        if r.audit {
            return None;
        }
        let f = r.files.iter().find(|f| {
            (!write || f.access >= Access::ReadWrite) && prefix_dir(p, f.dir.as_os_str().as_bytes())
        })?;
        if deepest.map_or(true, |d| f.dir.as_os_str().len() > d.dir.as_os_str().len()) {
            deepest = Some(f);
        }
        node = n.parent.as_deref();
    }
    let rule = deepest?;
    let d = rule.dir.as_os_str().len();
    // Past the directory and the slash after it (the root has its own).
    let start = if d == 1 { 1 } else { d + 1 };
    if start >= p.len() {
        return None;
    }
    chain.grant.rules.allowed.fetch_add(1, Ordering::Relaxed);
    Some(Beneath {
        dir: rule.fd.clone(),
        rel: Rel::Offset(start),
    })
}

/// `p` names `dir` (canonical) or something beneath it, by its bytes.
#[cfg(target_os = "linux")]
#[inline]
fn prefix_dir(p: &[u8], dir: &[u8]) -> bool {
    dir == b"/" || (p.len() > dir.len() && p[dir.len()] == b'/' && p.starts_with(dir))
}

fn hint(effect: &Effect<'_>, target: &str) -> String {
    match effect {
        Effect::Resolve { .. } => format!(".connect(\"{target}\")"),
        Effect::ConnectAddr(_) => format!(".connect(\"{target}\")"),
        Effect::ConnectUnix(_) => format!(".unix(\"{target}\")"),
        Effect::Listen(_) => format!(".listen(\"{target}\")"),
        Effect::Path { write, path, .. } => format!(
            ".files(\"{}\", Access::{})",
            path.parent().unwrap_or(path).display(),
            if *write { "ReadWrite" } else { "ReadOnly" }
        ),
        Effect::Run(_) => format!(".run(\"{target}\")"),
    }
}

fn describe(r: &Rules, effect: &Effect<'_>) -> String {
    let list = |v: Vec<String>| {
        if v.is_empty() {
            "nothing of the kind".to_string()
        } else {
            v.join(", ")
        }
    };
    let hosts = || {
        let mut v: Vec<String> = r
            .hosts
            .iter()
            .map(|h| {
                let host = match &h.host {
                    HostPat::Exact(x) => x.clone(),
                    HostPat::Suffix(s) => format!("*{s}"),
                };
                match h.port {
                    Some(p) => format!("{host}:{p}"),
                    None => format!("{host}:*"),
                }
            })
            .collect();
        v.extend(r.nets.iter().map(|n| format!("{}/{}", n.net, n.prefix)));
        list(v)
    };
    match effect {
        Effect::Resolve { .. } | Effect::ConnectAddr(_) => {
            format!("it allows connecting to {}", hosts())
        }
        Effect::ConnectUnix(_) => format!(
            "it allows the Unix sockets {}",
            list(r.unix.iter().map(|p| p.display().to_string()).collect())
        ),
        Effect::Listen(_) => format!(
            "it allows listening on {}",
            list(
                r.listen
                    .iter()
                    .map(|l| format!("{}:{}", l.ip, l.port.map_or("*".into(), |p| p.to_string())))
                    .collect()
            )
        ),
        Effect::Path { .. } => format!(
            "it allows {}",
            list(
                r.files
                    .iter()
                    .map(|f| format!("{} ({:?})", f.dir.display(), f.access))
                    .collect()
            )
        ),
        Effect::Run(_) => format!(
            "it allows running {}",
            list(
                r.programs
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect()
            )
        ),
    }
}

#[cold]
fn denied(grant: &Grant, effect: &Effect<'_>, target: &str) -> io::Error {
    raise(
        Code::GrantDenied,
        format!(
            "grant {:?} refused to {} {target}: {}",
            grant.label(),
            effect.kind(),
            describe(&grant.rules, effect)
        ),
        format!(
            "if this work needs it, add {} to the grant (and to every grant around it); if it \
             should not happen, find what asked for {target}",
            hint(effect, target)
        ),
    )
}

// ---------------------------------------------------------------- journal

/// What a grant decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Verdict {
    /// Every grant in force allowed it.
    Allowed,
    /// A grant refused it, and it did not happen.
    Refused,
    /// A grant in audit mode would have refused it; it happened.
    Audited,
}

/// One decision of a grant: see [`decisions`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Decision {
    /// When it was made.
    pub at: SystemTime,
    /// The label of the grant that made it (the innermost one when all
    /// allowed it).
    pub grant: String,
    /// What was asked for: `"connect"`, `"resolve"`, `"open for writing"`,
    /// `"run"`, `"reveal secret"`, ...
    pub effect: &'static str,
    /// The host and port, address, path or program.
    pub target: String,
    /// The verdict.
    pub verdict: Verdict,
}

/// How many decisions the journal keeps.
const JOURNAL_LIMIT: usize = 1024;

struct Journal {
    decisions: VecDeque<Decision>,
    /// Audited cases already said on stderr.
    said: std::collections::HashSet<(Arc<str>, String)>,
}

static JOURNAL: Mutex<Option<Journal>> = Mutex::new(None);

fn log(grant: &Grant, effect: &'static str, target: &str, verdict: Verdict) {
    let mut j = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    let j = j.get_or_insert_with(|| Journal {
        decisions: VecDeque::with_capacity(64),
        said: std::collections::HashSet::new(),
    });
    if verdict == Verdict::Audited
        && j.said.len() < JOURNAL_LIMIT
        && j.said
            .insert((grant.rules.label.clone(), format!("{effect} {target}")))
    {
        crate::error::say(format_args!(
            "{{\"giong\":\"grant-audit\",\"grant\":{},\"effect\":{},\"target\":{}}}",
            json(&grant.rules.label),
            json(effect),
            json(target)
        ));
    }
    if j.decisions.len() == JOURNAL_LIMIT {
        j.decisions.pop_front();
    }
    j.decisions.push_back(Decision {
        at: SystemTime::now(),
        grant: grant.rules.label.to_string(),
        effect,
        target: target.to_string(),
        verdict,
    });
}

fn json(s: &str) -> String {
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

/// The decisions in the journal, oldest first, without taking them out of
/// it (as [`decisions`] does): for tools that only look, such as
/// giong-mcp's `grants`.
pub fn recent_decisions() -> Vec<Decision> {
    let j = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    match j.as_ref() {
        Some(j) => j.decisions.iter().cloned().collect(),
        None => Vec::new(),
    }
}

/// Takes the decisions the journal holds, oldest first (the last 1024 of
/// the process), leaving it empty.
pub fn decisions() -> Vec<Decision> {
    let mut j = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    match j.as_mut() {
        Some(j) => j.decisions.drain(..).collect(),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_parse() {
        assert!(matches!(
            parse_target("a.example.com:443"),
            Ok(Target::Host(_))
        ));
        assert!(matches!(
            parse_target("*.example.com:*"),
            Ok(Target::Host(_))
        ));
        assert!(matches!(
            parse_target("10.0.0.7:5432"),
            Ok(Target::Addr(_, Some(5432)))
        ));
        assert!(matches!(
            parse_target("[::1]:443"),
            Ok(Target::Addr(_, Some(443)))
        ));
        assert!(parse_target("example.com").is_err());
        assert!(parse_target("exa mple.com:1").is_err());
        assert!(parse_target("example.com:99999").is_err());
    }

    #[test]
    fn suffix_rules_do_not_match_the_apex_or_lookalikes() {
        let Target::Host(rule) = parse_target("*.example.com:443").unwrap() else {
            panic!()
        };
        assert!(host_matches(&rule, "a.example.com", Some(443)));
        assert!(host_matches(&rule, "a.b.example.com", Some(443)));
        assert!(!host_matches(&rule, "example.com", Some(443)));
        assert!(!host_matches(&rule, "evilexample.com", Some(443)));
        assert!(!host_matches(&rule, "a.example.com", Some(80)));
    }

    #[test]
    fn ranges() {
        let (net, p) = parse_cidr("10.0.0.0/8").unwrap();
        assert!(in_net("10.1.2.3".parse().unwrap(), net, p));
        assert!(!in_net("11.1.2.3".parse().unwrap(), net, p));
        assert!(in_net("::ffff:10.1.2.3".parse().unwrap(), net, p));
        let (net, p) = parse_cidr("0.0.0.0/0").unwrap();
        assert!(in_net("1.2.3.4".parse().unwrap(), net, p));
        assert!(parse_cidr("10.0.0.0/33").is_err());
    }

    #[test]
    fn special_addresses() {
        for ip in [
            "127.0.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "fe80::1",
            "fd00:ec2::254",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_special(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "10.0.0.1",
            "192.168.1.1",
            "8.8.8.8",
            "2001:db8::1",
            "fd00::1",
        ] {
            assert!(!is_special(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn a_manifest_reads_back_what_rules_prints() {
        let dir = std::env::temp_dir();
        let g = Grant::builder("x")
            .connect("api.example.com:443")
            .connect("*.example.org:*")
            .connect("[::1]:8443")
            .connect_net("10.0.0.0/8", Some(5432))
            .connect_net("fd00::/8", None)
            .unix("/run/app.sock")
            .listen("0.0.0.0:8080")
            .listen("[::]:*")
            .files(&dir, Access::ReadWrite)
            .run("/usr/bin/convert")
            .build()
            .unwrap();
        let text = format!("# a comment\n\n{}\n", g.rules().join("\n  # an aside\n"));
        let parsed = Grant::parse(&text).unwrap();
        assert_eq!(parsed.rules(), g.rules());
        assert_eq!(parsed.label(), "manifest");
    }

    #[test]
    fn a_manifest_line_that_is_not_a_rule_is_named() {
        for (text, line) in [
            ("connect a.example.com:443\nconnect a.example.com\n", 2),
            ("\n\nfiles /tmp writable\n", 3),
            ("listen example.com:80", 1),
            ("connect_net 10.0.0.0/8 port\n", 1),
            ("secret KEY to a.example.com:443\n", 1),
            ("open /etc/passwd\n", 1),
            ("run\n", 1),
        ] {
            let e = Grant::parse(text).unwrap_err();
            let msg = e.to_string();
            assert!(msg.contains("GIONG-E0004"), "{msg}");
            // `build` names the rule; the line parser names the line.
            assert!(
                msg.contains(&format!("line {line} ")) || msg.contains("is not valid"),
                "{text:?}: {msg}"
            );
        }
    }

    #[test]
    fn paths_normalize_lexically() {
        assert_eq!(
            normalize(Path::new("/a/b/../c/./d")).unwrap(),
            Path::new("/a/c/d")
        );
        assert_eq!(
            normalize(Path::new("/../../etc")).unwrap(),
            Path::new("/etc")
        );
    }
}
