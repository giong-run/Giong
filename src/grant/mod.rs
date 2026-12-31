//! Capability grants: limit what a piece of work may do to the world.
//!
//! Grants need giong's feature `grants`. What this promises for the rest of
//! 1.x is in `docs/STABILITY.md`.
//!
//! # In every build
//!
//! A library that has an effect of its own, with `std` or a C library, asks
//! [`check`] before it. It does so in every build, and has no feature for it:
//! one that somebody forgets to turn on would leave the effect unchecked, and
//! nothing would say so. Only the program that builds grants turns on giong's
//! `grants`. Without that feature there are no grants: [`check`]
//! allows everything and leaves no code behind, and no error is a refusal.
#![cfg_attr(
    feature = "grants",
    doc = r#"
# Grants

A [`Grant`] is the set of effects a piece of work may have: the hosts it
may connect to, the directories it may read or change, the programs it
may start, the addresses it may listen on. [`Grant::scope`] calls work under it, and it holds for everything
that does: every task it starts (with [`spawn`](crate::spawn), a
[`Scope`](crate::task::Scope), a [`TaskGroup`](crate::task::TaskGroup), a
[`Budget`](crate::budget::Budget), a lane,
[`Handle::spawn_on`](crate::Handle::spawn_on)), what is dropped with
them, a runtime they start, and every library they
call, since the check is made where giong itself resolves the name,
opens the socket or the file, or starts the process. An effect outside
the grant fails with [`GIONG-E0053`](crate::error::Code::GrantDenied)
before anything happens.

```no_run
use giong::grant::{Access, Grant};

# async fn tool() -> std::io::Result<()> { Ok(()) }
# async fn f() -> std::io::Result<()> {
let grant = Grant::builder("tool:weather")
    .connect("api.weather.example:443")
    .files("/srv/cache/weather", Access::ReadWrite)
    .build()?;
grant.scope(|| tool()).await?;
# Ok(())
# }
```

A grant is for honest code that is steered by hostile data: a URL, a file
name, a header, what a model was talked into. What it does **not** do:

- `std::net`, `std::fs`, threads of `std::thread`, C libraries and `unsafe`
  code are not seen, and code in the same process that means harm is not
  walled off. That is the job of the kernel layers of
  [`sandbox`](crate::sandbox), and of a process of its own.
- A program that is allowed does what it likes.
- A host that is allowed may answer anything. (A redirect is checked like
  any request.) A rule for a name gives the port of whatever ordinary
  address that name leads to, and with
  [`connect_private`](GrantBuilder::connect_private) of whatever private one.
- What the work is given it may use: a connection, a file or a pool made
  outside the grant. What it hands out, a closure for one, runs with the
  rights of whoever calls it.
- On Windows there are no rules for files and Unix sockets yet: `build`
  refuses them.

Grants nest: one inside another can only narrow what the outer one
allows, because an effect must be allowed by every grant in force.
Without a grant, nothing is checked. Why it is all as it is, and what is to
be stable of it, is in `docs/design/capability-grants.md`.

# Names and addresses

A rule names a host exactly (`"api.example.com:443"`), by suffix
(`"*.example.com:443"`, one or more labels, not the apex), by address
(`"10.0.0.7:5432"`), or by range (`"10.0.0.0/8:5432"`,
`"[fd00::/8]:443"`); `*` as the port allows any port. There is no rule for
every host, or for every address.

A name is checked before it is resolved, as the program wrote it. The
addresses it resolves to are remembered, so a library that resolves first
and connects to each address after passes the check for them. That holds for
all work under the grant, and for a while. Otherwise a name and its address
are different things to a rule: `"localhost:5432"` is none for a connect to
`127.0.0.1:5432` by address, nor `"127.0.0.1:5432"` for one to `localhost`.
Write the target as the program does: whether somebody looked the name up
before depends on what ran before.

Whoever answers for a name in DNS chooses where it leads. So not every
address is one that a granted name, or a range, gives:

- **Special addresses** are given by a rule that names the one address
  (loopback by the host `localhost` too), and by no other. (`0.0.0.0` and
  `::` are the address of no host, and no rule names them.) They are

  - nine blocks: `0.0.0.0/8` (this machine), `127.0.0.0/8` (loopback),
    `169.254.0.0/16` (link-local, with `169.254.169.254`, the metadata
    service of most clouds), `192.0.0.0/24` (reserved for protocols, with
    `192.0.0.192`, the metadata service of Oracle Compute Classic),
    `224.0.0.0/4` (multicast), `240.0.0.0/4` (reserved, and broadcast),
    `::/96` (`::1`, and forms of IPv4 addresses), `fe80::/10` (link-local)
    and `ff00::/8` (multicast). A range that touches one of them is refused
    when the grant is built;
  - the metadata services of clouds at other addresses: `100.100.100.200`,
    `168.63.129.16`, `fd00:ec2::254`, `fd00:ec2::23`, `fd20:ce::254`,
    `fd00:c1::a9fe:a9fe`, `fd00:42::42` and `fd00:a9fe:a9fe::1`. A range
    around one builds and does not give it. These are the ones that giong
    knows, not all there are, and this list may grow.

- **Private addresses** are given by a rule that names the address or a
  range around it, and by a name in
  [`connect_private`](GrantBuilder::connect_private); a name in
  [`connect`](GrantBuilder::connect) does not lead there. They are those of
  `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10`,
  `fc00::/7` and `fec0::/10`. This list may grow.

- Every other address is **ordinary**, this machine's own public address
  among them.

Of the answers for a name, those that its rule does not give are left out,
and it is refused when none is left. So neither DNS rebinding nor
server-side request forgery gets at a service of this machine or at its
credentials through a granted name, nor at a host inside your network
through one that is not said to lead there.

An IPv6 address may stand for an IPv4 one. `::ffff:10.0.0.7` *is*
`10.0.0.7`, and a rule names it so. An address of NAT64 (`64:ff9b::/96`,
and `64:ff9b:1::/48` by its last 32 bits), 6to4 (`2002::/16`) or an older
translator (`::ffff:0:0:0/96`) is special or private if the IPv4 address in
it is; no range gives one. This list of prefixes may grow. A NAT64 gateway
that uses a prefix of your own network, or one shorter than 96 bits, makes
addresses that look like any other: giong cannot tell what they stand for.

# Rules as text

[`GrantBuilder::rules`] reads rules from a text, one a line, and
[`Grant::rules`] writes them: a manifest that is reviewed and changed
without the program, and that comes with a plug-in, say.

```text
# weather plug-in
connect api.weather.example:443
connect 10.20.0.0/16:8443
files "/srv/weather cache" read-write
```

# Files

[`GrantBuilder::files`] grants everything at or beneath a directory. The
directory has to exist when the grant is built, and is held open then: every
operation by path beneath it (opens, metadata, removals, renames, new
directories) is made by the kernel beneath that descriptor. A directory that
takes its place later is not covered. The granted directory itself can be
read, not removed or renamed: that would change the directory it is in.

**No path leaves the directory through a symbolic link**, whoever put it there
and whenever. This version refuses every path that goes through one, also
where the link stays inside, and that of a rule too: so a rule says where it
holds. A later version may follow links that stay inside. What it costs, and
what to do instead, is in `docs/guides/grants.md`.

A file with a second name (a hard link) in the tree is in the tree. Files of
the kernel are in none: `/`, `/proc`, `/sys` and `/dev` cannot be granted, nor
can a directory on such a file system, or with one mounted in it (proc, sysfs,
cgroups, the devices, and others that are the kernel and not what somebody
wrote: this list may grow).

Rules add up, and none takes away from another. Read-only beneath a
read-write directory would say something else, and is refused when the grant
is built.

On Windows [`build`](GrantBuilder::build) refuses a rule for files or for a
Unix socket: the tests that try to get around one have not run there yet.
Work under a grant opens nothing by its path on Windows. Open the file
outside, and give the work the [`File`](crate::fs::File).

# Unix sockets

[`GrantBuilder::connect_unix`] allows connecting to one path, and sending to
it. Listening makes a file, which needs [`GrantBuilder::files`] with
[`Access::ReadWrite`]. Linux's abstract addresses are never allowed. A socket
that is bound under a grant has an address like `/proc/thread-self/fd/7/app.sock`
for its peers and in `ss -xl` on Linux, so nobody can answer a datagram socket
by it: bind one that expects answers outside, and give it to the work. The name
of the socket can have 80 bytes there, however long its path is.

# Programs

[`GrantBuilder::run`] allows starting the program at one absolute path, which
does not lead through `/proc` or `/dev`: there the work could open any other.
What the program does then is not checked, so read what that rule asks of the
others. A command may leave variables out, and not set one to a new value.

# Refusals

A refusal is an error that names the missing rule, as a line for
[`GrantBuilder::rules`]. **What the work tried is not what it needs**: its
input chose the target, so a person reads the rule before it goes into a
grant. [`GrantBuilder::audit`] finds the rules of work that is not under a
grant yet.

`docs/guides/grants.md` puts all this together: plug-ins, a request
handler, pools, how to find the rules, and what to avoid.
"#
)]
#![cfg_attr(
    feature = "unstable-grants",
    doc = r#"
**What follows needs giong's `unstable-grants`, and may change in a minor
release.** So does [`Builder::effects`](crate::Builder::effects), which
gives the rules of a grant to the kernel.

# Secrets

A [`Secret`] is bound to destinations by the code that builds the grant.
Work inside gets a [`SecretRef`] with [`secret`], never the bytes, and
[`SecretRef::reveal_to`] hands the bytes only to a write on a connection
that giong made, by name, to a destination the secret is bound to. It says
where the bytes go, not how: over a connection without TLS, such as that
of an `http://` URL, everybody on the way can read them. Bind a secret to
ports that speak TLS.

# Journal

A refusal, and an effect that a grant in audit mode lets through, is kept
in a log of the last 1024 ([`decisions`]), with the grant's label, the
effect, the target, the verdict and the rule that would have allowed it.
Allowed effects are only counted ([`Grant::stats`]).
"#
)]

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;

// Secrets, the journal, the counts and the rules for the kernel are compiled
// with the rest, and out of reach without `unstable-grants`.
#[cfg(feature = "grants")]
#[cfg_attr(not(feature = "unstable-grants"), allow(dead_code))]
pub(crate) mod chain;
#[cfg(all(unix, feature = "grants"))]
mod mounts;
#[cfg(feature = "grants")]
#[cfg_attr(not(feature = "unstable-grants"), allow(dead_code))]
pub(crate) mod net;
#[cfg(feature = "grants")]
mod paths;
#[cfg(feature = "grants")]
mod scope;
#[cfg(feature = "grants")]
pub(crate) mod text;
#[cfg(not(feature = "grants"))]
pub(crate) mod without;

#[cfg(feature = "unstable-grants")]
pub use chain::{
    decisions, live, recent_decisions, secret, Decision, Destination, GrantStats, Peer, Secret,
    SecretRef, Verdict,
};
#[cfg(feature = "grants")]
pub use chain::{Access, Grant, GrantBuilder};
#[cfg(feature = "grants")]
pub use scope::GrantScope;
// For giong itself. What companion crates use too is in `giong::companion`.
#[cfg(feature = "grants")]
pub(crate) use chain::*;
#[cfg(any(feature = "unstable-grants", all(windows, feature = "grants")))]
pub(crate) use paths::link_on;
#[cfg(feature = "unstable-grants")]
pub(crate) use paths::replaceable;

/// An effect that code has by itself and not through giong, for [`check`].
///
/// ```
/// use giong::grant::Effect;
///
/// let connect = Effect::connect(([192, 0, 2, 7], 443).into());
/// let write = Effect::write("/srv/cache/weather/today");
/// # drop((connect, write));
/// ```
// Without the feature nobody looks into it.
#[cfg_attr(not(feature = "grants"), allow(dead_code))]
#[derive(Debug)]
pub struct Effect<'a>(Kind<'a>);

#[cfg_attr(not(feature = "grants"), allow(dead_code))]
#[derive(Debug)]
enum Kind<'a> {
    Connect(SocketAddr),
    ConnectUnix(&'a Path),
    Listen(SocketAddr),
    Read(&'a Path),
    Write(&'a Path),
    Run(&'a Command),
}

impl<'a> Effect<'a> {
    /// Connecting to the address `to`, or sending it a datagram.
    #[inline]
    pub fn connect(to: SocketAddr) -> Self {
        Effect(Kind::Connect(to))
    }

    /// Connecting to the Unix socket at `path`.
    #[inline]
    pub fn connect_unix(path: &'a (impl AsRef<Path> + ?Sized)) -> Self {
        Effect(Kind::ConnectUnix(path.as_ref()))
    }

    /// Listening on the address `on`: a TCP listener, or a UDP socket with a
    /// port of its own. Port 0 is any free port.
    #[inline]
    pub fn listen(on: SocketAddr) -> Self {
        Effect(Kind::Listen(on))
    }

    /// Reading what is at `path`: opening a file for reading, listing a
    /// directory, reading metadata. The path is absolute.
    #[inline]
    pub fn read(path: &'a (impl AsRef<Path> + ?Sized)) -> Self {
        Effect(Kind::Read(path.as_ref()))
    }

    /// Changing what is at `path`: creating, writing, truncating, removing or
    /// renaming it, or binding a Unix socket there. The path is absolute.
    ///
    /// A rule for a directory gives what is in it, and not this for the
    /// directory itself: whoever removes `root.join(name)` with an empty `name`
    /// is refused.
    ///
    /// For a link that is made at `path`, where it leads is not looked at. A
    /// hard link brings a file from elsewhere into the directory, where a rule
    /// gives it: ask about both paths, and make no link from data.
    #[inline]
    pub fn write(path: &'a (impl AsRef<Path> + ?Sized)) -> Self {
        Effect(Kind::Write(path.as_ref()))
    }

    /// Starting `command`, set up as it will be started: the variables that it
    /// sets are part of the answer. A `giong::process::Command` goes in with
    /// its `as_std()`.
    #[inline]
    pub fn run(command: &'a Command) -> Self {
        Effect(Kind::Run(command))
    }
}

/// Whether every grant in force allows `effect`.
///
/// `Ok` when each does, when there is none, and in a build of giong without
/// the feature `grants`. Otherwise an error with
/// [`GIONG-E0053`](crate::error::Code::GrantDenied) that names the grant and
/// the rule that would allow the effect, where there is one; [`is_refusal`]
/// knows it. A path that the rules give and that cannot be looked at, since a
/// file is in the place of a directory or a name is too long, fails with the
/// error of the system, which is no refusal.
///
/// giong's own operations ask, or make a stricter check in its place. Code
/// that has an effect by itself asks right before it, on the task that wants
/// the effect: for a path the answer is for now only. On a thread that giong
/// did not start no grant is in force, and the answer is `Ok`: ask before
/// handing the work over.
///
/// It says `Ok` only where giong's own function would go ahead. For
/// [`Effect::read`], [`Effect::write`] and [`Effect::connect_unix`] it is
/// stricter, since it cannot know what the caller does with the path: under a
/// grant the path has to be absolute and without `..`, and no part of it may
/// be a symbolic link, the last one included. To change the granted directory
/// itself is refused. Pass on the same path that you asked about. What is
/// looked at:
///
/// | Effect | Rules | On disk |
/// |---|---|---|
/// | [`connect`](Effect::connect) | `connect`, `connect_private` | nothing |
/// | [`connect_unix`](Effect::connect_unix) | `connect_unix` | each part of the path, for a link |
/// | [`listen`](Effect::listen) | `listen` | nothing |
/// | [`read`](Effect::read) | `files` | each part of the path, for a link; that the directory is still the granted one |
/// | [`write`](Effect::write) | `files`, read-write | the same |
/// | [`run`](Effect::run) | `run` | nothing: the program and the variables that the command sets |
///
/// A file that is not there is judged by its directory. Under a grant, those
/// for a path block for a few system calls.
///
/// A name is no effect: what counts is the address it leads to. A library
/// that connects by itself looks the name up with giong, under the grant, and
/// connects to an address that is allowed, never to the name again:
///
/// ```no_run
/// use giong::grant::{check, Effect};
///
/// # async fn connect(host: &str, port: u16) -> std::io::Result<std::net::TcpStream> {
/// // Refuses a name that is not granted, and leaves out the addresses it
/// // must not lead to.
/// let addrs = giong::net::lookup_host((host, port)).await?;
/// for addr in addrs {
///     check(Effect::connect(addr))?;
///     // This one blocks: not on the worker.
///     let connect = move || std::net::TcpStream::connect(addr);
///     if let Ok(Ok(stream)) = giong::spawn_blocking(connect).await {
///         return Ok(stream);
///     }
/// }
/// # Err(std::io::ErrorKind::NotConnected.into())
/// # }
/// ```
#[inline]
pub fn check(effect: Effect<'_>) -> io::Result<()> {
    #[cfg(feature = "grants")]
    if active() {
        return chain::check_effect(effect);
    }
    let _ = effect;
    Ok(())
}

/// Whether a capability grant refused, however deep in `error`: do not try
/// again, as the same work under the same grant is refused again.
///
/// It looks through [`source`](std::error::Error::source), so it finds a
/// refusal behind every wrapper that passes its source on, of whatever crate.
/// A boxed error goes in as `is_refusal(&*error)`. The `Error` of giong-web is
/// no [`std::error::Error`], so ask about its cause:
/// `error.source().is_some_and(|cause| is_refusal(cause))`. A
/// `PermissionDenied` of the system is none, and in a build of giong without
/// the feature `grants` nothing is.
///
/// ```
/// use giong::grant::{check, is_refusal, Effect};
///
/// match check(Effect::read("/etc/hostname")) {
///     Ok(()) => { /* read it */ }
///     Err(e) if is_refusal(&e) => { /* say so, and do not try again */ }
///     Err(_) => { /* the path cannot be looked at: no grant is to blame */ }
/// }
/// assert!(!is_refusal(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)));
/// ```
#[inline]
pub fn is_refusal(error: &(dyn std::error::Error + 'static)) -> bool {
    crate::companion::refusal_code(error).is_some()
}
