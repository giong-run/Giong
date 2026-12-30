//! The grants themselves, the chain of them that a task runs under, and what
//! they decide.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::future::Future;
use std::hash::BuildHasherDefault;
use std::io;
use std::mem::ManuallyDrop;
use std::net::{IpAddr, SocketAddr};
use std::panic::AssertUnwindSafe;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::time::SystemTime;

use crate::companion::{plain, words, Opening};
use crate::error::{raise, say, Code};
use crate::executor::JoinError;
use crate::net::addr::unbracket;

#[cfg(unix)]
use super::mounts::Mounts;
use super::net::{self, canonical, Host, Method, Wrong};
use super::paths;
use super::text::{self, cut, named, Given, Rule, LONGEST};
use super::{Effect, Kind};

// ------------------------------------------------------------------ rules

/// What [`GrantBuilder::files`] allows beneath a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Access {
    /// Opening for reading, listing, reading metadata.
    ReadOnly,
    /// Also creating, writing, truncating, removing and renaming files and
    /// directories, and binding Unix sockets.
    ReadWrite,
}

/// A rule for the hosts of a name.
#[derive(Clone, Debug, PartialEq)]
struct HostRule {
    /// One name, or all beneath one.
    host: Host,
    /// `None`: any port.
    port: Option<u16>,
    /// The name may lead into a private network.
    private: bool,
}

impl HostRule {
    fn is_localhost(&self) -> bool {
        matches!(&self.host, Host::Name(name) if name == "localhost")
    }

    /// A name that this rule covers may lead to `ip` ([`canonical`]).
    fn leads_to(&self, ip: IpAddr) -> bool {
        if net::is_special(ip) {
            self.is_localhost() && net::is_loopback(ip)
        } else {
            self.private || !net::is_private(ip)
        }
    }
}

/// A rule for one address, for a prefix that is all of it, or for a range.
#[derive(Clone, Copy, Debug, PartialEq)]
struct NetRule {
    net: IpAddr,
    prefix: u8,
    port: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ListenRule {
    ip: IpAddr,
    /// 0 is any free port, and no other.
    port: u16,
}

struct FileRule {
    dir: PathBuf,
    access: Access,
    /// The directory itself, for the operations beneath it.
    #[cfg(unix)]
    fd: Arc<std::os::fd::OwnedFd>,
    /// Which one that is: its device and inode, that no other has while it is
    /// held open.
    #[cfg(unix)]
    at: (u64, u64),
    /// Rules of grants built apart from this one that it was found to lie in
    /// (see [`lies_in`](Self::lies_in)): the number of the grant, and how long
    /// the path of its directory is. The last few of them.
    #[cfg(unix)]
    found_in: Mutex<VecDeque<(u64, usize)>>,
}

impl FileRule {
    /// The rule is for reading what it covers, or for changing it too.
    #[inline]
    fn gives(&self, write: bool) -> bool {
        !write || self.access == Access::ReadWrite
    }

    /// The rule gives `reach` of `path` (absolute and plain, see
    /// [`lexical`]).
    #[inline]
    fn covers(&self, path: &Path, reach: Reach) -> bool {
        self.gives(reach.writes())
            && beneath(path, &self.dir)
            && !(reach == Reach::Entry && beneath(&self.dir, path))
    }

    /// The directory of this rule, one of the grant `own`, is what `other`, a
    /// rule of the grant `of` for the same path or one above it, has there.
    /// Two grants that were built one outside the other may have found
    /// different directories, as one can take the place of another meanwhile.
    /// Blocking the first time that two such rules meet.
    #[cfg(unix)]
    fn lies_in(&self, own: &Rules, other: &FileRule, of: &Rules) -> bool {
        /// Grants of each request around one that all of them share: more than
        /// are at work at a time.
        const KEPT: usize = 64;
        let len = other.dir.as_os_str().len();
        if len == self.dir.as_os_str().len() {
            return self.at == other.at;
        }
        // Opened beneath the other's when it was built (see [`file_rule`]).
        if own.id == of.id || own.built_under.contains(&of.id) {
            return true;
        }
        let known = (of.id, len);
        let found = || self.found_in.lock().unwrap_or_else(|e| e.into_inner());
        if found().contains(&known) {
            return true;
        }
        let rel = self.dir.strip_prefix(&other.dir).unwrap_or(&self.dir);
        if crate::fs::which_beneath(&other.fd, rel) != Some(self.at) {
            return false;
        }
        let mut found = found();
        if found.len() == KEPT {
            found.pop_front();
        }
        found.push_back(known);
        true
    }

    /// The directory is still the one at its path, which has no link on it.
    /// (Windows says nothing that tells: there its path has to be enough.)
    /// Blocking.
    fn is_there(&self) -> bool {
        #[cfg(unix)]
        return crate::fs::is_at(&self.fd, &self.dir);
        #[cfg(not(unix))]
        self.dir.is_dir()
    }

    /// Where, in a path the rule covers, what is beneath the directory
    /// starts: past the slash after it (the root has its own).
    #[cfg(unix)]
    #[inline]
    fn past(&self) -> usize {
        match self.dir.as_os_str().len() {
            1 => 1,
            dir => dir + 1,
        }
    }
}

struct SecretRule {
    secret: Secret,
    to: Vec<HostRule>,
}

/// How many addresses each half of a grant's resolution set holds (see
/// [`Resolved`]).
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
    /// The grant's own number, for the journal: labels may repeat.
    id: u64,
    label: Arc<str>,
    /// The numbers of the grants that the start of the label names: those it
    /// was built under.
    built_under: Vec<u64>,
    audit: bool,
    /// The grant of a learning run (`GIONG_EFFECTS_LEARN`): in audit mode,
    /// and what it lets through is recorded as manifest lines.
    learn: bool,
    hosts: Vec<HostRule>,
    nets: Vec<NetRule>,
    unix: Vec<PathBuf>,
    listen: Vec<ListenRule>,
    files: Vec<FileRule>,
    programs: Vec<PathBuf>,
    secrets: Vec<SecretRule>,
    resolved: Mutex<Resolved>,
    /// What the grant has said on stderr in audit mode is kept here.
    said: Arc<Said>,
    /// The same for the grants that work under this one builds, if it is the
    /// oldest around them: such work uses up none of the lines that others
    /// may write.
    said_inside: Arc<Said>,
    allowed: AtomicU64,
    refused: AtomicU64,
    audited: AtomicU64,
}

/// A set of effects a piece of work may have: see the [module
/// documentation](super). Made with [`Grant::builder`]; immutable, and cheap
/// to clone and to send to another worker.
#[derive(Clone)]
pub struct Grant {
    rules: Arc<Rules>,
}

impl Grant {
    /// Starts a grant. `label` names it in refusals and in the lines of an
    /// [`audit`](GrantBuilder::audit) (`"tool:web_fetch"`, `"tenant:42"`).
    pub fn builder(label: impl Into<String>) -> GrantBuilder {
        GrantBuilder {
            label: label.into(),
            audit: false,
            learn: false,
            rules: Vec::new(),
        }
    }

    /// The grant every task of a learning run runs under: no rules, in
    /// audit mode, and recording what it lets through (see
    /// `sandbox::effects`).
    pub(crate) fn learner() -> Grant {
        let mut b = Grant::builder("learn").audit();
        b.learn = true;
        b.build().expect("a grant without rules builds")
    }
}

#[cfg(feature = "unstable-grants")]
impl Grant {
    /// The label given to [`builder`](Self::builder). That of a grant built
    /// by work under others says so: `"tenant:42/its own"` was built, and
    /// named, under `"tenant:42"`, and `"service/tenant:42/its own"` with
    /// `"service"` around that. (Grants in audit mode are not named, as they
    /// refuse nothing, and of more than eight only the oldest.)
    pub fn label(&self) -> &str {
        &self.rules.label
    }

    /// `true` for a grant built with [`GrantBuilder::audit`].
    pub fn is_audit(&self) -> bool {
        self.rules.audit
    }

    /// How many effects the work under this grant was allowed and refused, and
    /// how many the grant let through in audit mode, since it was built
    /// (clones share the counts): see [`GrantStats`].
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
///
/// Work under a grant sees the grants it runs under itself, outermost first:
/// what other work may do is not its business. (Grants in audit mode refuse
/// nothing: under these alone it sees every one.)
pub fn live() -> Vec<Grant> {
    if enforced() {
        let own = |now: &Node| chain(now).map(|n| n.grant.clone()).collect::<Vec<_>>();
        let mut own = with_chain(own).unwrap_or_default();
        own.reverse();
        return own;
    }
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    live.retain(|w| w.strong_count() > 0);
    live.iter()
        .filter_map(std::sync::Weak::upgrade)
        .map(|rules| Grant { rules })
        .collect()
}

impl Rules {
    /// Counts an effect that every grant allowed, for [`Grant::stats`].
    #[inline]
    fn count_allowed(&self) {
        if cfg!(feature = "unstable-grants") {
            self.allowed.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn resolved(&self) -> MutexGuard<'_, Resolved> {
        self.resolved.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The rule by which the grant gives `reach` of `path` (see
    /// [`FileRule::covers`]): of several the one that operations are made
    /// beneath.
    fn file_rule_for(&self, path: &Path, reach: Reach) -> Option<&FileRule> {
        let covers = |f: &&FileRule| f.covers(path, reach);
        self.files.iter().filter(covers).reduce(holds)
    }

    /// The rules by which work under the grant may change what is in a
    /// directory: add, replace and rename.
    fn writes(&self) -> impl Iterator<Item = &FileRule> {
        self.files.iter().filter(|f| f.gives(true))
    }
}

impl Grant {
    /// The grant's rules as text, one a line, in the words of the builder:
    ///
    /// ```text
    /// connect api.weather.example:443
    /// files "/srv/weather cache" read-write
    /// ```
    ///
    /// [`GrantBuilder::rules`] reads this text back as the same rules, while
    /// the directories and programs are still there. The order of the lines and
    /// the way a path is quoted may change. The label, `audit` and secrets are
    /// not in it.
    pub fn rules(&self) -> String {
        let r = &self.rules;
        let mut lines = Vec::new();
        for HostRule {
            host,
            port,
            private,
        } in &r.hosts
        {
            let method = if *private {
                "connect_private"
            } else {
                "connect"
            };
            lines.push(format!("{method} {}", net::written(host, *port)));
        }
        lines.extend(r.nets.iter().map(|n| {
            let to = net::written(&Host::Net(n.net, n.prefix), n.port);
            format!("connect {to}")
        }));
        let unix = |path: &PathBuf| format!("connect_unix {}", text::word(path));
        lines.extend(r.unix.iter().map(unix));
        lines.extend(r.listen.iter().map(|l| listen_rule(l.ip, l.port)));
        lines.extend(r.files.iter().map(|f| text::files(&f.dir, f.access)));
        let run = |path: &PathBuf| format!("run {}", text::word(path));
        lines.extend(r.programs.iter().map(run));
        lines.iter().flat_map(|line| [line, "\n"]).collect()
    }

    /// The secrets the grant lets work use, each with one place it may go to:
    /// `KEY to api.example.com:443`. Never their bytes.
    #[cfg(feature = "unstable-grants")]
    pub fn secrets(&self) -> Vec<String> {
        let secrets = self.rules.secrets.iter();
        let bound = secrets.flat_map(|s| s.to.iter().map(|to| (s.secret.name(), to)));
        bound
            .map(|(name, to)| format!("{name} to {}", net::written(&to.host, to.port)))
            .collect()
    }
}

/// The rule for listening on `ip`.
fn listen_rule(ip: IpAddr, port: u16) -> String {
    let on = net::written(&Host::Net(ip, net::full(ip)), Some(port));
    format!("listen {on}")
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
    /// not known in advance. A range does not give the addresses in it that
    /// [`net::out_of_ranges`] names.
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
            // To Landlock too, port 0 is the bind to any free port, and no
            // other.
            bind_ports: ports(r.listen.iter().map(|l| Some(l.port))),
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
        let mut files = self.rules.files.iter();
        let writes = files.clone().find(|f| f.gives(true));
        writes.or(files.next()).map(|f| f.access)
    }

    /// `path` (made absolute against the current directory, `.` and `..`
    /// removed by their names) is a granted directory or beneath one that
    /// allows `access`. A lexical check, for giong's own refusals before the
    /// seal; the kernel checks the real path after it.
    pub(crate) fn dir_allows(&self, path: &Path, access: Access) -> bool {
        let Ok(path) = lexical(path) else {
            return false;
        };
        self.rules
            .files
            .iter()
            .any(|f| f.gives(access == Access::ReadWrite) && beneath(&path, &f.dir))
    }

    /// Whether a rule for an address or a range gives `addr`.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn gives(&self, addr: SocketAddr) -> bool {
        net_allows(&self.rules, addr.ip(), Some(addr.port()))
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
    /// Effects that went ahead, those that audit let through included,
    /// counted on the innermost grant.
    pub allowed: u64,
    /// Effects refused to work under this grant, by it or by another grant
    /// in force: a grant that work makes for itself, and that refuses it
    /// something, does not hide that from the one it was given.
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

/// Builds a [`Grant`]: each method adds what it names, and
/// [`build`](Self::build) checks every rule.
///
/// **A rule is trusted text.** Do not put a value from a request or a tenant
/// into one unchecked. A host can be a range, a wildcard or an address of your
/// network; a name joined to a directory can be an absolute path; a line break
/// in a [text](Self::rules) is one more rule.
#[must_use = "a grant builder does nothing until it is built"]
pub struct GrantBuilder {
    label: String,
    audit: bool,
    learn: bool,
    rules: Vec<Given>,
}

impl fmt::Debug for GrantBuilder {
    /// The rules as lines of a text, those that are none by what was written.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let said = |given: &Given| match (&given.rule, &given.line) {
            (Ok(rule), _) => rule.text(),
            (Err(_), line) => line.iter().map(|(_, said)| said.as_str()).collect(),
        };
        f.debug_struct("GrantBuilder")
            .field("label", &self.label)
            .field("audit", &self.audit)
            .field("rules", &self.rules.iter().map(said).collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl GrantBuilder {
    fn with(mut self, rule: Rule) -> Self {
        let (line, rule) = (None, Ok(rule));
        self.rules.push(Given { line, rule });
        self
    }

    /// Allows connecting to the host, and sending datagrams to it, on that
    /// port: `"api.example.com:443"`, `"*.example.com:443"`,
    /// `"10.0.0.7:5432"`, `"10.0.0.0/8:5432"`, `"[fd00::/8]:443"`, and `*` as
    /// the port for any.
    ///
    /// `*.example.com` is every name beneath `example.com`, at any depth, and
    /// not `example.com` itself. `localhost:80` and `127.0.0.1:80` are two
    /// rules: name the host as the program does. There is no rule for every
    /// host.
    ///
    /// A *special address* is reached only by a rule that names that one
    /// address, or by the host `localhost`. Neither a range nor a name that
    /// leads there is enough. Special are loopback (`127.0.0.0/8`, `::1`),
    /// link-local addresses (`169.254.169.254`, the metadata service of most
    /// clouds, is one), multicast, reserved addresses, and the metadata
    /// services that giong knows at other addresses.
    ///
    /// A *private address* (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`,
    /// `100.64.0.0/10`, `fc00::/7`, `fec0::/10`) is reached by a rule that
    /// names it or a range around it, or by a name granted with
    /// [`connect_private`](Self::connect_private). A name granted with
    /// `connect` does not lead there.
    ///
    /// Every other address is an ordinary one, also this machine's own public
    /// address. Whoever answers for a granted name in DNS can lead it to such
    /// a host, on the port of the rule.
    ///
    /// The lists are in the [module
    /// documentation](super#names-and-addresses).
    pub fn connect(self, to: &str) -> Self {
        self.with(Rule::Connect(to.to_owned()))
    }

    /// Allows what [`connect`](Self::connect) allows, for a name that may also
    /// lead into a private network: `"db.internal:5432"`,
    /// `"*.svc.cluster.local:8080"`.
    ///
    /// Whoever answers for the name in DNS chooses which host of yours it
    /// leads to, on the port of the rule. So this is for names that you answer
    /// for yourself. An address or a range is an error here: those go into
    /// `connect`.
    pub fn connect_private(self, to: &str) -> Self {
        self.with(Rule::ConnectPrivate(to.to_owned()))
    }

    /// Allows connecting to the Unix socket at `path`, and sending to it. The
    /// socket need not be there yet.
    ///
    /// The path is absolute, without an empty name, `.`, `..` or a slash at
    /// its end, and goes through no symbolic link: not when the grant is built,
    /// and not when something connects. (macOS has no name for a socket file
    /// that is open: there a link put on the way just then could be followed.)
    /// On Windows [`build`](Self::build) refuses this rule for now, as it does
    /// that of [`files`](Self::files).
    ///
    /// A socket beneath a read-write directory of the same grant is refused
    /// when the grant is built, since the work could put another in its place.
    /// Name one whose directories **no granted work may write to**, under
    /// another grant neither.
    pub fn connect_unix(self, path: impl AsRef<Path>) -> Self {
        self.with(Rule::ConnectUnix(path.as_ref().to_path_buf()))
    }

    /// Allows listening on one IP address and port, `"127.0.0.1:8080"` or
    /// `"[::]:8080"`: a TCP listener, or a UDP socket.
    ///
    /// Port 0 allows binding to any free port. The address is compared as
    /// written: `0.0.0.0:8080` does not allow `127.0.0.1:8080`. `[::]:80` may
    /// take IPv4 as well, as the system is set. A UDP socket bound to port 0,
    /// on any address, sends and gets its answers, and needs no rule; a server
    /// of giong-quic on port 0 does.
    ///
    /// A server of giong-http or giong-quic needs no other rule to answer its
    /// clients. A program that answers datagrams on a `UdpSocket` itself does
    /// ([`connect`](Self::connect) to the range they come from): their
    /// sender's address is easily made up.
    pub fn listen(self, on: &str) -> Self {
        self.with(Rule::Listen(on.to_owned()))
    }

    /// Allows what `access` names for everything at or beneath the directory
    /// `dir`. Every rule adds and none takes away. The directory has to exist,
    /// and is held open, one file descriptor for as long as the grant is used:
    /// a directory that takes its place later is not covered.
    ///
    /// giong has no function that makes links or changes modes, owners or times
    /// by path. A file is created with the mode that the open asks for, and not
    /// with the set-user-ID or set-group-ID bit.
    ///
    /// **This version refuses every path that goes through a symbolic link**,
    /// that of a rule too: write where it leads. (A later one may follow a link
    /// that stays beneath the directory. None will follow one that leaves it.)
    ///
    /// Refused when the grant is built, each with what to write instead: a
    /// path that is not absolute, or has an empty name, `.`, `..` or a slash at
    /// its end (so `base.join(name)` with an empty `name` does not grant all of
    /// `base`); a file; `/`; on Linux `/proc`, `/sys`, `/dev` and what is
    /// beneath them (but `/dev/shm`), and a directory that is on such a file
    /// system of the kernel, or has one mounted in it (proc, sysfs, cgroups, the
    /// devices and others, a list that may grow); and read-only beneath a read-write directory of the same grant,
    /// which would take nothing away.
    ///
    /// **On Windows every such rule is refused**, until the tests that try to
    /// get around one have run there. Open the file outside the grant, and give
    /// the work the [`File`](crate::fs::File).
    pub fn files(self, dir: impl AsRef<Path>, access: Access) -> Self {
        self.with(Rule::Files(dir.as_ref().to_path_buf(), access))
    }

    /// Allows starting `program`, the absolute path of a file that exists. It is
    /// compared with what is given to
    /// [`process::Command::new`](https://docs.rs/giong/latest/giong/process/struct.Command.html#method.new).
    ///
    /// The program runs with the rights of the service, and nothing that it
    /// does is checked. It does what its arguments, its input, its working
    /// directory and the files it reads tell it: settings, plug-ins, libraries,
    /// the interpreter that a script names in its `#!` line, which needs no rule
    /// of its own. If this grant, **or any other**, lets work
    /// write to one of those or to the program itself, a rule for the program is
    /// a rule for every program. Never grant a shell or an interpreter, nor
    /// `git`, `make`, `npm`, `tar` or `find` together with a read-write
    /// directory they read settings from, or with arguments from outside.
    ///
    /// Paths in the arguments are not checked: ask
    /// [`check`](super::check) about
    /// [`Effect::read(path)`](super::Effect::read), and pass that same absolute
    /// path on. Or open the file with `giong::fs` and give it as the standard
    /// input.
    ///
    /// Under a grant a variable of the command may be left out, or keep the
    /// value that this process has. A new value is refused, whatever the
    /// variable: `LD_PRELOAD`, `BASH_ENV`, `GIT_SSH_COMMAND` and many others
    /// make a program run code of somebody's choice. What `as_std_mut` sets
    /// beside that (`arg0`, `pre_exec`, a user id) is not seen.
    ///
    /// Refused when the grant is built: a name that would be looked up in
    /// `PATH`, a relative path, a file that is not there, a path that leads
    /// through `/proc`, `/sys` or `/dev` (but `/dev/shm`), links followed, as
    /// `/proc/self/fd/7` is what the work has open there and `/proc/self/exe`
    /// another program in each process, and a program that a read-write
    /// directory of the same grant is on the way to, links followed too. (Of a
    /// grant beside this one that may write there nothing is said.)
    pub fn run(self, program: impl AsRef<Path>) -> Self {
        self.with(Rule::Run(program.as_ref().to_path_buf()))
    }

    /// Adds the rules of `text`, one a line: the name of the method and its
    /// arguments, as [`Grant::rules`] writes them. Several calls and rules in
    /// code add up. An empty text adds nothing.
    ///
    /// ```no_run
    /// use giong::grant::Grant;
    ///
    /// # fn main() -> std::io::Result<()> {
    /// let grant = Grant::builder("plugin:weather")
    ///     .rules(
    ///         "# where the forecast comes from\n\
    ///          connect api.weather.example:443\n\
    ///          connect 10.20.0.0/16:8443\n\
    ///          connect_private db.internal:5432\n\
    ///          connect_unix /run/app.sock\n\
    ///          listen 127.0.0.1:8080\n\
    ///          files \"/srv/weather cache\" read-write\n\
    ///          run /usr/bin/convert\n",
    ///     )
    ///     .build()?;
    /// # drop(grant);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Words are parted by spaces or tabs, and `#` at the start of a line or
    /// after one of these begins a comment. All but comments is ASCII. A path
    /// with a space, a `#`, a quote, a backslash, or anything but visible
    /// ASCII in it is written in double quotes, with `\\` for a backslash,
    /// `\"` for a quote, and `\xNN` for each byte of all that is not visible
    /// ASCII (`/srv/caf\xc3\xa9`). There is no `~`, no variable and no
    /// `include`.
    ///
    /// What giong does not understand is an error of
    /// [`build`](Self::build), which names the line, and shows what to write
    /// where it can tell. So an older giong refuses a newer text instead of
    /// reading half of it. So is a word more than 16 columns away from the one
    /// before it, where a tab is 8: nobody sees it who looks at the line.
    ///
    /// The text cannot set the label, turn on [`audit`](Self::audit) or hold
    /// a secret. A manifest that comes with a plug-in is a wish: run it
    /// inside a grant that you wrote.
    pub fn rules(mut self, text: &str) -> Self {
        // One more than there may be is enough for the error.
        let left = (MOST_RULES + 1).saturating_sub(self.rules.len());
        self.rules.extend(text::read(text).take(left));
        self
    }

    /// Lets the work use `secret` (by [`secret`] and
    /// its name) on connections to `to` (`"host:port"`, `"*.suffix:port"`).
    /// Several calls bind it to several destinations. This is no rule to
    /// connect: that needs [`connect`](Self::connect) as well.
    ///
    /// Name a port that speaks TLS: nothing here asks for it, and over a
    /// plain connection the secret can be read on the way.
    #[cfg(feature = "unstable-grants")]
    pub fn secret(self, secret: &Secret, to: &str) -> Self {
        self.with(Rule::Secret(secret.clone(), to.to_owned()))
    }

    /// This grant refuses nothing. What it would refuse is written to stderr,
    /// one line of JSON for each rule that is missing (and kept in the journal
    /// of `unstable-grants` as audited). Other grants around the work still
    /// refuse. For finding the rules, not for production.
    ///
    /// ```json
    /// {"giong":"grant-audit","grant":"plugin:docs","rule":"files /srv/docs read-only","for":"open /srv/docs/a.md"}
    /// {"giong":"grant-audit","grant":"plugin:docs","rule":null,"why":"/srv/docs/x is a symbolic link"}
    /// ```
    ///
    /// `rule` is a line that [`rules`](Self::rules) takes, by itself, as
    /// things are now, and `for` is the first effect that needed it. It is
    /// `null`, with `why`, where there is none: a path through a link, a file
    /// directly in `/` or in one of the kernel's directories, a directory that
    /// another has taken the place of, a program without a path, a variable
    /// with a new value, a link-local address or a metadata service, or what
    /// another grant in force refuses.
    ///
    /// `grant` is the label of this grant, after the labels of the grants that
    /// it was built under and that refuse (`service/plugin:docs`), and cut after
    /// 1 KiB.
    ///
    /// A line is written once in a process for each label, for all grants that
    /// have it. After 1024 lines, those of all labels, a label that has more to
    /// say has one more line that says so: give the grant the rules found so
    /// far, and run it again. Grants that were built under one that refuses
    /// share a count of their own, so build that one once, at start: with one
    /// for each request, each request writes its lines.
    ///
    /// The lines are a draft. The input of the work chose them, so read them
    /// before you use them, and leave out what others make needless:
    /// - `connect` for a name that has a line with `connect_private` too: that
    ///   gives the same and more.
    /// - Read-only beneath a directory that is read-write: [`build`](Self::build)
    ///   refuses these, all of them in one error. A directory beneath another
    ///   with the same access builds, and adds nothing.
    ///
    /// One kind of refusal is found only without it: a secret that no grant in
    /// force has, or for a connection that does not say where it goes, cannot
    /// be revealed in this mode either.
    pub fn audit(mut self) -> Self {
        self.audit = true;
        self
    }

    /// The grant, or [`GIONG-E0059`](Code::GrantInvalid) if a rule is not
    /// taken: one that is malformed, that never matches, or that gives
    /// something else than it says, and a directory or a program that does not
    /// exist. The error names one such rule, with its line if it was in a text,
    /// one reason, and what to write. A label that is empty, or has a control
    /// character in it, or one that breaks a line or changes the order in which
    /// it is shown, is an error too, and so are more than 1024 rules. A rule that is
    /// given twice is there once.
    ///
    /// Under a grant, a directory or a program that the grant does not allow is
    /// refused with [`GIONG-E0053`](Code::GrantDenied), which does not say
    /// whether it exists. It looks at the disk, and blocks for a few system
    /// calls for each path.
    pub fn build(self) -> io::Result<Grant> {
        if self.label.is_empty() || self.label.chars().any(|c| c == '\t' || text::hides(c)) {
            return Err(error(
                Code::GrantInvalid,
                format!(
                    "the label {:?} of a grant is empty, or has a character in it that ends a line \
                     or cannot be shown",
                    text::shown(&self.label)
                ),
                "name the work that the grant is for, as in Grant::builder(\"plugin:weather\"): \
                 refusals are found by this name",
            ));
        }
        if self.rules.len() > MOST_RULES {
            return Err(error(
                Code::GrantInvalid,
                format!(
                    "grant {:?}: it has more than {MOST_RULES} rules",
                    self.label
                ),
                "grant the directory that the others are in, a range of addresses or `*.` and the \
                 end of the names; or give each piece of the work a grant of its own",
            ));
        }
        static IDS: AtomicU64 = AtomicU64::new(0);
        /// Of every grant built under none.
        static SAID: OnceLock<Arc<Said>> = OnceLock::new();
        let around = enforcing_by_age();
        let said = around.first().map(|g| &g.rules.said_inside);
        let said = said.unwrap_or_else(|| SAID.get_or_init(Arc::default));
        let around = &around[..around.len().min(NAMED)];
        let said = said.clone();
        let mut r = Rules {
            id: IDS.fetch_add(1, Ordering::Relaxed),
            label: Arc::from(label_under(around.iter(), &self.label)),
            built_under: around.iter().map(|g| g.rules.id).collect(),
            audit: self.audit,
            learn: self.learn,
            hosts: Vec::new(),
            nets: Vec::new(),
            unix: Vec::new(),
            listen: Vec::new(),
            files: Vec::new(),
            programs: Vec::new(),
            secrets: Vec::new(),
            resolved: Mutex::default(),
            said,
            said_inside: Arc::default(),
            allowed: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            audited: AtomicU64::new(0),
        };
        let mut lines = Vec::new();
        for Given { line, rule } in self.rules {
            let mut from = Origin {
                label: &self.label,
                line,
                said: String::new(),
            };
            let rule = rule.map_err(|e| from.invalid(e))?;
            from.said = rule.text();
            let kept = alone(&rule).map_err(|e| match e {
                NotTaken::Wrong(e) => from.invalid(e),
                NotTaken::Refused(e) => e,
            })?;
            lines.push((r.keep(kept), from));
        }
        r.fit_together(&lines)?;
        let rules = Arc::new(r);
        let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        live.retain(|w| w.strong_count() > 0);
        live.push(Arc::downgrade(&rules));
        Ok(Grant { rules })
    }
}

/// How many rules a grant may have: more than anybody reviews. Each check goes
/// through those of its kind, and each directory is a descriptor held open, of
/// which a process often has no more than this.
const MOST_RULES: usize = 1024;

/// How many of the grants around it a label names: enough to tell pieces of
/// work apart, however often one builds the next grant under the last.
const NAMED: usize = 8;

/// `label` for something decided or built under the grants `around`, oldest
/// first: it starts with theirs.
fn label_under<'g>(around: impl Iterator<Item = &'g Grant>, label: &str) -> String {
    let mut all = String::new();
    for g in around {
        // The label of one built under those before starts with theirs.
        if g.rules.label.starts_with(&all) {
            all.clear();
        }
        all.push_str(&g.rules.label);
        all.push('/');
    }
    all.push_str(label);
    all
}

/// Where a rule of a builder came from, for the error that it is not taken.
struct Origin<'a> {
    /// The label of the grant.
    label: &'a str,
    /// Its line in a text, by number and as written.
    line: Option<(usize, String)>,
    /// The rule, for one given in code.
    said: String,
}

impl Origin<'_> {
    fn rule(&self) -> String {
        match &self.line {
            Some((number, said)) => format!("line {number}, `{said}`"),
            None => format!("`{}`", self.said),
        }
    }

    fn invalid(&self, Wrong { why, fix }: Wrong) -> io::Error {
        error(
            Code::GrantInvalid,
            format!("grant {:?}: {}: {why}", self.label, self.rule()),
            fix,
        )
    }
}

/// A rule as a grant keeps it.
enum Kept {
    Host(HostRule),
    Net(NetRule),
    Unix(PathBuf),
    Listen(ListenRule),
    Files(FileRule),
    Program(PathBuf),
    Secret(Secret, HostRule),
}

/// Why a rule is not kept.
enum NotTaken {
    Wrong(Wrong),
    /// A grant around the one that is built refuses what the rule names.
    Refused(io::Error),
}

impl From<Wrong> for NotTaken {
    fn from(e: Wrong) -> Self {
        NotTaken::Wrong(e)
    }
}

/// Looks at `rule` by itself, not at what others the grant has. Blocking.
fn alone(rule: &Rule) -> Result<Kept, NotTaken> {
    rule.spelled()?;
    paths::offered(rule, cfg!(windows))?;
    let name = |private| {
        move |(host, port)| HostRule {
            host,
            port,
            private,
        }
    };
    Ok(match rule {
        Rule::Connect(to) => match net::connect(Method::Connect, to)? {
            (Host::Net(net, prefix), port) => Kept::Net(NetRule { net, prefix, port }),
            to => Kept::Host(name(false)(to)),
        },
        Rule::ConnectPrivate(to) => {
            Kept::Host(net::connect(Method::ConnectPrivate, to).map(name(true))?)
        }
        Rule::Secret(secret, to) => match net::connect(Method::Secret, to)? {
            (Host::Net(..), _) => net::wrong(
                "a secret is bound to a host name, which the connection's certificate is checked \
                 against, and not to an address",
                "write the name of the host",
            )?,
            to => Kept::Secret(secret.clone(), name(false)(to)),
        },
        Rule::Listen(on) => {
            let (ip, port) = net::listen(on)?;
            Kept::Listen(ListenRule { ip, port })
        }
        Rule::Files(dir, access) => Kept::Files(file_rule(dir, *access)?),
        Rule::ConnectUnix(path) => {
            // A grant around that does not name the socket refuses the connect
            // whatever this rule says, and nothing is told of what is there.
            if nothing_refuses(&Asked::ConnectUnix(path)) {
                paths::socket(path, !enforced())?;
            }
            Kept::Unix(path.clone())
        }
        Rule::Run(program) => {
            ask(&Asked::Run(program.as_os_str())).map_err(NotTaken::Refused)?;
            paths::program(program)?;
            Kept::Program(program.clone())
        }
    })
}

/// Whether `rule` builds in a grant by itself, with none around that.
/// Blocking.
pub(crate) fn builds(rule: &Rule) -> Result<(), Wrong> {
    let _none = suspend();
    match alone(rule) {
        Err(NotTaken::Wrong(e)) => Err(e),
        // No grant is in force to refuse it.
        Ok(_) | Err(NotTaken::Refused(_)) => Ok(()),
    }
}

/// What a line of a grant is about, for [`Rules::fit_together`]: its place in
/// the list of its kind.
#[derive(Clone, Copy)]
enum Place {
    Files(usize),
    Unix(usize),
    Program(usize),
    Other,
}

/// The place in `list` of `rule`: the one that it has already, if `same` says
/// so of another there, or the last.
fn once<T>(list: &mut Vec<T>, rule: T, same: impl Fn(&T, &T) -> bool) -> usize {
    let there = list.iter().position(|other| same(other, &rule));
    there.unwrap_or_else(|| {
        list.push(rule);
        list.len() - 1
    })
}

impl Rules {
    /// Adds a rule, if it is not there: one that is given twice costs nothing
    /// at each check.
    fn keep(&mut self, rule: Kept) -> Place {
        let path = |a: &PathBuf, b: &PathBuf| a.as_os_str() == b.as_os_str();
        match rule {
            Kept::Host(rule) => drop(once(&mut self.hosts, rule, HostRule::eq)),
            Kept::Net(rule) => drop(once(&mut self.nets, rule, NetRule::eq)),
            Kept::Listen(rule) => drop(once(&mut self.listen, rule, ListenRule::eq)),
            #[cfg_attr(not(unix), allow(unused_mut))]
            Kept::Files(mut rule) => {
                let at_one = |a: &FileRule, b: &FileRule| {
                    #[cfg(unix)]
                    let one = a.at == b.at;
                    #[cfg(not(unix))]
                    let one = true;
                    one && path(&a.dir, &b.dir)
                };
                #[cfg(unix)]
                if let Some(there) = self.files.iter().find(|f| at_one(f, &rule)) {
                    // To read and to write: one descriptor is enough.
                    rule.fd = there.fd.clone();
                }
                let same = |a: &FileRule, b: &FileRule| a.access == b.access && at_one(a, b);
                return Place::Files(once(&mut self.files, rule, same));
            }
            Kept::Unix(socket) => return Place::Unix(once(&mut self.unix, socket, path)),
            Kept::Program(file) => return Place::Program(once(&mut self.programs, file, path)),
            Kept::Secret(secret, to) => {
                let mut there = self.secrets.iter_mut();
                match there.find(|s| Arc::ptr_eq(&s.secret.inner, &secret.inner)) {
                    Some(s) => s.to.push(to),
                    None => self.secrets.push(SecretRule {
                        secret,
                        to: vec![to],
                    }),
                }
            }
        }
        Place::Other
    }

    /// The rules make sense beside each other: none takes back what another
    /// gives, and work cannot put something else in the place of what one
    /// names. (Of the grants beside this one nothing is asked: which there are
    /// depends on the order in which a service builds them, and a rule must not
    /// build on one day and fail on the next.) Blocking.
    fn fit_together(&self, lines: &[(Place, Origin<'_>)]) -> io::Result<()> {
        // By its path, or by another that it has: it may be mounted at two
        // places. Work under a grant is told nothing of that.
        #[cfg(unix)]
        let mounts = (!enforced() && self.writes().next().is_some())
            .then(|| Mounts::now().unwrap_or_default());
        let widest = |at: &Path| {
            let by_path = self.writes().find(|f| beneath(at, &f.dir));
            #[cfg(unix)]
            let by_path = by_path.or_else(|| {
                let held = mounts.as_ref()?.holders(at);
                self.writes().find(|f| held.within(f.at, &f.dir))
            });
            by_path.map(|f| &*f.dir)
        };
        // Less beneath more, all of them at once.
        let mut idle = Vec::new();
        let mut elsewhere = false;
        for (place, from) in lines {
            if let Place::Files(i) = *place {
                let FileRule { dir, .. } = &self.files[i];
                let wide = widest(dir).filter(|wide| wide != dir);
                if let (false, Some(wide)) = (self.files[i].gives(true), wide) {
                    elsewhere |= !beneath(dir, wide);
                    idle.push((from, wide));
                }
            }
        }
        if let Some(((first, wide), more)) = idle.split_first() {
            let dir = named(wide);
            let mut why = format!("it lies in {dir}, which is read-write, and takes nothing away");
            for (from, wide) in more {
                why.push_str(&format!("; nor does {}, in {}", from.rule(), named(wide)));
            }
            let what = match more {
                [] => "the line",
                _ => "these lines",
            };
            // It has another path there, by a mount, and its own goes with the line.
            let then = match elsewhere {
                true => format!(" (the work then uses the path that it has in {dir})"),
                false => String::new(),
            };
            return Err(first.invalid(Wrong {
                why: why.into(),
                fix: format!(
                    "leave {what} out{then}, or grant the directories of {dir} one by one, \
                     without {dir} itself"
                )
                .into(),
            }));
        }
        for (place, from) in lines {
            match *place {
                Place::Unix(i) => {
                    let Some(dir) = paths::replaceable(&self.unix[i], widest) else {
                        continue;
                    };
                    return Err(from.invalid(Wrong {
                        why: format!(
                            "the same grant may write in {}, so the work could put another socket \
                             in its place",
                            named(dir)
                        )
                        .into(),
                        fix: "work that made the socket itself can use `UnixStream::pair` or be \
                              given the connection; otherwise keep the socket in a directory that \
                              the work cannot write to"
                            .into(),
                    }));
                }
                Place::Program(i) => {
                    let program = &self.programs[i];
                    // The file itself can have another path too: containers
                    // mount single files.
                    let file = || widest(&std::fs::canonicalize(program).ok()?);
                    let Some(dir) = paths::replaceable(program, widest).or_else(file) else {
                        continue;
                    };
                    return Err(from.invalid(Wrong {
                        why: format!(
                            "the same grant may write in {}, so the work could put any other \
                             program in its place",
                            named(dir)
                        )
                        .into(),
                        fix: "keep the program where the work cannot write, or start it from code \
                              outside the grant"
                            .into(),
                    }));
                }
                Place::Files(_) | Place::Other => {}
            }
        }
        Ok(())
    }
}

/// No grant in force refuses `effect`: there is none, or each allows it or is
/// in audit mode. Nothing is written down.
fn nothing_refuses(effect: &Asked<'_>) -> bool {
    let may = |n: &Node| n.grant.rules.audit || allows(&n.grant.rules, effect);
    with_chain(|now| chain(now).all(may)).unwrap_or(true)
}

/// Opens the directory of a rule: under other grants beneath a directory of
/// theirs, as every operation is, and without following links, so that the
/// directory opened is the one the rule names. Blocking.
fn file_rule(dir: &Path, access: Access) -> Result<FileRule, NotTaken> {
    paths::may_be_granted(dir)?;
    // To read it, whatever the rule is for: an operation beneath it needs the
    // grants around this one as well.
    let around = place(dir, Reach::List, "open").map_err(NotTaken::Refused)?;
    #[cfg(target_os = "linux")]
    let looked_at = around.is_some();
    let opened = crate::fs::open_granted(dir, around);
    let opened = opened.map_err(|e| paths::not_opened(dir, access, &e, !enforced()))?;
    // Else it was when the grant around was built.
    #[cfg(target_os = "linux")]
    if !looked_at {
        paths::no_kernel_files(dir, &opened)?;
    }
    #[cfg(unix)]
    let at = crate::fs::which(&opened).map_err(|e| Wrong {
        why: format!("the directory cannot be looked at ({e})").into(),
        fix: "name a directory that this process may look at".into(),
    })?;
    Ok(FileRule {
        #[cfg(unix)]
        dir: dir.to_path_buf(),
        #[cfg(unix)]
        fd: Arc::new(opened),
        #[cfg(unix)]
        at,
        #[cfg(unix)]
        found_in: Mutex::default(),
        #[cfg(not(unix))]
        dir: opened,
        access,
    })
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
/// without seeing it: see the [module documentation](super#secrets).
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

    /// The refusal to reveal the secret at all, because of `why`: also of a
    /// companion crate that knows more than the connection does of where the
    /// secret would go. In the journal, as every refusal is.
    #[doc(hidden)]
    pub fn withheld(&self, why: &str, fix: &'static str) -> io::Error {
        let name = self.secret.name();
        log(
            &self.chain.grant,
            "reveal secret",
            name,
            Verdict::Refused,
            None,
        );
        error(
            Code::SecretDenied,
            format!("the secret {name:?} was not revealed: {why}"),
            fix,
        )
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
            return Err(self.withheld(
                "the connection was not made by giong by host name inside a grant, so where it \
                 goes is not known",
                "connect with TcpStream::connect(\"host:port\") (or a giong client) inside the \
                 granted scope, and pass that connection",
            ));
        };
        for n in chain(&self.chain) {
            let bound = n.grant.rules.secrets.iter().any(|s| {
                Arc::ptr_eq(&s.secret.inner, &self.secret.inner)
                    && s.to
                        .iter()
                        .any(|h| host_matches(h, &peer.host, Some(peer.port)))
            });
            if !bound {
                let to = format!("{}:{}", peer.host, peer.port);
                let target = format!("{name} to {to}");
                if n.grant.rules.audit {
                    let (name, to) = (text::shown_name(name), text::shown_name(&to));
                    let why =
                        format!("reveal secret {name} to {to}: no line of a text gives a secret");
                    audited(&n.grant, "reveal secret", &target, Err(why));
                } else {
                    log(&n.grant, "reveal secret", &target, Verdict::Refused, None);
                    return Err(error(
                        Code::SecretDenied,
                        format!(
                            "grant {:?} does not let the secret {name:?} go to {}",
                            n.grant.rules.label,
                            text::cut_name(&to)
                        ),
                        format!(
                            "if this destination should get it, bind it: .secret(&{name}, {to:?}) \
                             on the grant; if not, find what sent the request there"
                        ),
                    ));
                }
            }
        }
        self.chain.grant.rules.count_allowed();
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
    let said = cut(name);
    let Some(now) = current_node() else {
        return Err(error(
            Code::SecretDenied,
            format!("the secret {said:?} was asked for outside any grant"),
            "secrets are given to work through a grant: build one with \
             Grant::builder(..).secret(&secret, \"host:port\") and run the work with \
             grant.scope(|| work())",
        ));
    };
    let mut found = None;
    for n in chain(&now) {
        let mut secrets = n.grant.rules.secrets.iter();
        match secrets.find(|s| s.secret.name() == name) {
            Some(s) => {
                found.get_or_insert_with(|| s.secret.clone());
            }
            None if n.grant.rules.audit => {
                let said = text::shown_name(name);
                let why = format!("use secret {said}: no line of a text gives a secret");
                audited(&n.grant, "use secret", name, Err(why));
            }
            None => {
                log(&n.grant, "use secret", name, Verdict::Refused, None);
                return Err(error(
                    Code::SecretDenied,
                    format!(
                        "grant {:?} has no secret named {said:?}",
                        n.grant.rules.label
                    ),
                    "add it where the grant is built: .secret(&secret, \"host:port\"); a grant \
                     inside another can only use the secrets both have",
                ));
            }
        }
    }
    match found {
        Some(secret) => Ok(SecretRef { secret, chain: now }),
        None => Err(error(
            Code::SecretDenied,
            format!("no grant in force has a secret named {said:?}"),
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

    /// The chain in force now with `grant` innermost (see
    /// [`push_on`](Self::push_on)).
    #[cfg(test)]
    fn push(grant: Grant) -> Arc<Node> {
        Self::push_on(current_node(), grant)
    }

    /// The chain `parent` with `grant` innermost. One that is in it already
    /// moves there: work that starts itself again under its own grant, for
    /// ever, adds nothing to the chain.
    pub(super) fn push_on(mut parent: Option<Arc<Node>>, grant: Grant) -> Arc<Node> {
        if let Some(now) = &parent {
            if now.grant.same(&grant) {
                return now.clone();
            }
            let inside: Vec<_> = chain(now).take_while(|n| !n.grant.same(&grant)).collect();
            let last = *inside.last().expect("the innermost is another");
            if let Some(there) = &last.parent {
                parent = stacked(inside, there.parent.clone());
            }
        }
        Arc::new(Node { grant, parent })
    }

    /// Whether `grant` is one of this chain.
    fn has(&self, grant: &Grant) -> bool {
        chain(self).any(|n| n.grant.same(grant))
    }

    /// Whether every grant of `other` is one of this chain.
    pub(super) fn has_all_of(&self, other: &Node) -> bool {
        chain(other).all(|n| self.has(&n.grant))
    }
}

/// The grants of `inside`, innermost first, on top of `around`.
fn stacked(inside: Vec<&Node>, around: Option<Arc<Node>>) -> Option<Arc<Node>> {
    inside.into_iter().rev().fold(around, |parent, n| {
        let grant = n.grant.clone();
        Some(Arc::new(Node { grant, parent }))
    })
}

impl Drop for Node {
    /// One node after the other: a chain is as long as work made it, and
    /// dropping each parent inside its child's destructor would take a stack
    /// frame for each.
    fn drop(&mut self) {
        let mut next = self.parent.take();
        while let Some(node) = next {
            next = Arc::into_inner(node).and_then(|mut last| last.parent.take());
        }
    }
}

thread_local! {
    /// The innermost grant in force on this thread: an `Arc<Node>` held by
    /// the poll that set it (see `enter`), or null.
    static CURRENT: std::cell::Cell<*const Node> = const { std::cell::Cell::new(std::ptr::null()) };
}

/// The innermost grant in force, null for none: also where the thread is
/// ending.
#[inline]
pub(super) fn here() -> *const Node {
    CURRENT.try_with(|c| c.get()).unwrap_or(std::ptr::null())
}

/// `true` when a grant is in force: the one test every checked operation
/// makes when no grant is.
#[inline]
pub fn active() -> bool {
    !here().is_null()
}

/// The chain in force, owned.
pub(crate) fn current_node() -> Option<Arc<Node>> {
    let ptr = here();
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
    let ptr = here();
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

/// Makes `node`, or no grant at all, what is in force until the guard
/// drops. `node` must outlive the guard.
pub(crate) fn enter_only(node: Option<&Arc<Node>>) -> Entered {
    node.map_or_else(suspend, enter)
}

/// The guard of [`enter_beside`].
pub(crate) struct Beside {
    /// Dropped before the node it points to.
    entered: Option<Entered>,
    _node: Option<Arc<Node>>,
}

impl Beside {
    /// Grants came in force that were not before.
    pub(crate) fn adds(&self) -> bool {
        self.entered.is_some()
    }
}

/// Puts the grants of `node` in force beside those that are, until the
/// guard drops: for work started under `node` and run by somebody under
/// other grants, which has neither's rights beyond the other's.
pub(crate) fn enter_beside(node: &Arc<Node>) -> Beside {
    let both = beside(node);
    Beside {
        entered: both.as_ref().map(enter),
        _node: both,
    }
}

/// The chain in which the grants of `node` hold and those in force too, or
/// `None` when that is the one in force.
pub(super) fn beside(node: &Arc<Node>) -> Option<Arc<Node>> {
    // The usual case: started inside the grants in force now, or in what
    // is around them.
    if in_force(node) {
        return None;
    }
    let Some(now) = current_node() else {
        return Some(node.clone());
    };
    let missing: Vec<_> = chain(node).filter(|n| !now.has(&n.grant)).collect();
    if missing.is_empty() {
        return None;
    }
    // Started further inside than where it runs.
    if node.has_all_of(&now) {
        return Some(node.clone());
    }
    // Two chains that part somewhere: both hold.
    stacked(missing, Some(now))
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

/// The chain that `node` is the innermost of.
fn chain(node: &Node) -> impl Iterator<Item = &Node> + Clone {
    std::iter::successors(Some(node), |n| n.parent.as_deref())
}

/// Whether a grant in force refuses anything: there is one that is not in
/// audit mode.
pub(crate) fn enforced() -> bool {
    with_chain(|now| chain(now).any(|n| !n.grant.rules.audit)).unwrap_or(false)
}

/// The grants in force that refuse anything, in the order they were built: a
/// grant that work was given is older than those it builds itself. (Work can
/// change the order of the chain, see [`Node::push_on`].)
fn enforcing_by_age() -> Vec<Grant> {
    let enforcing = |now: &Node| {
        let grants = chain(now).map(|n| &n.grant).filter(|g| !g.rules.audit);
        grants.cloned().collect::<Vec<_>>()
    };
    let mut grants = with_chain(enforcing).unwrap_or_default();
    grants.sort_unstable_by_key(|g| g.rules.id);
    grants
}

/// Whether `node` is among the grants in force: what is done under it alone
/// is then done for the same work, not for somebody else.
fn in_force(node: &Arc<Node>) -> bool {
    with_chain(|now| chain(now).any(|n| std::ptr::eq(n, Arc::as_ptr(node)))).unwrap_or(false)
}

/// A future polled with one chain in force, whatever is in force around it.
pub(crate) struct Under<F> {
    /// `None` for no grant at all.
    pub(super) node: Option<Arc<Node>>,
    /// Dropped by hand, under `node`.
    fut: ManuallyDrop<F>,
    outside: Outside,
}

impl<F> Under<F> {
    pub(crate) fn new(node: Option<Arc<Node>>, fut: F) -> Self {
        Under {
            node,
            fut: ManuallyDrop::new(fut),
            outside: Outside::default(),
        }
    }

    /// With no grant in force: giong's own work on behalf of an effect
    /// already checked.
    pub(crate) fn none(fut: F) -> Self {
        Under::new(None, fut)
    }
}

impl<F: Future> Future for Under<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        // SAFETY: `fut` is structurally pinned and never moved; the other
        // fields are not pinned.
        let this = unsafe { self.get_unchecked_mut() };
        // SAFETY: as above.
        let fut = unsafe { Pin::new_unchecked(&mut *this.fut) };
        this.outside.poll(this.node.as_ref(), cx, |cx| fut.poll(cx))
    }
}

impl<F> Drop for Under<F> {
    fn drop(&mut self) {
        // SAFETY: dropped once, here, in place, and not used after.
        let fut = || unsafe { ManuallyDrop::drop(&mut self.fut) };
        drop_under(self.node.as_ref(), fut);
    }
}

/// The grants an object was made under, for what it does later on behalf of
/// whoever uses it: a connection pool connects with these and not with those
/// of the task that happened to need a connection, so a pool handed to
/// granted work is a capability for its server, and one made by granted work
/// gives no one more than that work had.
#[derive(Clone)]
pub struct MadeUnder(Option<Arc<Node>>);

impl MadeUnder {
    /// Those in force now.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        MadeUnder(current_node())
    }

    /// `fut` under these grants alone.
    pub fn run<F: Future>(&self, fut: F) -> impl Future<Output = F::Output> {
        Under::new(self.0.clone(), fut)
    }

    /// Whether `other` are the same grants, so that whatever these keep work
    /// from, the others do too.
    pub fn same(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || (a.has_all_of(b) && b.has_all_of(a)),
            _ => false,
        }
    }

    /// Calls `f` under these grants alone. What a panic of `f` carries stays
    /// under them too: whoever calls gets its message.
    pub fn call<R>(&self, f: impl FnOnce() -> R) -> R {
        only(self.0.as_ref(), f)
    }
}

/// The source of every refusal, by which [`is_refusal`](super::is_refusal)
/// knows one.
#[derive(Debug)]
pub(crate) struct Refusal(pub(crate) Code);

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a capability grant refused it")
    }
}

impl std::error::Error for Refusal {}

/// The code of the refusal that `e` is or comes from.
pub fn refusal_code(e: &(dyn std::error::Error + 'static)) -> Option<Code> {
    std::iter::successors(Some(e), |e| e.source())
        .find_map(|e| e.downcast_ref::<Refusal>().map(|refusal| refusal.0))
}

/// The refusal that an error of a companion crate comes from, where that error
/// keeps no other cause: for its `source`, where
/// [`is_refusal`](super::is_refusal) looks. It is unwind safe, which the error
/// in it need not be by its type: nothing changes that one.
#[derive(Clone)]
pub struct KeptRefusal(Option<Arc<AssertUnwindSafe<Box<dyn std::error::Error + Send + Sync>>>>);

impl KeptRefusal {
    /// No refusal.
    pub const NONE: Self = KeptRefusal(None);

    /// `e`, if it is or comes from a refusal; any other is dropped.
    pub fn of(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        let e = e.into();
        let kept = refusal_code(&*e).map(|_| Arc::new(AssertUnwindSafe(e)));
        KeptRefusal(kept)
    }

    /// The error, for `source`.
    pub fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.as_ref().map(|e| &*e.0 as _)
    }
}

impl MadeUnder {
    /// Calls `f`, a destructor for one, under these grants alone. A panic of
    /// granted work ends here, its payload dropped under the same grants, and
    /// gives `None`: who calls serves others too, such as the driver of an
    /// endpoint that this work was handed.
    pub(crate) fn attempt<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        let mut out = None;
        match &self.0 {
            Some(node) => quietly_under(Some(node), || out = Some(f())),
            None => out = Some(self.call(f)),
        }
        out
    }
}

/// A closure to run elsewhere, or a result nobody took yet: a value of the
/// work in force when it was made, which may be dropped anywhere. Its
/// destructor runs under the grants of that work, and a panic of it goes on
/// to whoever drops it, as its message alone (see [`contain_drop`]). (What
/// something keeps that serves others too, and must not end by such a panic,
/// is a [`Kept`](crate::companion::Kept).)
pub(crate) struct Untaken<T> {
    node: Option<Arc<Node>>,
    /// `None` once taken.
    value: Option<T>,
}

impl<T> Untaken<T> {
    pub(crate) fn new(value: T) -> Self {
        Untaken {
            node: current_node(),
            value: Some(value),
        }
    }

    /// The value, and the chain to use it under.
    pub(crate) fn take(mut self) -> (T, Option<Arc<Node>>) {
        let value = self.value.take().expect("only `take` empties it");
        (value, self.node.take())
    }

    /// The value, for the code it is meant for.
    pub(crate) fn into_inner(self) -> T {
        self.take().0
    }
}

impl<T> Untaken<Result<T, JoinError>> {
    /// The result, for whoever awaits it (see [`handed_out`]).
    pub(crate) fn into_result(self) -> Result<T, JoinError> {
        let (result, node) = self.take();
        handed_out(result, node.as_ref())
    }
}

impl<T> Drop for Untaken<T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            drop_under(self.node.as_ref(), || drop(value));
        }
    }
}

// ----------------------------------------------------------------- wakers

/// A waker with the chain in force where it was registered. giong calls and
/// drops the wakers it keeps from its timers, its driver, the other end of a
/// channel or another thread, where the grants of the code that made the
/// waker are not in force; this one puts them back around each call, and
/// around the drop.
struct Bound {
    /// Dropped by hand, under `node`.
    waker: ManuallyDrop<Waker>,
    /// `None` for a waker of code under no grant, which is bound only on
    /// its way into code under one (see [`Outside`]).
    node: Option<Arc<Node>>,
}

impl Bound {
    fn wrap(waker: &Waker, node: Option<Arc<Node>>) -> Waker {
        let bound = Arc::new(Bound {
            // The clone is the waker's own code too: it runs here, under
            // the grants in force.
            waker: ManuallyDrop::new(waker.clone()),
            node,
        });
        // SAFETY: the pointer owns one count of an `Arc<Bound>`, which is
        // `Send` and `Sync`, and `BOUND` treats it as such.
        unsafe { Waker::from_raw(RawWaker::new(Arc::into_raw(bound).cast(), &BOUND)) }
    }

    fn call(&self) {
        quietly_under(self.node.as_ref(), || self.waker.wake_by_ref());
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        // SAFETY: dropped once, here, and not used after.
        let waker = || unsafe { ManuallyDrop::drop(&mut self.waker) };
        quietly_under(self.node.as_ref(), waker);
    }
}

/// The waker of a [`Bound`]: its pointer owns a count of an `Arc<Bound>`.
static BOUND: RawWakerVTable = RawWakerVTable::new(
    |p| {
        // SAFETY: the pointer is of an `Arc<Bound>` this waker holds a
        // count of (as in the three below).
        unsafe { Arc::increment_strong_count(p.cast::<Bound>()) };
        RawWaker::new(p, &BOUND)
    },
    // SAFETY: as above; `wake` gives the count back.
    |p| unsafe { Arc::from_raw(p.cast::<Bound>()) }.call(),
    // SAFETY: as above; the waker keeps its count.
    |p| unsafe { &*p.cast::<Bound>() }.call(),
    // SAFETY: as above; the waker's count, given back once.
    |p| drop(unsafe { Arc::from_raw(p.cast::<Bound>()) }),
);

/// The [`Bound`] behind `waker`, if it is one.
fn bound(waker: &Waker) -> Option<&Bound> {
    let (data, vtable) = words(waker);
    // SAFETY: only `Bound::wrap` and its clones make a waker with this
    // vtable, and `waker` holds a count of what its data points to.
    std::ptr::eq(vtable, &BOUND).then(|| unsafe { &*data.cast::<Bound>() })
}

/// Whether waking `waker` runs giong's own code alone (one of its tasks, a
/// member of a scope or group), or is bound to a chain already.
fn harmless(waker: &Waker) -> bool {
    let (_, vtable) = words(waker);
    [
        &BOUND,
        &crate::executor::TASK_WAKER,
        &crate::task::ready::MEMBER_WAKER,
    ]
    .iter()
    .any(|own| std::ptr::eq(vtable, *own))
}

/// A clone of `waker` for giong or a companion crate to keep: bound to the
/// grants in force, if there are any and the waker is not giong's own.
#[inline]
pub fn kept_waker(waker: &Waker) -> Waker {
    if active() {
        kept_under(waker)
    } else {
        waker.clone()
    }
}

#[inline(never)]
fn kept_under(waker: &Waker) -> Waker {
    if harmless(waker) {
        waker.clone()
    } else {
        Bound::wrap(waker, current_node())
    }
}

/// Whether `stored`, made by [`kept_waker`], is what `kept_waker(waker)` would make now.
#[inline]
#[allow(clippy::disallowed_methods)] // the comparison itself
pub fn wakes_same(stored: &Waker, waker: &Waker) -> bool {
    stored.will_wake(waker) || (active() && wakes_under(stored, waker))
}

#[inline(never)]
#[allow(clippy::disallowed_methods)] // the comparison itself
fn wakes_under(stored: &Waker, waker: &Waker) -> bool {
    bound(stored).is_some_and(|b| {
        let node = b.node.as_ref().map_or(std::ptr::null(), Arc::as_ptr);
        b.waker.will_wake(waker) && with_chain(|now| std::ptr::eq(now, node)) == Some(true)
    })
}

/// What tells wakers made by [`kept_waker`] apart, for a list in which each is
/// to be there once: two with the same key wake the same task under the same
/// grants. It says nothing once one of the two is gone.
pub fn waker_key(stored: &Waker) -> [*const (); 3] {
    let key = |waker: &Waker, node: *const Node| {
        let (data, vtable) = words(waker);
        [data, vtable.cast(), node.cast()]
    };
    match bound(stored) {
        Some(b) => key(
            &b.waker,
            b.node.as_ref().map_or(std::ptr::null(), Arc::as_ptr),
        ),
        None => key(stored, std::ptr::null()),
    }
}

/// The waker of the code around work that is polled under other grants than
/// that code: it is bound to the chain it belongs to, or to none, before the
/// grants change.
#[derive(Default)]
struct Outside(Option<Waker>);

impl Outside {
    /// Calls `f`, a poll of the work under `node`, or under no grant, with
    /// that and nothing else in force.
    fn poll<R>(
        &mut self,
        node: Option<&Arc<Node>>,
        cx: &Context<'_>,
        f: impl FnOnce(&mut Context<'_>) -> R,
    ) -> R {
        let waker = self.bind(cx.waker(), node);
        only(node, || f(&mut Context::from_waker(waker)))
    }

    /// The waker to poll with once `inside` is what is in force; to be
    /// called before that. It stays the same (by `will_wake`) while `waker`
    /// does.
    #[inline]
    fn bind<'a>(&'a mut self, waker: &'a Waker, inside: Option<&Arc<Node>>) -> &'a Waker {
        let now = here();
        if now == inside.map_or(std::ptr::null(), Arc::as_ptr) {
            return waker;
        }
        self.bind_to(now, waker)
    }

    /// `waker` bound to the chain in force, `now`.
    #[inline(never)]
    #[allow(clippy::disallowed_methods)] // compares the grants too
    fn bind_to<'a>(&'a mut self, now: *const Node, waker: &'a Waker) -> &'a Waker {
        if harmless(waker) {
            return waker;
        }
        let same = self.0.as_ref().and_then(bound).is_some_and(|b| {
            b.waker.will_wake(waker) && b.node.as_ref().map_or(std::ptr::null(), Arc::as_ptr) == now
        });
        if !same {
            self.0 = Some(Bound::wrap(waker, current_node()));
        }
        self.0.as_ref().expect("set above")
    }
}

// ----------------------------------------------------------------- panics

/// What a panic carries.
type Payload = Box<dyn std::any::Any + Send>;

/// `payload`, if it is a message. A payload of another type is a value of
/// the work that panicked, with a destructor of its own, and what catches
/// the panic is code around the grant, often giong itself (a task nobody
/// awaits), which would run it without the grant: it is dropped here
/// instead, under the chain in force, which must be that work's.
#[cold]
#[inline(never)]
fn message_of(payload: Payload) -> Payload {
    if payload.is::<&'static str>() || payload.is::<String>() {
        return payload;
    }
    crate::executor::drop_payload(payload);
    Box::new(
        "work under a capability grant panicked with a value that is not a message, which was \
         dropped",
    )
}

/// Runs `f`, a poll or a call of work under the chain in force. A panic goes
/// on to the code around the grant with its message alone (see
/// [`message_of`]).
pub(crate) fn contain<R>(f: impl FnOnce() -> R) -> R {
    use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
    // The panic goes on below, so nothing sees what it left half done.
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|payload| resume_unwind(message_of(payload)))
}

/// [`contain`] for what a destructor does: drops what work under the chain
/// in force left behind, or wakes it. While the thread unwinds from another
/// panic, one more would end the process: it goes no further then.
pub(crate) fn contain_drop(f: impl FnOnce()) {
    use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
    if let Err(payload) = catch_unwind(AssertUnwindSafe(f)) {
        let message = message_of(payload);
        if !std::thread::panicking() {
            resume_unwind(message);
        }
    }
}

/// Runs `f`, which drops something of the work under `node` (or calls a
/// waker of it), where that work is not running: under its chain, which what
/// a panic carries does not leave either. What work under no grant left is
/// dropped as it is. Whatever giong drops on behalf of granted work, it drops
/// through this, or through [`contain_drop`] where the chain is in force
/// already.
pub(crate) fn drop_under(node: Option<&Arc<Node>>, f: impl FnOnce()) {
    let Some(node) = node else {
        return f();
    };
    let _in = enter(node);
    contain_drop(f);
}

/// Runs `f`, which is code of the work under `node` (or under no grant), for
/// somebody who serves others too: the worker's timers and its driver, the
/// other end of a channel. A panic ends here, and what it carries is dropped
/// under `node`.
fn quietly_under(node: Option<&Arc<Node>>, f: impl FnOnce()) {
    let _only = enter_only(node);
    crate::executor::quietly(f);
}

/// Runs `f` with `node`, or no grant at all, in force and nothing else. Code
/// that is not under `node` itself gets the message of a panic alone.
pub(super) fn only<R>(node: Option<&Arc<Node>>, f: impl FnOnce() -> R) -> R {
    let leaves = node.is_some_and(|node| !in_force(node));
    let _only = enter_only(node);
    if leaves {
        contain(f)
    } else {
        f()
    }
}

/// The result of a task under the chain `node`, for whoever awaits it. The
/// code outside that chain chose the type of the task's value, but not what a
/// panic carries, and mostly drops it unseen: it gets the message alone (see
/// [`message_of`]).
pub(crate) fn handed_out<T>(
    result: Result<T, JoinError>,
    node: Option<&Arc<Node>>,
) -> Result<T, JoinError> {
    match (result, node) {
        (Err(JoinError::Panic(payload)), Some(node)) if !in_force(node) => {
            let _in = enter(node);
            Err(JoinError::Panic(message_of(payload)))
        }
        (result, _) => result,
    }
}

// ----------------------------------------------------------------- checks

/// What the grants in force are asked about: an [`Effect`], or what giong
/// itself knows more of.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Asked<'a> {
    /// Resolving `host`, to connect on `port` if known. That this is allowed
    /// says that the name may be looked up, and nothing of where it leads.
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
        /// What of it is reached.
        reach: Reach,
        /// What the operation is, for messages (`"open for writing"`).
        what: &'static str,
    },
    /// Starting a program.
    Run(&'a OsStr),
}

/// What an operation by path reaches: which access it needs, and to which
/// directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// What is there: a file to read, what is known of it.
    Read,
    /// The same of the entry itself: a link at the end of the path is what is
    /// looked at.
    Look,
    /// A directory, to list it or to work beneath it.
    List,
    /// What is there, to change it, or what is to be there.
    Write,
    /// The directory that holds the path: a removal, a rename, a socket. For a
    /// granted directory itself that is one the rule does not cover.
    Entry,
}

impl Reach {
    #[inline]
    pub(crate) fn writes(self) -> bool {
        matches!(self, Reach::Write | Reach::Entry)
    }
}

impl Asked<'_> {
    fn kind(&self) -> &'static str {
        match self {
            Asked::Resolve { .. } => "resolve",
            Asked::ConnectAddr(_) => "connect to",
            Asked::ConnectUnix(_) => "connect to",
            Asked::Listen(_) => "listen on",
            Asked::Path { what, .. } => what,
            Asked::Run(_) => "run",
        }
    }

    /// The first link on the path of an operation, where it would be followed.
    /// Blocking.
    fn link(&self) -> Option<PathBuf> {
        let (path, end) = match *self {
            Asked::Path { path, reach, .. } => (path, !matches!(reach, Reach::Look | Reach::Entry)),
            Asked::ConnectUnix(path) => (path, true),
            _ => return None,
        };
        paths::link_on(&lexical(path).ok()?, end).ok().flatten()
    }

    /// What it is about: shown in the journal and in messages.
    fn target(&self) -> String {
        match self {
            Asked::Resolve { host, port } => {
                let v6 = host.contains(':') && !host.starts_with('[');
                match port {
                    Some(p) if v6 => format!("[{host}]:{p}"),
                    Some(p) => format!("{host}:{p}"),
                    None => (*host).to_string(),
                }
            }
            Asked::ConnectAddr(a) | Asked::Listen(a) => a.to_string(),
            Asked::ConnectUnix(p) | Asked::Path { path: p, .. } => p.display().to_string(),
            Asked::Run(p) => p.to_string_lossy().into_owned(),
        }
    }
}

impl fmt::Display for Asked<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.kind(), text::shown_name(&self.target()))
    }
}

/// Asks every grant in force about `asked`: `Ok` when each allows it (or
/// there is none), [`GIONG-E0053`](Code::GrantDenied) naming the grant and the
/// rule that would allow it otherwise. A refusal, and an effect a grant in
/// audit mode lets through, go to the [journal](decisions); an allowed effect
/// is counted ([`Grant::stats`]).
#[inline]
pub(crate) fn ask(asked: &Asked<'_>) -> io::Result<()> {
    if !active() {
        return Ok(());
    }
    ask_slow(asked)
}

/// [`check`](super::check) under a grant.
#[inline(never)]
pub(super) fn check_effect(effect: Effect<'_>) -> io::Result<()> {
    match effect.0 {
        Kind::Connect(to) => check_connect(to),
        Kind::ConnectUnix(path) => check_socket(path),
        Kind::Listen(on) => ask(&Asked::Listen(on)),
        Kind::Read(path) => check_path(path, Reach::Read, "read"),
        // The caller may go on to remove or rename it: so not the granted
        // directory itself.
        Kind::Write(path) => check_path(path, Reach::Entry, "write"),
        Kind::Run(command) => check_run(command),
    }
}

/// Whether every grant in force allows listening on `addr`. Asks, for a
/// socket that needs no rule to be bound: nothing is written down.
#[cfg(feature = "unstable-udp-offload")]
pub(crate) fn may_listen(addr: SocketAddr) -> bool {
    let may = |n: &Node| n.grant.rules.audit || allows(&n.grant.rules, &Asked::Listen(addr));
    with_chain(|now| chain(now).all(may)).unwrap_or(true)
}

/// Whether every grant in force allows connecting to `host` on `port`, asked
/// before the name is looked up, and for a connection that is open already
/// (with [`check_open`]).
pub fn check_name(host: &str, port: u16) -> io::Result<()> {
    let port = Some(port);
    ask(&Asked::Resolve { host, port })
}

/// [`check_name`] where what was not asked for can be done without: nothing is
/// written down.
pub fn may_resolve(host: &str, port: u16) -> bool {
    let port = Some(port);
    let may =
        |n: &Node| n.grant.rules.audit || allows(&n.grant.rules, &Asked::Resolve { host, port });
    with_chain(|now| chain(now).all(may)).unwrap_or(true)
}

/// [`ask`] about a connect to (or a datagram sent to) `addr`: the same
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
    let effect = Asked::ConnectAddr(addr);
    with_chain(|now| decide(now, &effect, |r| connect_allows(r, addr))).unwrap_or(Ok(()))
}

#[inline(never)]
fn ask_slow(effect: &Asked<'_>) -> io::Result<()> {
    with_chain(|now| decide(now, effect, |r| allows(r, effect))).unwrap_or(Ok(()))
}

/// Asks every grant of the chain `now`, innermost first, whether it
/// `allowed` this: the first one (not in audit mode) that refuses ends it
/// with `GIONG-E0053`.
#[inline]
fn decide(now: &Node, effect: &Asked<'_>, allowed: impl Fn(&Rules) -> bool) -> io::Result<()> {
    for n in chain(now) {
        if !allowed(&n.grant.rules) {
            refused(&n.grant, effect)?;
        }
    }
    now.grant.rules.count_allowed();
    Ok(())
}

/// A refusal by `grant`: an error, or, in audit mode, a journal entry and
/// `Ok`.
#[cold]
#[inline(never)]
fn refused(grant: &Grant, effect: &Asked<'_>) -> io::Result<()> {
    #[cfg(feature = "unstable-grants")]
    if grant.rules.learn {
        grant.rules.audited.fetch_add(1, Ordering::Relaxed);
        crate::sandbox::effects::learned(effect);
        return Ok(());
    }
    let target = effect.target();
    if grant.rules.audit {
        audited(grant, effect.kind(), &target, missing_now(grant, effect));
        return Ok(());
    }
    let missing = missing_rule(effect);
    let rule = missing.as_ref().ok().map(Rule::text);
    log(grant, effect.kind(), &target, Verdict::Refused, rule);
    let described = describe(&grant.rules, effect);
    let fix = hint(effect, &target, missing);
    Err(refusal_by(
        &grant.rules.label,
        effect.kind(),
        Target::Name(&target),
        &described,
        fix,
    ))
}

/// Under grants in audit mode alone nothing is held beneath a directory, and
/// links are followed: says of a path that some of them cover that they would
/// refuse it, if it goes through a link, or if another directory has taken the
/// place of the one that their rule is for. (Those that do not cover it say
/// the first in the place of the rule they lack.) Blocking.
fn audit_place(now: &Node, effect: &Asked<'_>) {
    let covers = |n: &&Node| n.grant.rules.audit && allows(&n.grant.rules, effect);
    let mut covering = chain(now).filter(covers).peekable();
    if covering.peek().is_none() {
        return;
    }
    let link = effect.link();
    let gone = |r: &Rules| match *effect {
        Asked::Path { path, reach, .. } => {
            let rule = r.file_rule_for(&lexical(path).ok()?, reach)?;
            (!rule.is_there()).then(|| replaced(&rule.dir))
        }
        _ => None,
    };
    for n in covering {
        let why = match &link {
            Some(link) => Some(paths::is_a_link(link)),
            None => gone(&n.grant.rules),
        };
        if let Some(why) = why {
            audited(&n.grant, effect.kind(), &effect.target(), Err(why));
        }
    }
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
        Host::Name(name) => name_eq(host, name),
        Host::Beneath(suffix) => suffix_eq(host, suffix),
        Host::Net(..) => false,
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

fn clean_host(host: &str) -> String {
    unbracket(host).trim_end_matches('.').to_ascii_lowercase()
}

/// An address rule of `r` gives `ip`, with `port` if it is known: the one
/// address by its own rule, and any that may be in a range by a range.
fn net_allows(r: &Rules, ip: IpAddr, port: Option<u16>) -> bool {
    let ip = canonical(ip);
    let one = (ip, net::full(ip));
    let mut in_range = false;
    for rule in r.nets.iter().filter(|rule| port_ok(rule.port, port)) {
        if net::covers((rule.net, rule.prefix), one) {
            if rule.prefix == one.1 {
                return true;
            }
            in_range = true;
        }
    }
    in_range && !net::out_of_ranges(ip)
}

/// `addr` is one a name of `r`'s host rules resolved to (its resolution
/// set), with a port the rule allows.
fn resolved_allows(r: &Rules, addr: SocketAddr) -> bool {
    if r.hosts.is_empty() && !r.audit {
        return false;
    }
    r.resolved().allows(canonical(addr.ip()), |&i| {
        let port = match i & LACKED {
            0 => r.hosts[i as usize].port,
            _ => Some((i & !LACKED) as u16).filter(|port| *port != 0),
        };
        port_ok(port, Some(addr.port()))
    })
}

/// `r` allows connecting to `addr`: by an address rule, or as one that a
/// granted name led to.
fn connect_allows(r: &Rules, addr: SocketAddr) -> bool {
    net_allows(r, addr.ip(), Some(addr.port())) || resolved_allows(r, addr)
}

fn allows(r: &Rules, effect: &Asked<'_>) -> bool {
    match *effect {
        Asked::Resolve { host, port } => {
            let host = unbracket(host);
            if let Some(ip) = ip_literal(host) {
                return match port {
                    // Nothing to look up: what counts is connecting there.
                    Some(p) => connect_allows(r, SocketAddr::new(ip, p)),
                    None => net_allows(r, ip, None),
                };
            }
            r.hosts.iter().any(|h| host_matches(h, host, port))
        }
        Asked::ConnectAddr(addr) => connect_allows(r, addr),
        Asked::ConnectUnix(path) => match lexical(path) {
            Ok(p) => r.unix.iter().any(|socket| *socket == *p),
            Err(_) => false,
        },
        Asked::Listen(addr) => {
            let on = (canonical(addr.ip()), addr.port());
            r.listen.iter().any(|l| (l.ip, l.port) == on)
        }
        Asked::Path { path, reach, .. } => match lexical(path) {
            Ok(p) => r.files.iter().any(|f| f.covers(&p, reach)),
            Err(_) => false,
        },
        // As it is written: a path has one spelling.
        Asked::Run(program) => r.programs.iter().any(|p| p.as_os_str() == program),
    }
}

/// `path` absolute and without `.`, `..`, empty components or a trailing
/// slash: borrowed when it already is (the usual case, which then neither
/// allocates nor walks `Path::components`, which costs hundreds of
/// instructions per component), made so otherwise.
pub(crate) fn lexical(path: &Path) -> io::Result<Cow<'_, Path>> {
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

/// As the file system names things: without regard to (ASCII) case. The
/// drive of `dir`, whose canonical form is `\\?\C:`, is the `C:` of an
/// ordinary path.
#[cfg(not(unix))]
fn beneath(path: &Path, dir: &Path) -> bool {
    use std::path::Prefix::*;
    let mut at = path.components();
    dir.components().all(|d| match (at.next(), d) {
        (Some(Component::Prefix(p)), Component::Prefix(d)) => match (p.kind(), d.kind()) {
            (Disk(p) | VerbatimDisk(p), Disk(d) | VerbatimDisk(d)) => p.eq_ignore_ascii_case(&d),
            (UNC(ps, pn) | VerbatimUNC(ps, pn), UNC(ds, dn) | VerbatimUNC(ds, dn)) => {
                ps.eq_ignore_ascii_case(ds) && pn.eq_ignore_ascii_case(dn)
            }
            (p, d) => p == d,
        },
        (Some(p), d) => p.as_os_str().eq_ignore_ascii_case(d.as_os_str()),
        (None, _) => false,
    })
}

/// Filters the addresses `host` resolved to, for `port`, through every
/// grant in force. A name may lead to an ordinary address, to one of a private
/// network by a rule that says so ([`GrantBuilder::connect_private`]), to
/// loopback as the host `localhost`, and to any that a rule for addresses
/// gives, for that port if it has one. Fails with `GIONG-E0053` when none is
/// kept. With `keep_in_set`, remembers the ones kept in each grant's
/// resolution set, for a later connect by address: `lookup_host` and
/// `Resolver::lookup_ip` do, `TcpStream::connect` by name (which connects to
/// the addresses itself) does not need to.
pub(crate) fn admit_resolved(
    host: &str,
    port: Option<u16>,
    mut ips: Vec<IpAddr>,
    keep_in_set: bool,
) -> io::Result<Vec<IpAddr>> {
    with_chain(|now| {
        let host = unbracket(host);
        let mut refused_by: Option<(&Grant, IpAddr)> = None;
        let mut in_audit: Vec<(&Grant, IpAddr)> = Vec::new();
        // At most 64 addresses, one bit each: a name has a handful.
        ips.truncate(64);
        let mut keep: u64 = u64::MAX >> (64 - ips.len().max(1));
        if ips.is_empty() {
            keep = 0;
        }
        for n in chain(now) {
            let r = &n.grant.rules;
            #[cfg(feature = "unstable-grants")]
            if r.learn {
                crate::sandbox::effects::learned_resolution(host, port, &ips);
            }
            // The rules the name matches, found once for all its addresses.
            let hosts = r.hosts.iter().enumerate();
            let named: Vec<_> = hosts.filter(|(_, h)| host_matches(h, host, port)).collect();
            let mut resolved = (keep_in_set && !named.is_empty()).then(|| r.resolved());
            for (k, &ip) in ips.iter().enumerate() {
                if keep & (1 << k) == 0 {
                    continue;
                }
                let ip = canonical(ip);
                let mut leading = named.iter().filter(|(_, h)| h.leads_to(ip)).peekable();
                if leading.peek().is_some() {
                    if let Some(resolved) = resolved.as_mut() {
                        let rules: Vec<u32> = leading.map(|(i, _)| *i as u32).collect();
                        resolved.remember(ip, &rules);
                    }
                } else if net_allows(r, ip, port) {
                    // By an address rule.
                } else if !r.audit {
                    keep &= !(1 << k);
                    refused_by.get_or_insert((&n.grant, ip));
                } else if !r.learn {
                    in_audit.push((&n.grant, ip));
                }
            }
        }
        let mut k = 0;
        ips.retain(|_| {
            k += 1;
            keep & (1 << (k - 1)) != 0
        });
        // The rule for the name, which was said when that was checked.
        let said = (!in_audit.is_empty()).then(|| missing_rule(&Asked::Resolve { host, port }));
        let said = said.and_then(Result::ok).map(|_| HostRule {
            host: Host::Name(clean_host(host)),
            port,
            private: false,
        });
        for (grant, ip) in in_audit {
            let enough = match &said {
                Some(rule) => rule.leads_to(ip),
                None => net::is_ordinary(ip),
            };
            let mut known = said.is_some();
            if !enough {
                let to = led_to(host, ip, port);
                let rule = match leading_rule(host, ip, port) {
                    Ok(rule) => Ok(rule.text()),
                    Err(e) => {
                        let to = led_to(&text::shown_name(host), ip, port);
                        Err(format!("connect to {to}: {}", e.why))
                    }
                };
                known = rule.is_ok();
                audited(grant, "resolve", &to, rule);
            }
            // With those rules the work could go on to the address.
            if keep_in_set && known {
                let by = LACKED | u32::from(port.unwrap_or(0));
                grant.rules.resolved().remember(ip, &[by]);
            }
        }
        // Said also when there are others to connect to.
        let refused = refused_by.map(|(grant, ip)| lead_refused(grant, host, ip, port));
        match refused {
            Some(e) if ips.is_empty() => Err(e),
            _ => Ok(()),
        }
    })
    .unwrap_or(Ok(()))?;
    Ok(ips)
}

/// Checks the use, for the name `host` and `port`, of a connection that is
/// open already and goes to `to`: work under other grants may have opened it.
/// The name itself is checked with [`check_name`]; this is what
/// connecting to it anew checks after that, that the name may lead there. A
/// connection that cannot say where it goes (it is closed) is of no use to
/// anybody, and passes.
pub fn check_open(
    host: &str,
    port: u16,
    to: impl FnOnce() -> io::Result<SocketAddr>,
) -> io::Result<()> {
    if !active() {
        return Ok(());
    }
    to().map_or(Ok(()), |to| check_leads(host, port, vec![to]).map(drop))
}

/// [`check_open`] where another connection can be opened instead: nothing is
/// written down about one that is not for this work. (What audit mode lets
/// through is, as the connection is used.)
pub fn may_use(host: &str, port: u16, to: impl FnOnce() -> io::Result<SocketAddr>) -> bool {
    if !active() {
        return true;
    }
    let audits = || with_chain(|now| chain(now).any(|n| n.grant.rules.audit)).unwrap_or(false);
    to().map_or(true, |to| {
        may_lead(host, port, to) && (!audits() || check_open(host, port, || Ok(to)).is_ok())
    })
}

/// Whether every grant in force lets `host` lead to `to`, by the rules that
/// [`check_leads`] goes by. Nothing is written down.
pub fn may_lead(host: &str, port: u16, to: SocketAddr) -> bool {
    let host = unbracket(host);
    let (ip, port) = (canonical(to.ip()), Some(port));
    let may = |n: &Node| {
        let r = &n.grant.rules;
        let mut named = r.hosts.iter().filter(|h| host_matches(h, host, port));
        r.audit || named.any(|h| h.leads_to(ip)) || net_allows(r, ip, port)
    };
    !active() || ip_literal(host).is_some() || with_chain(|now| chain(now).all(may)).unwrap_or(true)
}

/// [`check_open`] for a new connection to one of `addrs`, which a lookup by
/// other work gave: those it may go to, or the refusal when there is none.
pub fn check_leads(host: &str, port: u16, addrs: Vec<SocketAddr>) -> io::Result<Vec<SocketAddr>> {
    if !active() || ip_literal(unbracket(host)).is_some() {
        return Ok(addrs);
    }
    let ips = addrs.iter().map(SocketAddr::ip).collect();
    let mut kept = addrs;
    let ips = admit_resolved(host, Some(port), ips, false)?;
    kept.retain(|to| ips.contains(&to.ip()));
    Ok(kept)
}

/// The address a connection goes to, for [`check_open`] once something else
/// holds its socket.
pub struct OpenTo(io::Result<SocketAddr>);

impl OpenTo {
    /// Asks the socket for it.
    pub fn new(addr: impl FnOnce() -> io::Result<SocketAddr>) -> Self {
        Self(addr())
    }

    /// The address, or why the socket did not say.
    pub fn addr(&self) -> io::Result<SocketAddr> {
        match &self.0 {
            Ok(to) => Ok(*to),
            Err(e) => Err(e.kind().into()),
        }
    }
}

/// What the grants in force know of an address when this is made: which of
/// their rules the names matched that led there. For a connection that is
/// kept and used again: over UDP each datagram is checked by its address, and
/// a grant under which many other names were looked up while the connection
/// was idle has forgotten this one.
///
/// It says nothing that those grants did not know, whatever address it is
/// asked for: only a lookup by giong tells a grant where a name leads.
pub struct KnownAddr {
    ip: IpAddr,
    by: Vec<(Grant, Vec<u32>)>,
}

impl KnownAddr {
    /// What is known of `ip` now, under the grants in force.
    pub fn new(ip: IpAddr) -> Self {
        let ip = canonical(ip);
        let of = |n: &Node| {
            let rules = n.grant.rules.resolved().of(ip)?.to_vec();
            Some((n.grant.clone(), rules))
        };
        let by = with_chain(|now| chain(now).filter_map(of).collect());
        Self {
            ip,
            by: by.unwrap_or_default(),
        }
    }

    /// Tells the same grants again.
    pub fn renew(&self) {
        for (grant, rules) in &self.by {
            grant.rules.resolved().remember(self.ip, rules);
        }
    }
}

/// What the journal calls the address `ip` of the name `host`.
fn led_to(host: &str, ip: IpAddr, port: Option<u16>) -> String {
    match port {
        Some(port) => format!("{host} -> {}", SocketAddr::new(ip, port)),
        None => format!("{host} -> {ip}"),
    }
}

/// The rule by which the name `host` may lead to `ip`, which is no ordinary
/// address (see [`admit_resolved`]).
fn leading_rule(host: &str, ip: IpAddr, port: Option<u16>) -> Result<Rule, Wrong> {
    if net::is_special(ip) {
        return address_rule(ip, port);
    }
    // As the rules have it: a name that a message shows was matched.
    let to = net::written(&Host::Name(clean_host(host)), port);
    net::connect(Method::ConnectPrivate, &to)?;
    Ok(Rule::ConnectPrivate(to))
}

/// The refusal of a name that may lead to none of its addresses, of which `ip`
/// is one (see [`admit_resolved`]).
#[cold]
#[inline(never)]
fn lead_refused(grant: &Grant, host: &str, ip: IpAddr, port: Option<u16>) -> io::Error {
    let missing = leading_rule(host, ip, port).map(|rule| rule.text());
    let to = led_to(host, ip, port);
    let rule = missing.as_ref().ok().cloned();
    log(grant, "resolve", &to, Verdict::Refused, rule);
    let host = text::cut_name(host);
    let kind = net::kind_of(ip);
    let find = "if it may not, find out who chose the name, or who answers for it";
    let fix = match missing {
        Ok(rule) if net::is_special(ip) => format!(
            "a special address needs a rule of its own. If {host} may lead there, add `{rule}` to \
             the grant, and to every grant around it; {find}"
        ),
        Ok(rule) => format!(
            "if this name may lead into your network, write `{rule}`, in every grant around it \
             too; {find}"
        ),
        Err(_) => format!(
            "no rule for the name gives it. Find out who chose {host}, or who answers for it: \
             this is how a forged request gets at a machine's credentials"
        ),
    };
    let label = &grant.rules.label;
    error(
        Code::GrantDenied,
        format!("grant {label:?} refused to connect to {host}: it leads to {ip}, {kind}"),
        fix,
    )
}

/// A connect to a name that the grants in force allowed, before the name is
/// resolved (see [`name_ticket`]).
pub(crate) struct NameTicket {
    /// Those grants. The future of a connect can be polled in one scope and
    /// then in another: they are the ones to ask about the addresses too.
    chain: Arc<Node>,
    /// A grant in force has secrets (see [`has_secrets`]).
    pub(crate) secrets: bool,
    /// The chain holds the grant of a learning run.
    learn: bool,
}

/// Checks a connect to `host` (a name, not an address) and `port` against
/// every grant in force, in one walk of the chain. `Ok(None)` when `host` is
/// an address: the caller then makes the full checks.
pub(crate) fn name_ticket(host: &str, port: u16) -> io::Result<Option<NameTicket>> {
    let host = unbracket(host);
    if ip_literal(host).is_some() {
        return Ok(None);
    }
    let Some(now) = current_node() else {
        return Ok(None);
    };
    let (mut secrets, mut learn) = (false, false);
    for n in chain(&now) {
        let r = &n.grant.rules;
        if !r.hosts.iter().any(|h| host_matches(h, host, Some(port))) {
            let port = Some(port);
            refused(&n.grant, &Asked::Resolve { host, port })?;
        }
        secrets |= !r.secrets.is_empty();
        learn |= r.learn;
    }
    now.grant.rules.count_allowed();
    Ok(Some(NameTicket {
        chain: now,
        secrets,
        learn,
    }))
}

impl NameTicket {
    /// Keeps the addresses `host` resolved to that every grant takes, for
    /// a connect to `port`: the ordinary ones, and those that each, when
    /// asked, lets the name lead to (see [`admit_resolved`]). Fails with
    /// `GIONG-E0053` when none is kept.
    pub(crate) fn admit(&self, host: &str, port: u16, ips: Vec<IpAddr>) -> io::Result<Vec<IpAddr>> {
        if !self.learn && ips.iter().all(|&ip| net::is_ordinary(canonical(ip))) {
            return Ok(ips);
        }
        let _asked = enter(&self.chain);
        admit_resolved(host, Some(port), ips, false)
    }
}

/// In the place of a rule that a grant in audit mode has not, and that it said
/// a name needs: with the port of that, or 0 for any.
const LACKED: u32 = 1 << 31;

/// Address -> the host rules (their places in [`Rules::hosts`], or
/// [`LACKED`]) that a name it was resolved from matched.
type Addresses = HashMap<IpAddr, Vec<u32>, BuildHasherDefault<IpHasher>>;

/// The addresses that granted names resolved to, the last used at least: a
/// long connection by address (QUIC checks each datagram) outlives the
/// lookups of however many other names.
#[derive(Default)]
struct Resolved {
    /// What was resolved, or used, since this was last full.
    recent: Addresses,
    /// What was there when it was full before that.
    older: Addresses,
}

impl Resolved {
    /// Whether `ip`, which is used now, was resolved from a name that one of
    /// the rules `allowed` takes matched.
    fn allows(&mut self, ip: IpAddr, allowed: impl Fn(&u32) -> bool) -> bool {
        self.of(ip).is_some_and(|rules| rules.iter().any(allowed))
    }

    /// The rules that the names `ip`, which is used now, was resolved from
    /// matched.
    fn of(&mut self, ip: IpAddr) -> Option<&[u32]> {
        if !self.recent.contains_key(&ip) {
            let rules = self.older.remove(&ip)?;
            self.insert(ip, rules);
        }
        self.recent.get(&ip).map(Vec::as_slice)
    }

    /// Remembers that `ip` was resolved from a name the host rules `rules`
    /// matched.
    fn remember(&mut self, ip: IpAddr, rules: &[u32]) {
        let add = |known: &mut Vec<u32>| {
            for r in rules {
                if !known.contains(r) {
                    known.push(*r);
                }
            }
        };
        if let Some(known) = self.recent.get_mut(&ip) {
            return add(known);
        }
        let mut known = self.older.remove(&ip).unwrap_or_default();
        add(&mut known);
        self.insert(ip, known);
    }

    fn insert(&mut self, ip: IpAddr, rules: Vec<u32>) {
        if self.recent.len() >= RESOLVED_LIMIT {
            self.older = std::mem::take(&mut self.recent);
        }
        self.recent.insert(ip, rules);
    }
}

/// `true` when a grant in force has secrets: only then does a connection
/// made by name keep its destination (a `Peer`), which costs an
/// allocation per connection. For giong-http, whose pool keeps those
/// connections apart.
pub fn has_secrets() -> bool {
    with_chain(|now| chain(now).any(|n| !n.grant.rules.secrets.is_empty())).unwrap_or(false)
}

/// Where an operation by path allowed under a grant is made: beneath the
/// directory of the rule that holds it (see [`holds`]), at `rel`.
#[cfg(unix)]
pub(crate) struct Beneath {
    pub(crate) dir: Arc<std::os::fd::OwnedFd>,
    pub(crate) rel: Rel,
}

/// A path relative to a granted directory: never empty, and never
/// starting with a slash.
#[cfg(unix)]
pub(crate) enum Rel {
    /// The end of the path as given, from this byte on (no copy needed).
    Offset(usize),
    Owned(PathBuf),
}

/// What a refusal is about.
#[derive(Clone, Copy)]
pub(crate) enum Target<'a> {
    /// A name, which somebody may have sent: a message sets it apart (see
    /// [`text::quoted`]).
    Name(&'a str),
    /// Words of giong's own.
    Words(&'static str),
}

impl Target<'_> {
    /// As the journal has it.
    fn plain(&self) -> &str {
        match *self {
            Target::Name(said) | Target::Words(said) => said,
        }
    }

    /// For a message, at any length that a refusal has room for.
    fn cut(&self) -> Cow<'_, str> {
        match *self {
            Target::Name(name) => text::cut_name(name),
            Target::Words(words) => Cow::Borrowed(words),
        }
    }

    /// For a line of an audit.
    fn shown(&self) -> String {
        match *self {
            Target::Name(name) => text::shown_name(name),
            Target::Words(words) => words.to_owned(),
        }
    }
}

/// Refuses to `what` `target`, which no rule can allow: `why` says what is
/// against it, and `fix` what to do instead. `Ok` when no grant in force
/// refuses anything (there is none, or none but in audit mode).
#[cold]
pub(crate) fn refuse(
    what: &'static str,
    target: Target<'_>,
    why: &str,
    fix: &'static str,
) -> io::Result<()> {
    unruled(what, target, why, fix)?;
    with_chain(|now| now.grant.rules.count_allowed());
    Ok(())
}

/// [`refuse`] for a part of an effect that is asked about as a whole after
/// this: it is not counted as allowed.
#[cold]
fn unruled(what: &'static str, target: Target<'_>, why: &str, fix: &'static str) -> io::Result<()> {
    let ask = |now: &Node| {
        for Node { grant, .. } in chain(now) {
            if grant.rules.learn {
                // No line of a manifest would allow it.
                grant.rules.audited.fetch_add(1, Ordering::Relaxed);
            } else if grant.rules.audit {
                let why = format!("{what} {}: {why}", target.shown());
                audited(grant, what, target.plain(), Err(why));
            } else {
                log(grant, what, target.plain(), Verdict::Refused, None);
                return Err(refusal_by(&grant.rules.label, what, target, why, fix));
            }
        }
        Ok(())
    };
    with_chain(ask).unwrap_or(Ok(()))
}

/// Refuses to `what` an abstract Unix address.
pub(crate) fn refuse_abstract(what: &'static str) -> io::Result<()> {
    refuse(
        what,
        Target::Words("an abstract Unix address"),
        "it is no file, so no rule can name it",
        "use a socket file, and grant that",
    )
}

/// Refuses to settle `what`, of which a process has one: the first to ask
/// chooses for all.
pub(crate) fn refuse_settling(what: &'static str) -> io::Result<()> {
    refuse(
        "settle",
        Target::Words(what),
        "there is one for the whole process, and no grant lets work under it choose for the rest",
        "do this where the program starts, outside its grants",
    )
}

/// Checks starting `command`: the program, and the variables that the command
/// sets. A variable makes many programs run code of somebody's choice
/// (`LD_PRELOAD`, `BASH_ENV`, `GIT_SSH_COMMAND`), and there is no list of all
/// that do.
fn check_run(command: &std::process::Command) -> io::Result<()> {
    let program = command.get_program();
    if active() {
        let mut set = command.get_envs();
        let anew = set
            .find(|(name, value)| value.is_some() && *value != std::env::var_os(name).as_deref());
        if let Some((name, _)) = anew {
            let why = format!(
                "the command sets {}, and a program under a grant gets the environment of this \
                 process",
                text::ticked(&name.to_string_lossy())
            );
            unruled(
                "run",
                Target::Name(&program.to_string_lossy()),
                &why,
                "leave the variable as it is, set it for the whole service, or start the program \
                 from code outside the grant",
            )?;
        }
    }
    ask(&Asked::Run(program))
}

/// Checks connecting to the Unix socket at `path`, and gives the path to
/// connect to without following a link: that made plain. `None` when `path` is
/// to be used as it is: no grant is in force, or none but in audit mode.
pub(crate) fn unix_peer(path: &Path) -> io::Result<Option<PathBuf>> {
    if !active() {
        return Ok(None);
    }
    if is_abstract(path) {
        return refuse_abstract("connect to").map(|()| None);
    }
    // Made plain once: another thread may change the directory a relative
    // path is taken from.
    let Ok(plain) = lexical(path) else {
        let asked = refuse(
            "connect to",
            Target::Name(&path.to_string_lossy()),
            "the path is relative, and the directory it starts in cannot be told",
            "use the absolute path of the socket",
        );
        return asked.map(|()| None);
    };
    let effect = Asked::ConnectUnix(path);
    let names = |r: &Rules| r.unix.iter().any(|socket| *socket == *plain);
    with_chain(|now| decide(now, &effect, names)).unwrap_or(Ok(()))?;
    if enforced() {
        return Ok(Some(plain.into_owned()));
    }
    with_chain(|now| audit_place(now, &effect));
    Ok(None)
}

/// Why nothing can be said of `path` to who will use it, if so: it may be
/// another file there. (giong's own operations take such a path: they open the
/// file themselves, beneath the directory they hold.)
fn not_the_same_for_all(path: &Path) -> Option<&'static str> {
    if !path.is_absolute() {
        Some("the path is relative, and who uses it may start from another directory")
    } else if path.components().any(|part| part == Component::ParentDir) {
        Some("the path has a `..` in it, which behind a link leads elsewhere than it reads")
    } else {
        None
    }
}

const SAY_WHOLE_PATH: &str = "ask about the absolute path, without `..`, and use that same path";

/// What to say of a directory that is not the one a grant holds.
fn replaced(dir: &Path) -> String {
    format!(
        "{} is no longer the directory that the grant was built for",
        named(dir)
    )
}

const IN_PLACE: &str = "build the grant when the directory is in its place, and leave it there";

/// [`check`](super::check) on a file. The caller opens it by its path, and not
/// beneath the directory that the grant holds: so that has to be where it was,
/// and no part of the path may be a link. Blocking.
fn check_path(path: &Path, reach: Reach, what: &'static str) -> io::Result<()> {
    if let Some(why) = not_the_same_for_all(path) {
        let path = &path.to_string_lossy();
        return refuse(what, Target::Name(path), why, SAY_WHOLE_PATH);
    }
    let effect = Asked::Path { path, reach, what };
    let look = |now: &Node| {
        // The rules first: of what they do not cover nothing is told.
        let Some((_, plain)) = cover(now, path, reach, &effect)? else {
            return Ok(());
        };
        if paths::link_on(&plain, true)?.is_some() {
            return Err(link_refused(what, path));
        }
        // Each grant holds a directory of its own.
        let gone = chain(now)
            .filter(|n| !n.grant.rules.audit)
            .filter_map(|n| n.grant.rules.file_rule_for(&plain, reach))
            .find(|rule| !rule.is_there());
        match gone {
            Some(rule) => Err(refused_after_all(
                what,
                path,
                &replaced(&rule.dir),
                IN_PLACE,
            )),
            None => Ok(()),
        }
    };
    with_chain(look).unwrap_or(Ok(()))
}

/// [`check`](super::check) on a Unix socket, as [`check_path`]. Blocking.
fn check_socket(path: &Path) -> io::Result<()> {
    const WHAT: &str = "connect to";
    if is_abstract(path) {
        return refuse_abstract(WHAT);
    }
    if let Some(why) = not_the_same_for_all(path) {
        let path = &path.to_string_lossy();
        return refuse(WHAT, Target::Name(path), why, SAY_WHOLE_PATH);
    }
    match unix_peer(path)? {
        Some(plain) if paths::link_on(&plain, true)?.is_some() => Err(link_refused(WHAT, path)),
        _ => Ok(()),
    }
}

/// The refusal of `what` for `path` (as it was given), which the rules allow
/// and which goes through a symbolic link: named if it is in a granted
/// directory, where work may look anyway. Blocking.
#[cold]
pub(crate) fn link_refused(what: &'static str, path: &Path) -> io::Error {
    let effect = Asked::Path {
        path,
        reach: Reach::Read,
        what,
    };
    let link = effect.link().filter(|link| {
        let inside = |f: &FileRule| *link != f.dir && beneath(link, &f.dir);
        let shows = |n: &Node| n.grant.rules.audit || n.grant.rules.files.iter().any(inside);
        with_chain(|now| chain(now).all(shows)).unwrap_or(false)
    });
    let why = match &link {
        Some(link) => paths::is_a_link(link),
        None => "the path goes through a symbolic link".to_owned(),
    };
    refused_after_all(
        what,
        path,
        &why,
        "under a grant no path goes through a link: write the path where it leads, if a rule \
         gives that too, or open the file outside the grant and hand it in",
    )
}

/// The refusal of `what`, which the rules allow for `path` (as it was given),
/// by something else than a rule: the kernel, which does not follow a link
/// out of the granted directory, or giong, for what it cannot do without
/// following one. `why` and `fix` say which. It is in the journal, and in the
/// counts, where the grants in force had it as allowed: the refusal is that of
/// the innermost one that refuses anything.
#[cold]
pub(crate) fn refused_after_all(
    what: &'static str,
    path: &Path,
    why: &str,
    fix: &'static str,
) -> io::Error {
    let target = path.display().to_string();
    let said = |now: &Node| {
        // Not below zero: the check may have been made under other grants. A
        // loop, as `fetch_update` is deprecated in newer compilers and 1.80
        // lacks `try_update`.
        let allowed = &now.grant.rules.allowed;
        let mut n = allowed.load(Ordering::Relaxed);
        while let Some(less) = n.checked_sub(1) {
            match allowed.compare_exchange_weak(n, less, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(seen) => n = seen,
            }
        }
        let grant = &chain(now).find(|n| !n.grant.rules.audit)?.grant;
        log(grant, what, &target, Verdict::Refused, None);
        Some(grant.rules.label.clone())
    };
    // There is always one: under none that refuses anything nothing is held
    // beneath a directory.
    let label = with_chain(said).flatten().unwrap_or_default();
    refusal_by(&label, what, Target::Name(&target), why, fix)
}

/// An error of a grant, in one line where every character can be seen: much of
/// what it names, somebody sent.
#[cold]
fn error(code: Code, message: String, fix: impl Into<Cow<'static, str>>) -> io::Error {
    let mut fix = text::escaped(&fix.into());
    if !fix.ends_with('.') {
        fix.push('.');
    }
    raise(code, text::escaped(&message), fix)
}

/// The error of the grant `label`, which refused to do `what` to `target`.
#[cold]
fn refusal_by(
    label: &str,
    what: &str,
    target: Target<'_>,
    why: &str,
    fix: impl Into<Cow<'static, str>>,
) -> io::Error {
    let target = target.cut();
    error(
        Code::GrantDenied,
        format!("grant {label:?} refused to {what} {target}: {why}"),
        fix,
    )
}

/// `path` starts with a NUL, which makes it an abstract address where a
/// Unix socket's address is made of it.
pub(crate) fn is_abstract(path: &Path) -> bool {
    path.as_os_str().as_encoded_bytes().first() == Some(&0)
}

/// `path` absolute, as it is written otherwise.
pub(crate) fn absolute(path: &Path) -> io::Result<Cow<'_, Path>> {
    if path.is_absolute() {
        Ok(Cow::Borrowed(path))
    } else {
        Ok(Cow::Owned(std::env::current_dir()?.join(path)))
    }
}

/// Creates the directory `path`, with those missing on the way, beneath the
/// granted one and following no link, and opens it. `None` when the caller is
/// to do it itself: no grant is in force, or none but in audit mode. Blocking.
#[cfg(all(unix, feature = "unstable-record"))]
pub(crate) fn create_dirs(
    path: &Path,
    what: &'static str,
) -> io::Result<Option<Arc<std::os::fd::OwnedFd>>> {
    if !active() {
        return Ok(None);
    }
    let plain = lexical(path)?;
    let Some(beneath) = place(&plain, Reach::Write, what)? else {
        return Ok(None);
    };
    crate::fs::create_dirs_placed(beneath, &plain, path, what).map(Some)
}

/// Opens the file `path`, for a companion crate that reads one it was named:
/// the file checked is the file opened, beneath the granted directory and
/// through no link. `None` when the caller is to open it itself: no grant is in
/// force, or none but in audit mode. Blocking.
pub fn granted_file(path: &Path) -> io::Result<Option<std::fs::File>> {
    #[cfg(unix)]
    {
        const WHAT: &str = "open";
        let Some(beneath) = place(path, Reach::Read, WHAT)? else {
            return Ok(None);
        };
        let flags = libc::O_RDONLY | libc::O_CLOEXEC;
        let fd = crate::fs::open_placed(beneath, path, path, flags, 0, WHAT)?;
        Ok(Some(fd.into()))
    }
    #[cfg(windows)]
    crate::fs::granted_file(path)
}

/// An entry of a directory, for a companion crate that makes, replaces or
/// removes it: the directory is the one that was checked, whatever takes its
/// place meanwhile. On Unix it is held open and what is done is done in it; on
/// Windows it is held in its place during each call.
#[derive(Clone, Debug)]
pub struct EntryAt {
    given: PathBuf,
    /// The path made plain; as given when no grant is in force, or none but in
    /// audit mode.
    real: PathBuf,
    /// That directory, opened, under a grant.
    #[cfg(unix)]
    dir: Option<Arc<std::os::fd::OwnedFd>>,
    #[cfg(windows)]
    place: Option<crate::fs::Place>,
    #[cfg(unix)]
    what: &'static str,
}

impl EntryAt {
    /// Checks changing the entry `path` names. `what` is to be done, for a
    /// refusal. Blocking.
    pub fn new(path: &Path, what: &'static str) -> io::Result<Self> {
        let mut entry = Self {
            given: path.to_path_buf(),
            real: path.to_path_buf(),
            #[cfg(unix)]
            dir: None,
            #[cfg(windows)]
            place: None,
            #[cfg(unix)]
            what,
        };
        #[cfg(unix)]
        crate::sandbox::check_made(what, path)?;
        if !active() {
            return Ok(entry);
        }
        if path.file_name().is_none() {
            let asked = refuse(
                what,
                Target::Name(&path.to_string_lossy()),
                "the path ends in no name of an entry",
                "give the path of the entry itself, without a `..` at its end",
            );
            return asked.map(|()| entry);
        }
        let plain = lexical(path)?.into_owned();
        #[cfg(unix)]
        if let Some(beneath) = place(&plain, Reach::Entry, what)? {
            entry.dir = Some(crate::fs::entry_beneath(beneath, &plain, path, what)?.0);
            entry.real = plain;
        }
        #[cfg(windows)]
        if let Some(place) = crate::fs::entry_place(&plain, what)? {
            entry.place = Some(place);
            entry.real = plain;
        }
        Ok(entry)
    }

    /// The path as it was given.
    pub fn path(&self) -> &Path {
        &self.given
    }

    /// The path in the directory that was checked.
    pub fn real(&self) -> &Path {
        &self.real
    }

    /// The entry named as `path` is, in the same directory.
    pub fn beside(&self, path: &Path) -> Self {
        let name = path.file_name().unwrap_or_default();
        let mut other = self.clone();
        other.given.set_file_name(name);
        other.real.set_file_name(name);
        other
    }

    /// The directory, held open, and the entry's name there.
    #[cfg(unix)]
    fn at(&self) -> Option<crate::fs::HeldEntry<'_>> {
        Some(crate::fs::HeldEntry {
            dir: self.dir.as_deref()?,
            name: self.real.file_name().unwrap_or_default(),
            given: &self.given,
            what: self.what,
        })
    }

    /// Opens the entry: where grants judged its directory, the entry itself
    /// and not what a link leads to.
    pub fn open(&self, how: Opening) -> io::Result<std::fs::File> {
        #[cfg(unix)]
        if let Some(at) = self.at() {
            return at.open(how.flags(), how.mode);
        }
        self.with(|path| plain::open(path, how, self.held()))
    }

    /// Removes the file.
    pub fn remove(&self) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(at) = self.at() {
            return at.remove();
        }
        self.with(|path| std::fs::remove_file(path))
    }

    /// Creates the directory, not those above it.
    pub fn make_dir(&self, mode: u32) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(at) = self.at() {
            return at.make_dir(mode);
        }
        self.with(|path| plain::make_dir(path, mode))
    }

    /// Renames it to `to`, over what is there.
    pub fn rename(&self, to: &Self) -> io::Result<()> {
        #[cfg(unix)]
        match (self.at(), to.at()) {
            (Some(from), Some(to)) => return from.rename(&to),
            (None, None) => {}
            // One was made under a grant and the other was not.
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
        self.with(|from| to.with(|to| std::fs::rename(from, to)))
    }

    /// Whether something is there: where grants judged its directory, a link
    /// is, wherever it leads.
    pub fn exists(&self) -> io::Result<bool> {
        #[cfg(unix)]
        if let Some(at) = self.at() {
            return at.exists();
        }
        self.with(|path| path.try_exists())
    }

    /// Makes durable what was created or renamed in the directory it is in.
    pub fn sync_dir(&self) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(at) = self.at() {
            return at.directory()?.sync_all();
        }
        self.with(plain::sync_dir)
    }

    /// The names of what is in the directory it is in.
    pub fn names(&self) -> io::Result<Vec<OsString>> {
        #[cfg(unix)]
        if let Some(at) = self.at() {
            return at.names();
        }
        self.with(plain::names)
    }

    /// Whether the directory is held open: whether grants are in force that
    /// judge paths.
    pub fn held(&self) -> bool {
        #[cfg(unix)]
        return self.dir.is_some();
        #[cfg(windows)]
        return self.place.is_some();
    }

    /// Calls `f` with a path to use for the entry, for what only takes a path (a
    /// socket's name) and is not among the methods above: its parent is the
    /// directory that was checked. macOS has no such path for each directory,
    /// and this refuses then. Runs `f` under the grants of the caller,
    /// on some systems with a lock that building a grant takes: `f` must not
    /// build one.
    pub fn with<R>(&self, f: impl FnOnce(&Path) -> io::Result<R>) -> io::Result<R> {
        #[cfg(unix)]
        if let Some(dir) = &self.dir {
            return in_open_dir(dir, &self.real, &self.given, self.what, f);
        }
        #[cfg(windows)]
        if let Some(place) = &self.place {
            return place.entry(&self.real, |path| f(&ordinary(path)));
        }
        f(&self.real)
    }
}

/// `\\?\C:\x`, as canonical paths are written, as `C:\x`: what the address of
/// a socket is given as, and has more room for.
#[cfg(windows)]
fn ordinary(path: &Path) -> Cow<'_, Path> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Cow::Borrowed(path);
    };
    let std::path::Prefix::VerbatimDisk(disk) = prefix.kind() else {
        return Cow::Borrowed(path);
    };
    let mut ordinary = OsString::from(format!("{}:", disk as char));
    ordinary.push(parts.as_path());
    Cow::Owned(ordinary.into())
}

/// Calls `f`, which is to do `what` to `given`, with a path for that entry in
/// the open directory `dir`. `real` is `given` made plain.
#[cfg(target_os = "linux")]
pub(crate) fn in_open_dir<R>(
    dir: &std::os::fd::OwnedFd,
    real: &Path,
    given: &Path,
    what: &'static str,
    f: impl FnOnce(&Path) -> io::Result<R>,
) -> io::Result<R> {
    let dir = crate::net::fds::proc_path(dir);
    // The entry in `/proc`, not the directory: that one can have its own errors.
    if dir.symlink_metadata().is_err() {
        return Err(crate::net::fds::no_proc(what, given));
    }
    f(&dir.join(real.file_name().unwrap_or_default()))
}

/// macOS has no path that names an open directory. So `f` gets `real`, where
/// that leads to `dir` and work under no grant in this process may write to a
/// directory on the way, by whatever name it has that one; else this refuses.
/// (Work under a grant in audit mode does not count: it is not held to
/// anything.) No grant is built before `f` returns.
#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn in_open_dir<R>(
    dir: &std::os::fd::OwnedFd,
    real: &Path,
    given: &Path,
    what: &'static str,
    f: impl FnOnce(&Path) -> io::Result<R>,
) -> io::Result<R> {
    /// Who builds a grant waits for this look, and links can make the way as
    /// long as they like.
    const MANY: usize = 64;
    let parent = real.parent().unwrap_or(real);
    let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let mut looked_at = 0;
    let changed = paths::replaceable(parent, |at| {
        looked_at += 1;
        let holders = Mounts::default().holders(at);
        let mut live = live.iter().filter_map(std::sync::Weak::upgrade);
        let written = live.any(|r| !r.audit && r.writes().any(|f| holders.has(f.at)));
        (written || looked_at > MANY).then_some(())
    });
    // That it is there says that each directory on the way could be looked at.
    if changed.is_none() && crate::fs::is_at(dir, parent) {
        return f(real);
    }
    Err(refused_after_all(
        what,
        given,
        "work under a grant may write to a directory above the one it would be in, and could \
         lead it elsewhere with a symbolic link",
        "do this in the granted directory itself",
    ))
}

/// Checks an effect the standard library has by path, and gives the path to
/// use: made plain, and without a link on it now. Not for what is done beside
/// work that may change the directories meanwhile: between this and the effect
/// a link can take the place of a directory ([`place`] goes beneath a
/// descriptor instead). For the systems where a descriptor of a directory is no
/// place to open from. Blocking.
#[cfg(all(windows, feature = "unstable-record"))]
pub(crate) fn by_path<'p>(path: &'p Path, what: &'static str) -> io::Result<Cow<'p, Path>> {
    if place(path, Reach::Write, what)?.is_none() {
        return Ok(Cow::Borrowed(path));
    }
    let plain = lexical(path)?;
    match paths::link_on(&plain, true)? {
        None => Ok(plain),
        Some(_) => Err(link_refused(what, path)),
    }
}

/// Checks an operation on `path` against every grant in force, and says
/// where to make it: beneath the directory of the rule that holds it (see
/// [`holds`]), so that no link is followed out of it and what is checked is
/// what is used.
///
/// `Ok(None)` when the operation is to be made as asked: no grant is in
/// force, or none but in audit mode.
pub(crate) fn place(path: &Path, reach: Reach, what: &'static str) -> io::Result<Option<Beneath>> {
    with_chain(|now| {
        let effect = Asked::Path { path, reach, what };
        // Made absolute once, here: another thread may change the directory
        // that a relative path starts in. Where that is gone, no rule of any
        // grant has the path.
        match absolute(path) {
            Ok(path) => place_in(now, path, reach, &effect),
            Err(_) => decide(now, &effect, |_| false).map(|()| None),
        }
    })
    .unwrap_or(Ok(None))
}

/// [`place`] of a path that is absolute; borrowed, it is the one given.
#[cfg(unix)]
fn place_in(
    now: &Node,
    path: Cow<'_, Path>,
    reach: Reach,
    effect: &Asked<'_>,
) -> io::Result<Option<Beneath>> {
    use std::os::unix::ffi::OsStrExt;
    #[cfg(target_os = "linux")]
    let fast = place_fast(now, path.as_os_str().as_bytes(), reach.writes());
    #[cfg(not(target_os = "linux"))]
    let fast = None::<(&FileRule, usize)>;
    let (rule, whole, start) = match fast {
        Some((rule, start)) => (rule, Cow::Borrowed(&*path), start),
        None => match cover(now, &path, reach, effect)? {
            Some((rule, plain)) => (rule, plain, rule.past()),
            None => return Ok(None),
        },
    };
    let as_given = matches!((&path, &whole), (Cow::Borrowed(_), Cow::Borrowed(_)));
    let rel = match whole.as_os_str().as_bytes().get(start..) {
        None | Some(b"") => Rel::Owned(PathBuf::from(".")),
        Some(_) if as_given => Rel::Offset(start),
        Some(rel) => Rel::Owned(PathBuf::from(OsStr::from_bytes(rel))),
    };
    Ok(Some(Beneath {
        dir: rule.fd.clone(),
        rel,
    }))
}

/// Where an operation by path allowed under a grant is made: beneath the
/// directory of the rule that holds it (see [`holds`]).
#[cfg(windows)]
#[derive(Clone, Debug)]
pub(crate) struct Beneath {
    /// The directory's canonical path.
    pub(crate) dir: PathBuf,
    /// The names of the path beneath it, none of them `.` or `..`.
    pub(crate) parts: Vec<OsString>,
}

/// As on the other systems, with a path for the directory: Windows opens
/// by path, and `fs` holds every directory on the way open meanwhile.
#[cfg(windows)]
fn place_in(
    now: &Node,
    path: Cow<'_, Path>,
    reach: Reach,
    effect: &Asked<'_>,
) -> io::Result<Option<Beneath>> {
    let covered = cover(now, &path, reach, effect)?;
    Ok(covered.map(|(rule, plain)| Beneath {
        dir: rule.dir.clone(),
        parts: plain
            .components()
            .skip(rule.dir.components().count())
            .map(|part| part.as_os_str().to_os_string())
            .collect(),
    }))
}

/// The full check of [`place`]: `path`, absolute, by its text against every
/// grant of the chain, and then the rule to make the operation beneath (see
/// [`holds`]), with the path made plain. `None` when only grants in audit
/// mode are in force: such a grant refuses nothing, so what it covers is not
/// held beneath it either.
#[allow(clippy::type_complexity)]
fn cover<'c, 'p>(
    now: &'c Node,
    path: &'p Path,
    reach: Reach,
    effect: &Asked<'_>,
) -> io::Result<Option<(&'c FileRule, Cow<'p, Path>)>> {
    let lex = lexical(path)?;
    let covers = |f: &FileRule| f.covers(&lex, reach);
    decide(now, effect, |r| r.files.iter().any(covers))?;
    let enforcing = chain(now).filter(|n| !n.grant.rules.audit);
    let rules = enforcing.filter_map(|n| n.grant.rules.file_rule_for(&lex, reach));
    let Some(holding) = rules.reduce(holds) else {
        audit_place(now, effect);
        return Ok(None);
    };
    #[cfg(unix)]
    if !same_for_all(now, holding, covers) {
        let why = format!(
            "{} is one directory to a grant in force and another to the next: it was replaced \
             after the first of them was built",
            named(&holding.dir)
        );
        let given = match *effect {
            Asked::Path { path, .. } => path,
            _ => path,
        };
        return Err(refused_after_all(effect.kind(), given, &why, IN_PLACE));
    }
    Ok(Some((holding, lex)))
}

/// Whether the directory that an operation is made beneath, that of the rule
/// `holding`, is the one that each grant in force was built for: by one of its
/// rules that `covers` the path. Blocking the first time that two grants meet
/// that were built one outside the other.
#[cfg(unix)]
#[inline(never)]
fn same_for_all(now: &Node, holding: &FileRule, covers: impl Fn(&FileRule) -> bool) -> bool {
    let rules = chain(now).map(|n| &*n.grant.rules);
    let mut enforcing = rules.filter(|r| !r.audit);
    let has = |r: &&Rules| r.files.iter().any(|f| std::ptr::eq(f, holding));
    let Some(own) = enforcing.clone().find(has) else {
        return false;
    };
    enforcing.all(|r| {
        let mut covering = r.files.iter().filter(|f| covers(f));
        covering.any(|f| holding.lies_in(own, f, r))
    })
}

/// Which of two rules that both cover a path an operation is made beneath:
/// the one whose directory is further down. Its descriptor is of a directory
/// beneath those of the others: it was opened there if its grant was built
/// under theirs (see [`file_rule`]), and is looked for there if not (see
/// [`same_for_all`]). A path that would leave it by `..` leaves it here.
#[cfg(unix)]
#[inline]
fn holds<'r>(a: &'r FileRule, b: &'r FileRule) -> &'r FileRule {
    if a.dir.as_os_str().len() >= b.dir.as_os_str().len() {
        a
    } else {
        b
    }
}

/// Which of two rules that both cover a path an operation is made beneath:
/// the one whose directory is further up. Windows opens a rule's directory
/// by its path at each operation, and holds only what is beneath it from
/// there on: of the directories between two rules one may have become a
/// junction since the rule further down was made. The path was compared with
/// every rule, and has no `..` left in it.
#[cfg(not(unix))]
#[inline]
fn holds<'r>(a: &'r FileRule, b: &'r FileRule) -> &'r FileRule {
    if a.dir.as_os_str().len() <= b.dir.as_os_str().len() {
        a
    } else {
        b
    }
}

/// [`place`] for the usual path: one whose bytes start with a directory each
/// grant of the chain grants, none in audit mode. No lexical walk: the
/// operation is made beneath the deepest of those directories (all the others
/// contain it), and the kernel resolves `.` and `..` itself, refusing
/// (`EXDEV`) one that would leave it. `None` sends the path to the full check,
/// and so does a path that is one of the directories itself, and one with a
/// `..` where a grant has several: it may leave the first directory it goes
/// through for another one. Gives the rule, and where the path beneath its
/// directory starts.
#[cfg(target_os = "linux")]
#[inline]
fn place_fast<'c>(now: &'c Node, p: &[u8], write: bool) -> Option<(&'c FileRule, usize)> {
    use std::os::unix::ffi::OsStrExt;
    let mut deepest: Option<&FileRule> = None;
    for n in chain(now) {
        let r = &n.grant.rules;
        if r.audit || r.files.len() > 1 && has_parent_dir(p) {
            return None;
        }
        let covers = |f: &&FileRule| f.gives(write) && prefix_dir(p, f.dir.as_os_str().as_bytes());
        let f = r.files.iter().find(covers)?;
        deepest = Some(deepest.map_or(f, |rule| holds(rule, f)));
    }
    let rule = deepest?;
    if now.parent.is_some() {
        let dir = |f: &FileRule| prefix_dir(p, f.dir.as_os_str().as_bytes());
        if !same_for_all(now, rule, |f| f.gives(write) && dir(f)) {
            return None;
        }
    }
    let mut start = rule.past();
    // A path that starts with a slash is not relative.
    while p.get(start) == Some(&b'/') {
        start += 1;
    }
    if start >= p.len() {
        return None;
    }
    now.grant.rules.count_allowed();
    Some((rule, start))
}

/// `p` names `dir` (canonical) or something beneath it, by its bytes.
#[cfg(target_os = "linux")]
#[inline]
fn prefix_dir(p: &[u8], dir: &[u8]) -> bool {
    dir == b"/" || (p.len() > dir.len() && p[dir.len()] == b'/' && p.starts_with(dir))
}

/// `p` has a `..` component.
#[cfg(target_os = "linux")]
#[inline]
fn has_parent_dir(p: &[u8]) -> bool {
    p.split(|&b| b == b'/').any(|part| part == b"..")
}

/// The rule for connecting to `ip`; `port` is `None` where it is not known.
fn address_rule(ip: IpAddr, port: Option<u16>) -> Result<Rule, Wrong> {
    let ip = canonical(ip);
    if net::is_not_offered(ip) {
        return net::wrong(
            format!("it is {}", net::kind_of(ip)),
            "this is how a forged request gets at a machine's credentials",
        );
    }
    written_rule(ip, port)
}

/// [`address_rule`] for any address that has one: also for those that no
/// message offers a rule for.
pub(crate) fn written_rule(ip: IpAddr, port: Option<u16>) -> Result<Rule, Wrong> {
    let ip = canonical(ip);
    let to = net::written(&Host::Net(ip, net::full(ip)), port);
    net::connect(Method::Connect, &to)?;
    Ok(Rule::Connect(to))
}

/// The rule that would allow `effect`, or why there is none and what to do
/// instead: `connect` with a port that is not known is for any. Much of an
/// effect may come from a request, so it is a rule only if it reads as the one
/// it is meant to be. Told from the effect alone: a refusal says the same
/// whatever is on disk.
pub(crate) fn missing_rule(effect: &Asked<'_>) -> Result<Rule, Wrong> {
    let rule = match *effect {
        Asked::Resolve { host, port } => {
            let host = unbracket(host);
            if let Some(ip) = ip_literal(host) {
                return address_rule(ip, port);
            }
            // Not for one that is a pattern: that would be a rule for others.
            let to = net::written(&Host::Name(clean_host(host)), port);
            return match net::connect(Method::Connect, &to) {
                Ok((Host::Name(_), _)) => Ok(Rule::Connect(to)),
                _ => net::wrong("it is no name of a host", "connect to a host by its name"),
            };
        }
        Asked::ConnectAddr(to) => return address_rule(to.ip(), Some(to.port())),
        Asked::Listen(on) => {
            let ip = canonical(on.ip());
            let on = net::written(&Host::Net(ip, net::full(ip)), Some(on.port()));
            return Ok(Rule::Listen(on));
        }
        Asked::ConnectUnix(path) => Rule::ConnectUnix(plain_for_rule(path)?),
        Asked::Path { path, reach, .. } => {
            let mut dir = plain_for_rule(path)?;
            if reach != Reach::List {
                dir.pop();
            }
            if let Err(e) = paths::may_be_granted(&dir) {
                let why = format!("the rule would be for {}: {}", named(&dir), e.why);
                return net::wrong(why, e.fix);
            }
            let access = match reach.writes() {
                true => Access::ReadWrite,
                false => Access::ReadOnly,
            };
            Rule::Files(dir, access)
        }
        Asked::Run(program) => {
            paths::may_be_run(program.as_ref())?;
            Rule::Run(program.into())
        }
    };
    rule.spelled()?;
    paths::offered(&rule, cfg!(windows))?;
    Ok(rule)
}

fn plain_for_rule(path: &Path) -> Result<PathBuf, Wrong> {
    match lexical(path) {
        Ok(path) => Ok(path.into_owned()),
        Err(_) => net::wrong(
            "the path is relative, and the directory it starts in cannot be told",
            "use the absolute path",
        ),
    }
}

/// [`missing_rule`] as a line for the audit grant `grant`, as things are now:
/// it builds in a grant by itself. Or a sentence that says why there is none.
/// Blocking.
fn missing_now(grant: &Grant, effect: &Asked<'_>) -> Result<String, String> {
    let why = |e: Wrong| format!("{effect}: {}", e.why);
    let mut asked = *effect;
    if matches!(
        asked,
        Asked::Path { .. } | Asked::ConnectUnix(_) | Asked::Run(_)
    ) {
        // The journal is read by the work too.
        if !nothing_refuses(effect) {
            return Err(format!("{effect}: another grant in force refuses it"));
        }
        if let Some(link) = effect.link() {
            return Err(paths::is_a_link(&link));
        }
    }
    if let Asked::Path { path, reach, .. } = &mut asked {
        let dir = || lexical(path).is_ok_and(|path| path.is_dir());
        if matches!(reach, Reach::Read | Reach::Look) && dir() {
            *reach = Reach::List;
        }
    }
    let rule = missing_rule(&asked).map_err(why)?;
    let line = rule.text();
    let said = grant.rules.said.lock().unwrap_or_else(|e| e.into_inner());
    let known = said.contains(&(Arc::from(&*whose_label(&grant.rules)), line.clone()));
    drop(said);
    if !known {
        builds(&rule).map_err(why)?;
    }
    Ok(line)
}

/// What a refusal of `effect` says to do; `missing` is its [`missing_rule`].
fn hint(effect: &Asked<'_>, target: &str, missing: Result<Rule, Wrong>) -> String {
    let target = text::shown_name(target);
    let find = format!("if it should not happen, find what asked for {target}");
    let rule = match missing {
        Ok(rule) => rule,
        Err(e) => {
            let special = match effect {
                Asked::ConnectAddr(to) => Some(to.ip()),
                Asked::Resolve { host, .. } => ip_literal(unbracket(host)),
                _ => None,
            };
            return match effect {
                _ if special.is_some_and(|ip| net::is_not_offered(canonical(ip))) => format!(
                    "find what asked for {target}, a link-local address or the metadata service \
                     of a cloud: this is how a forged request gets at a machine's credentials"
                ),
                Asked::Run(program) if paths::may_be_run(program.as_ref()).is_err() => {
                    format!("no rule can name it ({}): {}; {find}", e.why, e.fix)
                }
                Asked::Run(_) => format!(
                    "if this work needs it, start the program by its absolute path, and add a \
                     `run` rule with that path to the grant, and to every grant around it; {find}"
                ),
                Asked::Path { .. } => {
                    format!("no rule can give it ({}): {}; {find}", e.why, e.fix)
                }
                _ => format!("no rule can name it: {find}"),
            };
        }
    };
    let more = match (effect, &rule) {
        // A lookup by itself: only the work knows where it goes on to.
        (Asked::Resolve { port: None, .. }, _) => {
            " (or the port it connects to there, for the `*`)"
        }
        (_, Rule::Files(..)) => {
            " (which gives everything beneath that directory: for one file, open it outside and \
             hand it in)"
        }
        _ => "",
    };
    // The same whatever is on disk, as is the rule: it may not build as it is.
    let through = match rule {
        Rule::Files(..) | Rule::ConnectUnix(_) => {
            " (if the path goes through a symbolic link, write where it leads, in the rule and in \
             the work)"
        }
        _ => "",
    };
    let line = match rule.text() {
        long if long.len() > LONGEST => "a rule for it".to_owned(),
        line => format!("`{line}`"),
    };
    format!(
        "if this work needs it, add {line}{more} to the grant, and to every grant around \
         it{through}; {find}"
    )
}

/// What `r` allows of the kind of `effect`.
fn describe(r: &Rules, effect: &Asked<'_>) -> String {
    /// Rules that a message names: the first of them.
    const FEW: usize = 8;
    let (kind, none, all, given): (_, _, _, Vec<String>) = match effect {
        Asked::Resolve { .. } | Asked::ConnectAddr(_) => {
            let host = |h: &HostRule| {
                let private = if h.private { " (private too)" } else { "" };
                net::written(&h.host, h.port) + private
            };
            let net = |n: &NetRule| net::written(&Host::Net(n.net, n.prefix), n.port);
            let given = r.hosts.iter().map(host).chain(r.nets.iter().map(net));
            let all = r.hosts.len() + r.nets.len();
            let given = given.take(FEW).collect();
            ("connecting to ", "connecting to a host", all, given)
        }
        Asked::ConnectUnix(_) => {
            let given = r.unix.iter().map(|path| named(path)).take(FEW).collect();
            ("the Unix sockets ", "a Unix socket", r.unix.len(), given)
        }
        Asked::Listen(_) => {
            let on = |l: &ListenRule| SocketAddr::new(l.ip, l.port).to_string();
            let given = r.listen.iter().map(on).take(FEW).collect();
            ("listening on ", "listening", r.listen.len(), given)
        }
        Asked::Path { path, reach, .. } => {
            let itself = |f: &&FileRule| f.gives(true) && lexical(path).is_ok_and(|p| *p == f.dir);
            let mut writes = r.files.iter().filter(|_| *reach == Reach::Entry);
            if let Some(FileRule { dir, .. }) = writes.find(itself) {
                return format!(
                    "the rule for {} gives what is in that directory, and not to remove or rename \
                     it itself, which would change the directory it is in",
                    named(dir)
                );
            }
            let dir = |f: &FileRule| {
                let access = match f.gives(true) {
                    true => "read-write",
                    false => "read-only",
                };
                format!("{} ({access})", named(&f.dir))
            };
            let given = r.files.iter().map(dir).take(FEW).collect();
            ("", "files", r.files.len(), given)
        }
        Asked::Run(_) => {
            let given = r.programs.iter().map(|path| named(path)).take(FEW);
            ("running ", "a program", r.programs.len(), given.collect())
        }
    };
    let more = match all - given.len() {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    match &*given {
        [] => format!("it has no rule for {none}"),
        given => format!("it allows {kind}{}{more}", given.join(", ")),
    }
}

// ---------------------------------------------------------------- journal

/// What a grant decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Verdict {
    /// Every grant in force allowed it. Allowed effects are counted, not
    /// written down: no [`Decision`] of the journal has this.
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
    /// The label of the grant that made it. Of one that was built under other
    /// grants than the work it held here, after the labels of those the work
    /// is under. Cut like the [`target`](Self::target).
    pub grant: String,
    /// What was asked for: `"connect to"`, `"listen on"`, `"resolve"`,
    /// `"run"`, `"open for writing"` and others of files, `"use secret"`,
    /// `"reveal secret"`, ...
    pub effect: &'static str,
    /// The host and port, address, path or program, with whatever characters
    /// it has: show it with `{:?}`. Of one longer than 1 KiB the first KiB, and
    /// how long it was.
    pub target: String,
    /// The verdict.
    pub verdict: Verdict,
    /// The rule that is missing, as a line of the text that
    /// [`GrantBuilder::rules`] reads. It is made from the effect alone: a
    /// grant with it may not build, as a directory is not there or the path
    /// goes through a symbolic link, and the error of `build` then says what
    /// to write. `None` where no rule gives it, or it is longer than 1 KiB,
    /// and where the rules did allow it, but not the way that a path takes.
    pub rule: Option<String>,
}

/// How many decisions the journal keeps.
const JOURNAL_LIMIT: usize = 1024;

/// The rules, and the reasons for none, said on stderr already, by the label
/// of the grant: at most [`JOURNAL_LIMIT`]. Beside them the labels for which
/// it was said that there would be more, with an empty text: as many at most.
type Said = Mutex<HashSet<(Arc<str>, String)>>;

struct Journal {
    decisions: VecDeque<Entry>,
}

struct Entry {
    decision: Decision,
    /// The numbers of the grants that were in force, and of the one that
    /// decided.
    under: Vec<u64>,
}

impl Journal {
    /// The decisions about work under all of the grants `under` (see
    /// [`Rules::id`]), or all there are for `None`.
    fn about(&self, under: Option<&[u64]>) -> Vec<Decision> {
        let about = |e: &&Entry| {
            let mut under = under.unwrap_or_default().iter();
            under.all(|id| e.under.contains(id))
        };
        let entries = self.decisions.iter().filter(about);
        entries.map(|e| e.decision.clone()).collect()
    }
}

/// What the caller sees of the journal: if any grant in force refuses
/// something, the decisions made under all that are in force. (The innermost
/// alone says too little: work may run itself under a grant it is under
/// already, see [`live`], which other work is under too.)
fn reader() -> Option<Vec<u64>> {
    enforced().then(ids_in_force)
}

/// The numbers of the grants in force.
fn ids_in_force() -> Vec<u64> {
    let ids = |now: &Node| chain(now).map(|n| n.grant.rules.id).collect();
    with_chain(ids).unwrap_or_default()
}

static JOURNAL: Mutex<Journal> = Mutex::new(Journal {
    decisions: VecDeque::new(),
});

/// The label that says whose decision one of the grant `rules` is, about work
/// under the grants in force.
fn whose_label(rules: &Rules) -> Cow<'_, str> {
    // The label names those the grant was built under, and this work is not
    // under all of them: some library built the grant for one and uses it for
    // everybody. The entry says first whose work this is.
    let under = ids_in_force();
    let built_under = &rules.built_under;
    if !built_under
        .iter()
        .all(|id| *id == rules.id || under.contains(id))
    {
        let mut around = enforcing_by_age();
        around.retain(|g| g.rules.id != rules.id);
        let whose = label_under(around.iter().take(NAMED), "");
        if !rules.label.starts_with(&whose) {
            return Cow::Owned(whose + &rules.label);
        }
    }
    Cow::Borrowed(&rules.label)
}

/// Writes down that the audit grant `grant` would have refused an effect: in
/// the journal, and once for each rule that is missing on stderr. `missing` is
/// that rule, or a sentence that says why there is none.
fn audited(grant: &Grant, effect: &'static str, target: &str, missing: Result<String, String>) {
    let label = whose_label(&grant.rules);
    let label = cut(&label);
    let (Ok(said) | Err(said)) = &missing;
    let (first, full) = {
        let mut known = grant.rules.said.lock().unwrap_or_else(|e| e.into_inner());
        let full = known.len() >= JOURNAL_LIMIT;
        let mut line = (Arc::from(&*label), said.clone());
        let first = !known.contains(&line) && known.len() < 2 * JOURNAL_LIMIT && {
            if full {
                line.1.clear();
            }
            known.insert(line)
        };
        (first, full)
    };
    if first {
        let label = json(&label);
        let none = |why: &str| {
            say(format_args!(
                "{{\"giong\":\"grant-audit\",\"grant\":{label},\"rule\":null,\"why\":{}}}",
                json(&text::escaped(why))
            ))
        };
        match &missing {
            _ if full => none(&format!(
                "{JOURNAL_LIMIT} lines were written, and what else this work needs is not said: \
                 give the grant the rules found so far, and run it again"
            )),
            Ok(rule) => say(format_args!(
                "{{\"giong\":\"grant-audit\",\"grant\":{label},\"rule\":{},\"for\":{}}}",
                json(rule),
                json(&format!("{effect} {}", text::shown_name(target)))
            )),
            Err(why) => none(why),
        }
    }
    log(grant, effect, target, Verdict::Audited, missing.ok());
}

/// Counts a decision of `grant` that did not simply allow something, and
/// writes it down with the `rule` that would have. A refusal counts for each
/// grant in force that refuses anything (see [`GrantStats::refused`]).
fn log(grant: &Grant, effect: &'static str, target: &str, verdict: Verdict, rule: Option<String>) {
    if cfg!(not(feature = "unstable-grants")) {
        return; // without it nobody can read either
    }
    let rules = &grant.rules;
    let count = |r: &Rules| {
        let audited = verdict == Verdict::Audited;
        let of = if audited { &r.audited } else { &r.refused };
        of.fetch_add(1, Ordering::Relaxed)
    };
    count(rules);
    let target = cut(target);
    // A secret keeps the grant it was asked for under.
    let mut under = vec![rules.id];
    with_chain(|now| {
        for r in chain(now).map(|n| &*n.grant.rules) {
            if r.id != rules.id {
                under.push(r.id);
                if verdict == Verdict::Refused && !r.audit {
                    count(r);
                }
            }
        }
    });
    let label = whose_label(rules);
    let decision = Decision {
        at: SystemTime::now(),
        grant: cut(&label).into_owned(),
        effect,
        target: target.into_owned(),
        verdict,
        rule: rule.filter(|rule| rule.len() <= LONGEST),
    };
    let mut j = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    if j.decisions.len() == JOURNAL_LIMIT {
        j.decisions.pop_front();
    }
    j.decisions.push_back(Entry { decision, under });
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
///
/// Work under a grant sees the decisions about itself: those made under all
/// the grants it runs under, by any of them, for work under further grants
/// inside these too. (Grants in audit mode refuse nothing: under
/// these alone it sees every one.)
pub fn recent_decisions() -> Vec<Decision> {
    let reader = reader();
    let j = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    j.about(reader.as_deref())
}

/// Takes the decisions the journal holds, oldest first (the last 1024 of
/// the process), leaving it empty.
///
/// Under a grant it takes nothing: it gives what [`recent_decisions`] does.
/// What work was refused is for whoever granted it to see, so a program that
/// reads its journal does so outside its grants.
pub fn decisions() -> Vec<Decision> {
    let reader = reader();
    let mut j = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    match reader {
        Some(_) => j.about(reader.as_deref()),
        None => j.decisions.drain(..).map(|e| e.decision).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn built(text: &str) -> io::Result<Grant> {
        Grant::builder("text").rules(text).build()
    }

    #[test]
    fn suffix_rules_do_not_match_the_apex_or_lookalikes() {
        let g = built("connect *.example.com:443").unwrap();
        let [rule] = &g.rules.hosts[..] else { panic!() };
        assert!(host_matches(rule, "a.example.com", Some(443)));
        assert!(host_matches(rule, "a.b.example.com", Some(443)));
        assert!(!host_matches(rule, "example.com", Some(443)));
        assert!(!host_matches(rule, "evilexample.com", Some(443)));
        assert!(!host_matches(rule, "a.example.com", Some(80)));
    }

    /// What the addresses of a grant allow, to each address and port.
    #[test]
    fn ranges() {
        let allows = |text: &str, addr: &str| {
            let addr: SocketAddr = addr.parse().unwrap();
            net_allows(&built(text).unwrap().rules, addr.ip(), Some(addr.port()))
        };
        for (text, addr, allowed) in [
            ("connect 10.0.0.0/8:443", "10.1.2.3:443", true),
            ("connect 10.0.0.0/8:443", "10.1.2.3:80", false),
            ("connect 10.0.0.0/8:443", "11.1.2.3:443", false),
            ("connect 10.0.0.0/8:443", "[::ffff:10.1.2.3]:443", true),
            ("connect 10.0.0.0/8:*", "10.1.2.3:80", true),
            // A range gives no metadata service and no form of an IPv4 address.
            ("connect 100.64.0.0/10:*", "100.100.100.201:80", true),
            ("connect 100.64.0.0/10:*", "100.100.100.200:80", false),
            (
                "connect 100.64.0.0/10:*",
                "[::ffff:100.100.100.200]:80",
                false,
            ),
            ("connect 100.100.100.200:80", "100.100.100.200:80", true),
            (
                "connect 100.100.100.200:80",
                "[::ffff:100.100.100.200]:80",
                true,
            ),
            ("connect [fd00::/8]:*", "[fd00::1]:80", true),
            ("connect [fd00::/8]:*", "[fd00:ec2::254]:80", false),
            ("connect [2000::/3]:*", "[2606:4700::1111]:80", true),
            ("connect [2000::/3]:*", "[2002:808:808::1]:80", false),
            ("connect [2000::/3]:*", "[2002:a00:7::1]:80", false),
            ("connect [2002:a00:7::1]:80", "[2002:a00:7::1]:80", true),
            ("connect [::fffe:0:0/95]:*", "[::fffe:102:304]:80", true),
            ("connect [::fffe:0:0/95]:*", "8.8.8.8:80", false),
            ("connect [::fffe:0:0/95]:*", "[::ffff:8.8.8.8]:80", false),
            ("connect [64:ff9b::a00:7]:80", "[64:ff9b::a00:7]:80", true),
            ("connect [64:ff9b::a00:7]:80", "[64:ff9b::a00:8]:80", false),
            // Not the host that packets to it are for: that is another rule.
            ("connect 10.0.0.7:80", "[64:ff9b::a00:7]:80", false),
            ("connect 10.0.0.0/8:80", "[64:ff9b::a00:7]:80", false),
            ("connect 127.0.0.1:80", "127.0.0.1:80", true),
            ("connect 127.0.0.1:80", "[::ffff:127.0.0.1]:80", true),
            ("connect 127.0.0.1:80", "127.0.0.2:80", false),
            ("connect 127.0.0.1:80", "[::1]:80", false),
            ("connect localhost:80", "127.0.0.1:80", false),
        ] {
            assert_eq!(allows(text, addr), allowed, "{text:?} {addr}");
        }
    }

    /// What giong-cli reads too, of what rules for addresses give: every
    /// metadata service that is known here has a line in it.
    #[test]
    fn the_shared_list_of_what_rules_give() {
        let all = include_str!("../../tests/manifests/gives.txt");
        for line in all.lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let (gives, rest) = line.split_once(' ').unwrap();
            let (rule, addr) = rest.split_once(" -> ").unwrap();
            let addr: SocketAddr = addr.parse().unwrap();
            let given = net_allows(&built(rule).unwrap().rules, addr.ip(), Some(addr.port()));
            assert_eq!(given, gives == "yes", "{line}");
        }
        for ip in net::METADATA {
            let at = format!("-> {}", SocketAddr::new(ip, 80));
            let refused = |l: &str| l.starts_with("no ") && l.ends_with(&at);
            assert!(all.lines().any(refused), "{ip}");
        }
    }

    /// Where a name leads by which rule.
    #[test]
    fn where_a_name_leads() {
        let leads = |rule: &str, ip: &str| {
            let g = built(rule).unwrap();
            g.rules.hosts[0].leads_to(ip.parse().unwrap())
        };
        let (plain, private) = ("connect db.example:1", "connect_private db.example:1");
        let localhost = ["connect localhost:1", "connect_private localhost:1"];
        for ip in [
            "8.8.8.8",
            "2606:4700::1111",
            "64:ff9b::8.8.8.8",
            "2002:808:808::1",
        ] {
            assert!(leads(plain, ip) && leads(private, ip), "{ip}");
        }
        for ip in [
            "10.0.0.7",
            "100.64.0.1",
            "fd00::1",
            "::ffff:10.0.0.7",
            "64:ff9b::10.0.0.7",
            "64:ff9b:1::10.0.0.7",
            "2002:a00:7::1",
            "::ffff:0:a00:7",
        ] {
            assert!(!leads(plain, ip) && leads(private, ip), "{ip}");
        }
        for ip in ["127.0.0.1", "127.0.0.2", "::1", "::ffff:127.0.0.1"] {
            assert!(!leads(plain, ip) && !leads(private, ip), "{ip}");
            assert!(localhost.iter().all(|rule| leads(rule, ip)), "{ip}");
        }
        for ip in [
            "0.0.0.0",
            "::",
            "169.254.169.254",
            "100.100.100.200",
            "fd00:ec2::254",
            "fe80::1",
            "224.0.0.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::169.254.169.254",
            "2002:7f00:1::1",
            "::ffff:0:7f00:1",
            "::127.0.0.1",
        ] {
            assert!(!leads(plain, ip) && !leads(private, ip), "{ip}");
            assert!(!localhost.iter().any(|rule| leads(rule, ip)), "{ip}");
        }
    }

    /// An address in use stays in the resolution set, however many others
    /// names resolve to meanwhile.
    #[test]
    fn an_address_in_use_is_not_forgotten() {
        let g = Grant::builder("many").connect("*.example.com:443");
        let r = g.build().unwrap().rules;
        let admit = |ip: Ipv4Addr| r.resolved.lock().unwrap().remember(ip.into(), &[0]);
        let used = Ipv4Addr::new(192, 0, 2, 1);
        admit(used);
        for i in 0..10_000 {
            admit(Ipv4Addr::from(0x0a00_0000 + i));
            if i % 1000 == 0 {
                let allowed = resolved_allows(&r, SocketAddr::new(used.into(), 443));
                assert!(allowed, "after {i} others");
            }
        }
        let resolved = r.resolved.lock().unwrap();
        assert!(resolved.recent.len() + resolved.older.len() <= 2 * RESOLVED_LIMIT);
    }

    /// A name that leads to an address of this machine beside others gets
    /// the others, and the journal says what was left out.
    #[cfg(feature = "unstable-grants")]
    #[test]
    fn a_special_address_among_others_is_in_the_journal() {
        let g = Grant::builder("mixed").connect("rebind.example:443");
        let g = g.build().unwrap();
        let node = Node::push_root(g.clone());
        let _in = enter(&node);
        let [good, bad] = [[192, 0, 2, 1], [127, 0, 0, 1]].map(IpAddr::from);
        let kept = admit_resolved("rebind.example", Some(443), vec![good, bad], false);
        assert_eq!(kept.unwrap(), [good]);
        assert_eq!(g.stats().refused, 1);
        let said = recent_decisions();
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].target, "rebind.example -> 127.0.0.1:443");
        assert_eq!(said[0].verdict, Verdict::Refused);
    }

    /// The text of a grant makes the same grant again.
    #[cfg(unix)]
    #[test]
    fn rules_read_back() {
        // A directory of its own: the build may be somewhere beneath the
        // temporary one, and what may be written is no program of a rule.
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let dir = dir.join(format!("giong-rules-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = std::env::current_exe().unwrap().canonicalize().unwrap();
        let text = |access| text::files(&dir, access);
        let secret = Rule::Secret(Secret::new("KEY", "x"), "api.example.com:443".into());
        let g = Grant::builder("x")
            .connect("API.example.com.:443")
            .connect("*.example.org:*")
            .connect_private("db.internal:5432")
            .connect("[::1]:8443")
            .connect("10.0.0.0/8:5432")
            .connect("[fd00::/8]:*")
            .listen("0.0.0.0:8080")
            .listen("[::]:0")
            .files(&dir, Access::ReadWrite)
            .run(&program)
            .with(secret);
        let g = g.build().unwrap();
        let all = g.rules();
        assert_eq!(
            all,
            format!(
                "connect api.example.com:443\nconnect *.example.org:*\nconnect_private \
                 db.internal:5432\nconnect [::1]:8443\nconnect 10.0.0.0/8:5432\nconnect \
                 [fd00::/8]:*\nlisten 0.0.0.0:8080\nlisten [::]:0\n{}\nrun {}\n",
                text(Access::ReadWrite),
                text::word(&program)
            )
        );
        #[cfg(feature = "unstable-grants")]
        assert_eq!(g.secrets(), ["KEY to api.example.com:443"]);
        let again = built(&format!("# a comment\r\n\n{all}")).unwrap();
        assert_eq!(again.rules(), all);
        // Texts add up, and so do rules in code.
        let more = Grant::builder("x").rules(&all).rules("connect b.example:1");
        let more = more.connect("c.example:1").build().unwrap().rules();
        assert!(more.contains("connect b.example:1\n") && more.contains("connect c.example:1\n"));
        assert!(all.lines().all(|line| more.lines().any(|l| l == line)));
        std::fs::remove_dir(&dir).unwrap();
    }

    /// Each task that starts the next under one more grant adds one to the
    /// chain, and the last of them drops it whole.
    #[test]
    fn a_long_chain_is_dropped_on_a_small_stack() {
        let grant = Grant::builder("job").build().unwrap();
        let mut parent = None;
        for _ in 0..200_000 {
            let grant = grant.clone();
            parent = Some(Arc::new(Node { grant, parent }));
        }
        drop(parent);
        assert_eq!(Arc::strong_count(&grant.rules), 1);
    }

    /// Whichever way round two pieces of work came by their grants, those are
    /// the same: beside each other they add nothing.
    #[test]
    fn a_grant_is_beside_itself_once() {
        let build = |label: &str| Grant::builder(label).build().unwrap();
        let labels = || {
            let labels = |now: &Node| {
                chain(now)
                    .map(|n| n.grant.rules.label.to_string())
                    .collect()
            };
            with_chain(labels).unwrap_or_else(Vec::new)
        };
        let chain_of = |grants: [&Grant; 2]| {
            let around = Node::push_root(grants[1].clone());
            let _in = enter(&around);
            Node::push(grants[0].clone())
        };
        let [a, b, c] = ["a", "b", "c"].map(build);
        let one = chain_of([&a, &b]);
        let _in = enter(&one);
        for (node, adds, both) in [
            (chain_of([&b, &a]), false, &["a", "b"][..]),
            (Node::push_root(b.clone()), false, &["a", "b"]),
            (chain_of([&c, &b]), true, &["c", "a", "b"]),
            (Node::push(c.clone()), true, &["c", "a", "b"]),
        ] {
            let beside = enter_beside(&node);
            assert_eq!(beside.adds(), adds);
            assert_eq!(labels(), both);
        }
    }

    #[test]
    fn paths_normalize_lexically() {
        // A path without a drive takes the current directory's on Windows.
        let root = if cfg!(windows) { "C:" } else { "" };
        for (path, is) in [("/a/b/../c/./d", "/a/c/d"), ("/../../etc", "/etc")] {
            let of = |path| PathBuf::from(format!("{root}{path}"));
            assert_eq!(normalize(&of(path)).unwrap(), of(is));
        }
    }
}
