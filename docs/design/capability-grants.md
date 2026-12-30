# Capability grants

Status: built, 1.6.x, behind the `unstable-grants` feature (compiled out by default), and not frozen.
What is to be promised for the rest of 1.x, behind a feature `grants` that does not exist yet, is in
[The stable API](#the-stable-api); until then any of it may change. Error codes: `GIONG-E0053`
(`GrantDenied`), `GIONG-E0054` (`SecretDenied`) and `GIONG-E0059` (`GrantInvalid`).

## The problem

A service increasingly runs code it does not fully trust on its own workers: tools an AI agent
calls with arguments a model chose, plug-ins, per-tenant scripts, a dependency deep in a
request handler. The agent-security research of 2025-2026 (CaMeL, Progent, PACE, CaMeLoT)
limits what such code may do with policies checked **in the tool-call wrapper**: before the
agent calls `fetch(url)`, a policy decides whether `url` is allowed. PACE states the hole
itself: an effect the wrapper does not see (a tool, or a library inside it, that opens its own
connection) is outside the guarantee.

giong owns the layer underneath: it resolves the names, opens the sockets and files, starts the
child processes, and runs the HTTP, TLS, PostgreSQL, MySQL, Redis and QUIC clients. A check
there sees every effect a task makes through giong, whichever wrapper, tool or library asked for
it, and sees it with the information a kernel filter lacks: the host name being connected to,
not only an IP address.

A **grant** is the set of effects a piece of work may have. `Grant::scope`
([`src/grant/scope.rs`](../../src/grant/scope.rs)) calls the work under it: the work, every task it
spawns and every task group inside it can only do what the grant allows. A grant inside another
can only narrow it.

```rust,no_run
use std::error::Error;
use std::time::Duration;

use giong::grant::{Access, Grant, Secret};
use giong::task::Scope;

async fn weather(city: &str) -> Result<String, Box<dyn Error>> {
    let key = Secret::new("WEATHER_KEY", std::env::var("WEATHER_KEY")?);
    let grant = Grant::builder("tool:weather")
        .connect("api.weather.example:443")
        .files("/srv/cache/weather", Access::ReadWrite)
        .secret(&key, "api.weather.example:443")
        .build()?;
    let limit = Scope::with_timeout(Duration::from_secs(10));
    Ok(grant.scope(|| limit.run(tool(city))).await?)
}

/// Code that is not trusted. Connecting to api.weather.example:443 works;
/// connecting anywhere else, opening a file outside /srv/cache/weather,
/// starting a process, binding a listening socket or using another secret fails
/// with GIONG-E0053 or GIONG-E0054, and each refusal is in the grant log.
async fn tool(city: &str) -> std::io::Result<String> {
    todo!("ask for the weather of {city}")
}
```

## Threat model and what a grant guarantees

**In scope.** Logic-level misuse by code running on a giong worker: a tool steered by a prompt
injection to fetch an attacker's URL or to send a key there; an SSRF through a URL parameter; a
path traversal; a plug-in that tries to start `sh`; DNS rebinding of a granted name to the
cloud metadata address. The attacker controls data and arguments, not machine code.

**Guarantee.** Every effect a granted task makes **through giong's APIs** (and the companion
crates, which go through them) is checked against the grant and the grants of every enclosing
scope, before the effect starts, and refused with a coded error if any of them does not allow
it. A secret held by handle is handed to code only inside a write to a connection whose
destination is the one the grant bound it to.

**Out of scope for the in-process layer, and what covers it instead.**

| Bypass | Why giong cannot see it | Backstop |
|---|---|---|
| `std::net`, `std::fs`, `libc`, a C library | not through giong | the kernel layers below: Landlock and the io_uring restrictions of the 1.6 sandbox, set to the process's ceiling |
| `unsafe` code reading the secret's memory, memory corruption | same address space | a separate process (see [Kernel backstop](#kernel-backstop)) |
| a child process the grant allowed | its own system calls | the child inherits the process's Landlock domain; a grant that allows a program allows what the program can do |
| a thread started with `std::thread` | giong does not know it: a runtime or a `Handle` used there has no grant | as for `std::net` |
| a descriptor or an object the task was **given** (a `TcpStream`, a `File`, a database pool, a `Resolver`, a QUIC connection) | holding it is the capability | none needed: that is the capability model. Do not hand a granted task objects it should not use |
| a closure, a future or a waker the task **gives away** (through a channel to a worker outside, as a value it returns: a value in a response of giong-http too, `Response::with_extension`) | it runs with the rights of the work that runs or drops it | none: treat a value of granted work as its data, and do not run it outside. giong keeps the grant on everything it starts, wakes or drops itself (see *Inheritance*) |
| bytes sent to a proxy the grant allows | to giong they are data on a connection the task may have. giong-http's client asks for the request's own host too, but work that speaks to the proxy itself reaches what the proxy reaches; and the proxy resolves the names, so nothing checks for special addresses there | the proxy's own access list. Do not grant a proxy to work that needs only some hosts, unless the proxy limits it to them |
| a hard link to a file outside, made beforehand in the granted tree | the file is in the tree, under one more name; nothing tells it apart | `fs.protected_hardlinks` (on by default in distributions), a mount of its own. giong has no operation that makes a hard link |

The kernel layers act per thread and a giong worker runs many tasks on one thread, so the
kernel cannot tell one giong task from another (see *Kernel backstop*). That is the reason for
two layers: giong's own check is per task and knows host names; the kernel's is per process (or
per confined thread) and cannot be bypassed.

## Model

### Grants and narrowing

A `Grant` is immutable and cheap to share (`Arc` inside, `Send + Sync`). The context of a piece
of work holds a chain of grants, innermost first. An effect is allowed when **every grant in the
chain** allows it. Narrowing is therefore structural: an inner grant that lists a host the outer
one lacks does not widen anything, because the outer grant still refuses it. There is no
intersection algebra to get wrong, and the check for a chain of depth `d` costs `d` lookups
(chains are short: one or two in practice). A grant that is in the chain already is not added
again: it moves to the front, so work that starts itself anew under the same grant, as a
periodic job may, keeps the chain it has. The same grant is one built once and cloned: a job that
builds it anew for each run, and starts the next run from inside, puts one more around itself every
time, each with the directories it holds open.

`g.scope(work)` pushes `g` onto the chain, calls `work` and polls the future it returns under
that. With no grant in force, nothing is checked: grants are opt-in per piece of work, and a
service that uses none pays nothing.

It takes a function and not a future, since work may start when it is called. In
`g.scope(giong::spawn(work))` the task would run outside the grant, the line would read as if it did
not, and nothing would be refused or logged. (The first form of the API was a scope with a grant,
`Scope::new().grant(g).run(future)`, which had that trap.) The function is called at once and not at
the first poll, so there is one state, and what is dropped unpolled was made under the grant and is
dropped under it.

The future may be polled somewhere else than where the function was called: work made under one
grant and awaited under another. Then the grants of both places hold, at each poll those that are
in force then, and when what is left of the work is dropped too. That is never more than either
place allows.

### Inheritance: grants follow every task, unlike deadlines

A task-scope deadline is not inherited by a task started with plain `giong::spawn` (it is
detached, by design). A grant **must** be: otherwise `giong::spawn(async { connect(evil) })`
escapes it in one line. So, like a [budget](../../src/budget.rs):

| Started or run by | Inherits the grant chain |
|---|---|
| `Scope::spawn` (children) | yes. A child runs on its scope's task, inside its context; one that granted code starts in a scope **around** its grant is held to its own chain as well (both, where neither contains the other) |
| `TaskGroup::spawn` | yes (captured in its snapshot with the deadline and task-locals) |
| `giong::spawn`, `Budget::spawn`, `Budget::try_spawn` | yes (the new task is wrapped with the chain at spawn) |
| `Handle::spawn_on`, `spawn_balanced`, `Runtime` handles of another runtime | yes (the chain is `Send`; the remote worker runs the task under it). It is the sender's alone: a runtime that granted code runs holds a task from outside to no more than its sender is held to |
| `spawn_blocking`, `spawn_compute`, `try_spawn_compute` | yes: giong's I/O panics on a lane thread (`GIONG-E0011`), but the closure runs under the chain, so the tasks it starts through a `Handle` (`spawn_on`, `spawn_balanced`) inherit it (#654); `std` I/O there is the kernel backstop's job |
| `Builder::block_on`, `Runtime::run`, `giong::block_on` on a lane thread | yes, on every worker of the new runtime. A task that giong starts there for something made outside the grant (a connection of a pool, the queries of a name lookup) is outside it, as on any worker |
| destructors: of a scope's body and children (a timeout, a cancel, a failure), of an aborted task, of a closure or future that never ran because its worker or lane was gone, of a buffer the driver keeps for an operation that was dropped | yes: what granted work leaves behind is dropped under its chain |
| destructors: of a result nobody took (a task, a remote task or a lane closure whose handle was dropped before or after it ended, a child of a scope), of the body's value when a child fails, of a panic's payload | yes: the result keeps the chain until its handle hands it out |
| a panic that leaves granted work: out of a scope, of a destructor giong runs for it, or as the result of a task awaited by code outside its chain | its message only: a payload that is not a `&'static str` or a `String` is a value with a destructor, and is dropped there, under the chain. If that destructor panics too, what it carries is forgotten. A panic in a destructor while the thread is unwinding already goes no further. Code under the same chain that awaits the task gets the whole payload |
| a panic of what giong keeps for such work and calls or drops for it: a waker (in a timer, in the driver, at the other end of a channel), the buffer of a dropped operation | nothing: it ends there, as whoever runs it is a worker or another task. It is reported on stderr like every panic |
| a task woken by code outside | yes: the chain is entered for each poll, whoever wakes |
| what a handler gives `websocket::upgrade` of giong-http to run on the connection, and what the closure holds | the grants in force where `upgrade` was called, not those of the server that starts it |
| the code in a `ClientConfig` or `ServerConfig` of giong-quic (`unstable-rustls`: who chooses or checks a certificate, a session store, a cipher), which the driver of an endpoint runs | the grants in force where the configuration was made, whichever endpoint it is used with, and when it is dropped, on either engine (`giong-quic/tests/grants.rs`). A panic of it in the handshake ends that connection alone, and what the panic carries is dropped under the same grants |
| an HTTP request that another worker answers for one that is held up (giong-http `Server::rescue_after`) | the grants of the `serve` that answers it, whose copy of the handler runs: not those of the worker held up, and not none (`giong-http/tests/rescue.rs`). Workers that serve one address under different grants answer a request with either, as they do for a connection |
| a connection of an older process that the accept loop of one worker receives and another takes up (giong-http `Server::handoff_path`) | the grants of the `serve` that takes it up, not those of the worker that received it (`giong-http/tests/handoff.rs`). Servers with one path share what comes in there, whichever listener it came from: two under different grants answer each other's clients, unless each has a path of its own |
| a custom `Wake` or `Waker` of granted code that giong keeps: in a timer, an operation in flight, a channel, a lock, a task's handle, a connection or pool of a companion crate | yes: it is kept together with the chain, which is in force for each call and when it is dropped, whichever thread or task that happens on. A waker of the code **around** a granted scope has that code's rights, not the scope's |
| a function that granted code gives to `sandbox::before_seal` (hidden), which a later seal of the process calls | the grants in force where it was given, not those of whoever seals. A panic of it ends there, and the seal goes on |
| a server of giong-mcp that granted work starts | the grants in force at `Config::start`, for all that it answers: `grants` shows those and what they refused, `profile` starts no profiling of the service. It listens where they allow it |
| the exporter of giong-web's `middleware::Otlp`, which one task on each worker runs for the spans of all requests | the grants in force where the middleware was made, not those of the request whose span comes first |
| an `observe::Source` that granted code registers, asked by whoever takes a snapshot of the worker (giong-mcp does) | the chain it was registered under, for its answers and its destructor. A panic of it ends there, and the snapshot is without it. A function for the routes of the process's web apps (`observe::register_route_lists`, hidden) is not taken from granted code |
| such a waker that something else keeps (a channel of another library, a list in the program), a thread-local's destructor, a value the work returned | no: it runs in whoever wakes, exits or holds it |
| the other way round: a waker or a value of work with **no** grant that granted work wakes or drops | the chain of the granted work: it may be refused something, and never gets more. Nothing marks it as another's, as only what is made under a grant carries one |
| a thread the program starts itself (`std::thread::spawn`) | no: giong does not know such a thread, so a `Handle` used there starts tasks with no grant, as `std::net` used there is unchecked; that is the kernel backstop's job too |
| a task spawned **before** the grant | no: it was not started by granted work |

The other direction costs a function, not a hole: a background task that several users of an object
share (the driver of a program's own `quic::Endpoint`) keeps the grant of whoever happened to start
it. If that was granted work, the task is refused what later, ungranted users need. Start such an
object outside the grant. A database pool, a Redis cluster, the QUIC endpoint of giong-http's client,
the exporter of giong-web's OpenTelemetry and the engines of a giong-gateway do not have this: they
connect, and run their tasks, under the grants they were made under. So does a request to cancel a
statement: under those its connection was opened under, whoever holds the token. What a grant
refuses one user is not kept for the others either: a pool in a failure state, an engine of a
gateway and an HTTP/3 connect that several requests wait for do not take a refusal for the server's.
Nor does a new HTTP/2 connection that several requests wait for hold them up where a grant leaves it
only some of the addresses of the server: once that is known, those who are not under the same
grants have another one opened.

### Effects and where they are checked

Every check runs once per connection, datagram, resolution, open, bind, process or HTTP request,
never per byte or per poll. With no grant in force each site costs one read of a thread-local and
one branch.

| Effect | Rule in the grant | Checked in | With what |
|---|---|---|---|
| Resolve a name | `connect("host:port")` (any port of a matching rule) | `lookup_host`, `Resolver::lookup_ip`, `TcpStream::connect` | the name as the program wrote it, lower-cased, trailing dot dropped |
| TCP connect | `connect("host:port")`, `connect("*.suffix:port")`, `connect("10.0.0.0/8:port")`, `connect_private("host:port")` | `TcpStream::connect` | the host name when given one, and then the addresses it leads to; the IP and port otherwise |
| UDP connect, send to an address | same rules | `UdpSocket::connect`, `send_to`, `send_to_with` | IP and port (a datagram has no name) |
| QUIC connect | same rules | `Endpoint::connect`, `connect_early` of giong-quic, whoever made the endpoint; the grants it was made under need the rule too | IP and port |
| Unix socket connect, send to a path | `connect_unix("/run/app.sock")` | `UnixStream::connect`, `UnixDatagram::connect`, `send_to`, `ipc::connect` | the path, as text, with no link in it; see *Unix sockets* |
| Unix socket bind | `files(dir, Access::ReadWrite)` | `UnixListener::bind`, `UnixDatagram::bind`, `IpcListener::bind` | the directory entry, see *Files*. An abstract address: never |
| Listen (TCP bind, UDP bind to a port other than 0, a QUIC server on any) | `listen("127.0.0.1:8080")` | `TcpListener::bind*`, `UdpSocket::bind`, `Endpoint::server` of giong-quic | the local address; a UDP bind to port 0 is an outgoing socket and allowed. A QUIC server also answers the addresses its datagrams came from, as a TCP server does; the program's own `send_to` needs the rule for them, since the sender of a datagram is easily made up |
| Open, metadata, create, remove, rename by path | `files(dir, Access::ReadOnly \| ReadWrite)` | the same choke point the sandbox uses (`fs.rs`, `sandbox_check`) | the path, see *Files* |
| Start a process | `run("/usr/bin/convert")` | `process::Command::spawn` | the program as given to `Command::new`, and that the command gives no variable a new value; see *Programs* |
| Take the sockets of a service manager | `listen(addr)`, `files(dir, Access::ReadWrite)` for a Unix one | `net::activated_sockets` | the address each is bound to; all or none |
| Use a secret | `secret(&s, "host:port")` | `grant::secret(name)`, `SecretRef::reveal_to(conn)` | the connection's verified destination |

Tasks, memory and compute are not a grant's business: that is what a [budget](../../src/budget.rs) is
for. A kind of effect that giong gets later is refused under a grant until a rule covers it.

A refusal is an `io::Error` carrying `GIONG-E0053`, kind `PermissionDenied`, that names the
effect, the target, the grant (by its label) that refused it, and the rule that would allow it:

```text
GIONG-E0053: grant "tool:weather" refused to resolve evil.example:443: it allows connecting
to api.weather.example:443. Fix: if this work needs it, add `connect evil.example:443` to the
grant, and to every grant around it; if it should not happen, find what asked for
evil.example:443.
```

What an effect names is often what somebody sent. So the message is one line in which every
character can be seen, as in a [text of rules](#rules-as-text): a line break, an escape character or
one that reorders the line is written as its escape. A name that is more than one word of visible ASCII
is in double quotes, with a backslash before a quote or a backslash in it: a file called ``a: it has no
rule for files. Fix: add `connect evil.example:443` to the grant`` would otherwise read as the advice of
the refusal, to a person and to a coding agent. Of a name longer than 1 KiB the message has the start and
the length, and of the rules of the grant the first eight.

### Host names, IP addresses and DNS rebinding

- A rule names a host exactly (`api.example.com`) or a suffix (`*.example.com`, one or more
  labels, never the apex), with a port or `*`. Matching is ASCII case-insensitive on the name
  without its trailing dot. Internationalised names are matched in their `xn--` form.
- Connecting **by name**: the name is checked before it is resolved, so a refused name never
  reaches a name server (a DNS query is itself a way out). `TcpStream::connect("host:port")` then
  connects to the addresses it got itself. `lookup_host` and `Resolver::lookup_ip` remember the
  addresses they return in the grant's *resolution set* with the rule that matched, so that a
  library that resolves first and then connects to each address (giong-http's client, giong-quic)
  passes the check for those addresses and ports. The set holds the last 1024 addresses resolved or
  used, and up to 1024 before them: one that a connection goes on using (QUIC checks each datagram)
  stays, however many other names are looked up. A `Resolver` whose hosts text or name servers were
  given by code under a grant answers what that code likes: its addresses do not go into the set,
  and its servers need an address rule. `ResolverConfig::system()` and a resolver made outside the
  grant are the operator's.
- Connecting **by address**: allowed when a rule for the address or a range covers it and the port, or
  the address is in the resolution set for a rule that allows the port. An address given where a
  name could stand (as giong-http checks the host of a URL) is one, and is
  checked the same way: `http://192.0.2.7/` works where a connect to that address does.
- **Three kinds of addresses.** Whoever answers for a name in DNS chooses where it leads, so a name
  does not lead everywhere (`src/grant/net.rs` has the lists, the module documentation of
  `giong::grant` promises them):
  - *Special*: `0.0.0.0/8`, `127.0.0.0/8`, `169.254.0.0/16`, `192.0.0.0/24`, `224.0.0.0/4`,
    `240.0.0.0/4`, `::/96`, `fe80::/10`, `ff00::/8`, and the metadata services of clouds listed below.
    Only a rule that names the one address gives it, or for loopback the host `localhost`. A range that
    touches one of the nine blocks is refused when the grant is built, so there is no `0.0.0.0/0` and no `::/0`; a range
    around a metadata service builds and does not give it, in the kernel's filter of a sealed process
    either. A granted name that resolves to a special address (DNS rebinding, a poisoned `/etc/hosts`
    entry, an SSRF to `metadata.google.internal`) is refused with `GIONG-E0053` naming the address, and
    for a link-local one or a metadata service the refusal does not say which rule would allow it.
  - *Private*: `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10`, `fc00::/7`, and
    `fec0::/10`, which was for this until [RFC 3879](https://www.rfc-editor.org/rfc/rfc3879). A rule for
    the address or a range gives it, and a name granted with `connect_private`. One granted with
    `connect` does not lead there: with `connect api.weather.example:443` the weather service, or
    whoever takes over a name beneath a wildcard, would choose a host inside, and nobody who reads the
    manifest would see that. The refusal says to write `connect_private`, for a name that is one's own.
  - *Ordinary*: every other address. Whoever answers for a granted name can lead it to any of them, on
    the port of the rule. There is no rule for "any public address". `198.18.0.0/15` is ordinary too,
    although it is for measurements inside a network: some proxies and virtual machines on a developer's
    computer give every public name an address there, and no granted name would work behind them.
- When a name resolves to addresses that its rule gives and others, the first are used and the journal
  has a refusal for what was left out. It is the grants that allowed the name which are asked about its
  addresses, also when the work goes on with the connect under another chain than it started it with.
- **IPv6 addresses that stand for an IPv4 one** are judged by that: `::ffff:a.b.c.d`, which is that
  address and is in no IPv6 range; NAT64's `64:ff9b::/96`, and `64:ff9b:1::/48` by its last 32 bits; and
  6to4's `2002::/16`. They are special or private if the IPv4 address is, and ordinary otherwise, so that
  a name works in a network with DNS64. No range gives one, and a range that lies in them is refused.
  The list of these prefixes may grow.
- **The metadata services at addresses that are not link-local**: `fd00:ec2::254` (Amazon EC2),
  `fd00:ec2::23` (the EKS Pod Identity Agent), `fd20:ce::254` (Google Compute Engine),
  `fd00:c1::a9fe:a9fe` (Oracle Cloud), `fd00:42::42` (Scaleway), `fd00:a9fe:a9fe::1` (Akamai Cloud),
  `100.100.100.200` (Alibaba Cloud), `168.63.129.16` (Azure) and `192.0.0.192` (Oracle Compute Classic).
  The last is in `192.0.0.0/24`, which is reserved for protocols of the IETF
  ([RFC 6890](https://www.rfc-editor.org/rfc/rfc6890)) and special as a whole: no service that a name or a
  range is granted for is there, one address of a protocol can be named by itself, and a block can only be
  added before a release has taken a range in it. The source has a link to each provider's documentation. **The list names the
  services known to giong and is not complete**: another cloud, or a platform inside one, may hand out
  credentials at a private address, and a network may have a NAT64 prefix of its own, or one shorter
  than 96 bits. Where that matters, let the names a grant allows be ones whose answers you trust, or
  keep the address out of reach with the firewall.
- **Through a proxy** both are checked: the host the request asks for, by its name, and then the
  proxy. The proxy only makes the connection on the request's behalf, so a rule for it does not
  say which hosts the work may reach; and a refused name is refused before the proxy sees it.
- **A connection that is open already** (giong-http keeps them, and other work may have opened
  it) is used under a grant only where a new one could be made: the name is checked for each
  request, and so is that its rule gives the address it leads to. The port is the one
  the connection goes to: over HTTP/3 that may be another than the server advertises by now. A
  connection to an address that the grants do not give is as if it were not there, and no refusal:
  what the work may do does not depend on which address of the name other work has met first. The
  request opens another one, whose lookup says what is left out, or that nothing is left. Such
  connections are kept, and counted for `max_connections_per_host`, apart from the first ones
  (`Route::apart` in giong-http). The first ones stay for others.
- **HTTP/3** of giong-http's client sends from an endpoint that works under the grants the client
  was made under. The name is looked up and the connection opened under those, which so know the
  addresses it led to, and the grants of the request are asked for the name, the port, and
  whether it may lead there. Requests whose grants leave out an address of the origin, or the one
  its connection goes to, share a connection, and the failure to open one, only with those that
  have the same addresses left: a server that is out of reach at these is not out of reach for the
  others, who do not wait for that connect either. Where HTTP/3 is only an offer of the server,
  such requests go over TCP, also one that was sent on a connection of others and has to be sent
  again because that closed. Each datagram is checked by its address, so a connection that is
  used again puts its own back into the resolution set first: many other lookups may have pushed
  it out. (The address, with the rules that allowed the name when it was opened: `KnownAddr`,
  hidden. A connection cannot put an address there that no lookup under those grants gave.) A
  server that offers HTTP/3 on a port the request's grants do not allow is asked over TCP, as if
  it had offered nothing: that offer is not the request's doing, and is no refusal of it. Both are
  asked again before a request is sent again (`h3_or_tcp`).
- **To the same server again**: a MySQL cancel request goes to the address its connection went to,
  since the name may lead to another server by then. giong keeps that address together with the
  name (`TcpStream::reach`, hidden), and connects there when the grants allow the name.
- The resolver's own traffic (queries to the name servers, the TCP retry of a truncated
  answer) runs with the grant suspended: the check that matters already happened on the name.
- Search-list expansion (`db` becoming `db.internal` through `resolv.conf`) is not seen by the
  check: the operator configures the list, the rule matches the name as written.

### Files

`files(dir, access)` grants the directory tree under `dir`, a path without a link in it, which
`build()` opens and holds. A path operation inside a grant is allowed when:

1. the path, made absolute against the current directory and normalised lexically, is beneath
   a granted directory with enough access (`ReadOnly`: open for reading, metadata; `ReadWrite`:
   everything), and
2. the kernel resolves it without following any symbolic link or `..`: the open is done as
   `openat2(dir_fd, relative_path, RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
   RESOLVE_NO_MAGICLINKS)` beneath the granted directory's descriptor, the same mechanism as
   [`fs::Root`](../../src/fs.rs). A link planted inside the granted tree that points outside
   it is refused by the kernel during the open itself, with no window between check and use.
   That is a refusal like any other: counted, and in the journal with the path as it was given.

**No link anywhere**, also where it would stay inside, and also in the path of a rule. Followed when
the grant is built, a link would decide what the rule gives, and work under another grant that may
write to a directory on the way can have left it there. And such a rule would never match: the work
uses the path as the rule has it, which goes through the link. So `build` refuses it and says where
it leads: "write where it leads: `files /srv/app/releases/42 read-only`" (not under another grant,
whose work would so learn it). What that costs is in the [guide](../guides/grants.md#links). Links
that stay beneath the directory can be allowed later; none that leaves it will be.

**What `build` refuses besides**, each with what to write instead, as a rule that gives something else
than it says is an error and never a warning:

- a path with a second spelling (relative, `.`, `..`, an empty name, a slash at the end), and a file;
- `/`; `/dev`, `/proc`, `/sys` and what is beneath them (but `/dev/shm`), by their names, so that a
  refusal offers no such rule either; and a directory that is on a file system of the kernel, or has one
  mounted at or beneath it: proc, sysfs, the devices, cgroups, debugfs and others whose files are no data
  that somebody wrote (`KERNEL` in `src/grant/paths.rs`; the list may grow). They give the memory and the environment of
  the process, the disks, and the settings of the machine. That is read from `fstatfs` and from the
  thread's mount table when the grant is built, by the device of the directory and by the paths of the
  mounts beneath it (`devtmpfs` says of itself that it is a `tmpfs`). Where `/proc` is not mounted there is no table, and no
  `files` rule builds, except under another grant that covers the directory (that one was looked at).
  Mounts are not refused altogether (`RESOLVE_NO_XDEV`): containers mount single files, and no rule could
  reach those;
- a program whose path leads through `/proc`, `/sys` or `/dev` (but `/dev/shm`), or through proc
  mounted elsewhere, links followed. `/proc/self/fd/7` is what this process has open there, and work that
  may read a file can open it until it gets that number: the rule would be one for every file that the
  work may read. `/proc/self/exe` is another program in each process. No refusal offers such a rule, and a
  learning run writes none;
- more than 1024 rules. Each check goes through those of its kind, and each directory is a descriptor held
  open. A rule that is given twice is kept once, and a directory for reading and for writing opened once;
- *less beneath more*: `read-only` beneath a `read-write` directory of the same grant takes nothing
  away, and neither would a rule for a socket or a program there mean what it says, since the work
  can put another in its place. Nor for a program that lies there by another path, as a single file that
  is mounted from there. (Two things are not seen. A hard link: the program is then the same file under
  two names, and nothing says where the other one is. And a file system that is made of files which
  lie there, and has the program: an overlay with a layer there, a mounted image, a FUSE mount such
  as `bindfs`. In a plain `chroot`, whose table of mounts has no line for `/`, a mount of a directory
  that holds the chroot itself is not seen either.) One error names all the `read-only` lines; a socket or a
  program is named by itself. Of another grant beside this one that
  may write there nothing is said: which others exist depends on the order in which the service builds
  them.

A file is never created with the set-user-ID or set-group-ID bit in its mode under a grant: whoever
starts it would run it with the rights of the service, long after the work has ended.

A relative path is made absolute once, and what is opened is that path: another thread may change
the process's directory at any moment. That holds for the path of a Unix socket and for the
directory of an [`fs::Root`](../../src/fs.rs) as well.

On Linux an operation by path under a grant takes a fast path first: when the absolute path's
bytes begin with a granted directory (with a `/` after it) in every grant in force, none of
them in audit mode, it is made beneath the deepest such directory with no lexical walk at
all. The kernel resolves the rest, `..` included, and refuses with `EXDEV` (reported as
`GIONG-E0053`) a path that would leave the directory, so `dir/sub/../x` stays allowed and
`dir/../etc/passwd` does not. Other paths go through (1): those with an audit grant in force,
and those with a `..` where a grant has several file rules, since the path may leave the
directory of one rule for that of another. The order of the rules does not matter.

For a path with `..` the kernel answers `EAGAIN` when any rename on the machine raced with the lookup,
and giong tries again, up to 128 times. Beside three processes that did nothing but rename, that was
enough for each of 5.9 million opens of a path with 20 `..`. With 100 of them 1.6% of the opens failed
with that error, so write a path without `..` where many files are renamed all the time.

Both hold for every operation by path of `giong::fs`, on both Linux drivers and on macOS:

- *Opens* go beneath the descriptor: `openat2` on io_uring and on epoll; where a seccomp
  profile hides `openat2`, a walk of one component at a time with `O_NOFOLLOW`, which goes back
  for a `..` only to directories it came through; on macOS `openat` with `O_NOFOLLOW_ANY` (a
  `..` is taken by the path's text before).
- *Metadata* is an `O_PATH` open beneath the descriptor and a stat of what it opened (macOS:
  `fstatat` with `AT_SYMLINK_NOFOLLOW_ANY`). `metadata` of a link is refused, as following it
  would be; `symlink_metadata` describes it.
- *Removals, renames and new directories* open the directory that holds the name beneath the
  descriptor, then act on the one name in it (`unlinkat`, `renameat`, `mkdirat`), so a
  directory swapped for a link between the check and the change leads nowhere.
- The granted directory itself is read, not changed: removing or renaming it changes its
  parent, which the rule does not cover. Creating it reports that it exists.
- With grants in audit mode in the chain, the deepest rule of the grants that refuse holds the
  operation. Only when every grant in force audits is it made by path.
- Every grant in force has to hold the directory that the operation is made beneath, and not only one of
  that path: a grant built outside another may have found a different directory there, if it was replaced
  in between. For the same path the devices and inodes are compared, and for a rule further up the
  directory is looked for once beneath the one that it holds. Where they differ the effect is refused.
- A [`fs::Root`](../../src/fs.rs) opened under a grant is checked where it is, also after the
  process changed its directory. One made **outside** is a descriptor handed in, but its opens
  are still checked against the path it was opened by.
- `Grant::builder().files(dir)` under another grant needs that grant to read `dir`, and `run` needs it
  to allow the program: building a grant is not a way to ask what exists.
- What companion crates open, make or replace by path (`Builder::record`, the files and socket files
  of the companion crates) goes through no link either, and is made beneath the same descriptor. A
  refusal, and its entry in the journal, name the path as it was given. The link is named only where
  it is in a granted directory, where the work may look anyway.

*Windows* has no open beneath a handle in the standard library. giong opens each directory of
the path in turn without following reparse points and without sharing deletion, holds them
until the operation is done, and compares the path as the file system does (case, `\\?\`
prefixes). That is checked by compiling and clippy only. So **on Windows `build` refuses `files` and
`connect_unix`** (`GIONG-E0059`) until the part of `tests/grant_escape.rs` that is about files has been
written for Windows and has passed there: work under a grant opens no path of its own, and is given
the `File`. The columns for Windows below say what is built, for the day the rules are allowed.

*`grant::check`*, for code that opens a path by itself, cannot hold a directory for its caller. So it
says `Ok` only where the kernel would go to the granted file now: the path has to be absolute and
without `..`, no part of it may be a link, the last one included, and the directory at the rule's path
has to be the one that was opened when the grant was built (by device and inode; Windows has no such
numbers here, and only looks that a directory is there). `docs/link/../x` is
`docs/x` by its text and a file elsewhere for the kernel; a relative path starts somewhere else in a
command with a directory of its own. `Effect::write` is refused for the granted directory itself, as
`rename` and `remove_dir` are: a caller that removes `root.join(name)` must not lose `root` by an empty
name. Where a link leads that the caller makes at the path is not looked at.

*Unix sockets* are named by paths, and neither `bind` nor `connect` takes a directory.

- **Bind.** A process with an effect manifest (`Builder::effects`) asks it for the socket's path
  too, as for every other file, before `sandbox::seal()` has told the kernel. Under a grant, giong
  opens the directory of the new socket beneath the granted one, without following links. On Linux it
  then binds in that open directory, by the path `/proc/thread-self/fd/7/app.sock`: whatever other work does
  meanwhile to the directories on the way, the socket is made in the one that was checked. (Up to its
  first release giong bound by the path that was asked for where nothing could change where that
  leads. To tell that takes every mount and every grant of the process, and the answer was wrong
  again and again: for a directory that is mounted twice, or in the mounts of another thread, and for a
  rename that is still on its way when the grant it was made under is gone.)
  The kernel keeps what `bind` was given as the socket's address. `local_addr` of the listener or
  datagram socket gives the path that was asked for, if an address has room for it (107 bytes), but
  `peer_addr` of a client, `local_addr` of an accepted stream, the sender of a datagram, `ss -xl` and
  `/proc/net/unix` give the other. That one says nothing outside the thread that bound the socket: who
  answers a datagram by it sends to what is open by that number in the own process, which
  `UnixDatagram::send_to_addr` and `connect_addr` refuse. Bind a datagram socket that expects answers
  outside the grant, and hand it in. In the same way `activated_sockets` under a grant refuses a socket
  that an earlier process bound under one: take it where the program starts. Of the path only the name
  counts, which can always have 80 bytes and with a small number of the descriptor up to 84. Without
  `/proc` a bind under a grant is refused.
  macOS has no path for an open directory. There giong binds by the path itself, when no live grant in the
  process lets work write to a directory above the socket's own, each told by device and inode, and
  refuses otherwise, as well as on a way through more than 64 directories. What it does not see is a
  rename that was started under a grant which is gone by now, and a grant for `/System/Volumes/Data`
  or a directory right beneath it, where `/Users`, `/Applications` and others lie by a second path:
  grant them by the first.
- **Connect.** The rule is the path, compared as text, and no part of it may be a link: `build` refuses
  one that is there, and says where it leads. On Linux each connect or send opens the path without
  following links (`O_PATH`) and goes to the open socket through `/proc/thread-self/fd`, so that a link moved
  onto the granted path leads nowhere (`GIONG-E0053`). macOS and Windows have no name for an open
  socket file: macOS looks for a link at each connect, and a link that takes the socket's place between
  that look and the connect is followed; Windows does not look. A socket that is not there yet is fine.
- What stays possible everywhere: work that may write to the directory of a granted socket can
  move *another socket of the same tree* onto the granted path, or bind one of its own there. A rule
  for a socket beneath a read-write directory of the same grant is refused for that, also where that
  is by another path which the directory has, by a bind mount or a volume of a container. (Not so for a
  grant built under another, which is told nothing of the machine's mounts.)
- So grant sockets in directories that no granted work may write to, under another grant neither.

### Programs

`run(program)` is an absolute path of a file that exists, compared with what the work gives to
`Command::new`. A name that `PATH` would be searched for does not build ("write the path:
/usr/bin/wc"), nor does a program that a read-write directory of the same grant is on the way to, links
followed and by whichever path of that directory. The links on the way to a program are followed otherwise (`/bin/sh`, `/etc/alternatives`):
they are the system's, and what counts is who may change them.

What the program does is not checked, so a command says as little as possible about it. Under a grant
it may leave a variable out, or keep the value that this process has; **a new value is refused**,
whatever the variable. `LD_PRELOAD` and `DYLD_INSERT_LIBRARIES` are the known ones, but `BASH_ENV`,
`PYTHONPATH`, `GIT_SSH_COMMAND` and `NODE_OPTIONS` do the same, and a list of them has no end. The
directory it starts in is free, since the path of the program is absolute. Arguments are not looked
at: a rule for one that runs other programs, or that takes a file to read settings from, is a rule for
every program. A script with a `#!` line is started by the kernel with the interpreter that the line
names, and no rule is asked for that one: whoever reviews a manifest looks into the script.

### Every function with an effect

What was looked at to say that nothing is missed: each public function of the workspace that
can resolve a name, connect, bind or listen, send a datagram, act on a path, start a process or
take a descriptor. "yes" is a check with the grant chain of the caller; the test that tries it
under a grant of nothing, or the way out it had, is in `tests/grant_escape.rs` unless named.
io_uring and epoll share the check, which is made before the operation reaches a driver; the
last column is where they or the systems differ.

| Function | Checked | Checked with | Linux io_uring, epoll | macOS | Windows |
|---|---|---|---|---|---|
| `net::lookup_host`, `Resolver::lookup_ip`, a name in any `ToSocketAddrs` | yes | the name and port, before a query | same | same | same |
| `TcpStream::connect` | yes | the name, then special addresses; or the address | same | same | same |
| `TcpListener::bind`, `bind_balanced` | yes | the local address | same | same | same |
| `UdpSocket::bind` | yes, but for port 0 | the local address | same | same | same |
| `UdpSocket::connect`, `send_to`, `send_to_with`, `send_segments_to` | yes, each datagram | the address | same | same | same |
| `UdpSocket::send_to_with` with `SendOptions::answers` (hidden, for giong-quic) | no | what `recv_heard` gives for a datagram that came to a socket whose grants let it listen there (`src/net/heard.rs`); of an address alone, as `send_to` | same | same | same |
| `TcpStream`, `UdpSocket`, `File`... `::from_std`, `PipeReader::from_owned_fd`, `recv_with_fds` | no | a descriptor in hand is a capability | - | - | - |
| `ResolverConfig::system`, and the lookups that go by it | no | the machine's own resolver configuration, read for a lookup: `/etc/resolv.conf` and `/etc/hosts` | same | same | what the network adapters report, and the hosts file |
| `net::activated_sockets` | yes | each socket's own address | same | not there | not there |
| `UnixListener::bind`, `bind_addr`, `IpcListener::bind` | yes | the directory entry; abstract: refused | in the open directory | by the path where no granted work can change where it leads, refused elsewhere | each directory held |
| `UnixDatagram::bind`, `bind_addr` | yes | the same | same | same | not there |
| `UnixStream::connect`, `connect_addr`, `ipc::connect` | yes | the path as text, no link followed; abstract: refused | the socket opened without following links | links looked for before | the path as text |
| `UnixDatagram::connect`, `connect_addr`, `send_to`, `send_to_addr`, `send_to_with_fds` | yes, each datagram | the same | same | same | not there |
| `UnixStream::pair`, `UnixDatagram::pair`, `unbound`, `process::pipe`, `stdin`, `stdout`, `stderr` | no | nothing is reached that the process does not have | - | - | - |
| `File::open`, `File::create`, `OpenOptions::open`, `fs::read`, `fs::write`, `fs::read_dir`, `Root::new` | yes | the path; reading or writing by the open flags | `openat2` beneath the descriptor, or the walk | `O_NOFOLLOW_ANY` beneath the descriptor | each directory held, no reparse point |
| `Root::open`, `create`, `read`, `metadata`, `open_root`, `OpenOptions::open_in` | yes | the root's path with the relative one | as `fs::Root` | as `fs::Root` | as `fs::Root` |
| `fs::metadata`, `symlink_metadata`, `DirEntry::metadata`, `file_type` | yes | the path, reading | `O_PATH` open and a stat | `fstatat`, no link followed | on the handle |
| `fs::remove_file`, `remove_dir`, `create_dir`, `rename` | yes, both ends | the path, writing; the granted directory itself: refused | by name in the opened directory | same | with every directory held |
| a hard link, a symbolic link, a change of mode or owner, a watch | - | giong has no such function | - | - | - |
| `process::Command::spawn`, `status`, `output` | yes | the program's path as text, and the variables the command sets | same | not there | not there |
| `Child::signal`, `kill` | no | only its own child | - | - | - |
| `signal::listen`, `Handle::shutdown` | no | they act on the process (stop it), not on the world: a denial of service, which a grant does not address | - | - | - |
| `observe::take_profile`, `take_requests`, `Handle::set_profiling`, `set_request_tracing` | give and change nothing | a worker gathers once, for whoever watches the service: granted work would take it from them, or turn it off (`tests/grant_escape.rs`) | same | same | same |
| `observe::open_file`, `read_file` (hidden, for giong's own crates) | yes, but for the files they are there for | the figures of the process and its machine: `/proc/meminfo`, `/proc/uptime`, `cgroup`, `limits`, `stat` and `status` of `/proc/self`, and the limits and the use of the process's own cgroups. A server that starts under a grant goes by them, and they need no rule. Any other path is asked for as `fs::read` asks. `keep_file`, which has them open for a sealed process, keeps no other under a grant (also `tests/sandbox_seal.rs`) | as `fs::read` | as `fs::read` | as `fs::read` |
| `sandbox::seal`, and `Builder::effects` where no runtime has a manifest yet | refused | the process has one sandbox, and the first to ask chooses it: one that forbids nothing would be the service's too (`tests/sandbox_seal.rs`) | same | same | same |
| `Builder::sandbox` | no | it is that of the new runtime's own threads. Under a grant it does not settle the one of the process | same | same | same |
| `Builder::record`, `replay`, `record::Recording::open` | yes | the path, no link followed | same | same | not there |
| `GrantBuilder::files`, `run` (at `build`) | yes | the directory, reading; the program | same | same | same |
| giong-http `Client`: requests, redirects, `preconnect`, `ping_idle_http2`, WebSocket | yes, each request | the origin, and the proxy if there is one; on a kept connection, where it leads: where the grants do not give that address, the request opens one of its own (`giong-http/tests/client_grants.rs`) | same | same | same |
| giong-http `Server::handoff_path` (`unstable-handoff`) | yes | the path, no link followed (unit tests). The file that `handoff_allow_exe` names is not opened: its device and inode are compared with those of the program at the other end | bound and moved into place in the open directory | not there | not there |
| giong-tls `Certificates::*_pem_isolated` | yes | the key file, no link followed (`giong-tls/tests/key_process.rs`) | the key process gets the open file, not its path | not there | not there |
| giong-tls's launch helper (hidden, for giong-gateway) | yes, when it is started | the program of each engine and the variables it gets, as for `Command`, and the address it is to listen on (unit tests) | same | not there | not there |
| giong-tls `with_system_roots` | no | the machine's own trust store, read for the client | - | - | - |
| giong-postgres, giong-mysql, giong-redis: a file in a URL | yes | the path, no link followed (unit tests) | opened beneath the descriptor | same | each directory held |
| giong-postgres, giong-mysql, giong-redis: `connect` | yes | through `TcpStream`, `UnixStream` | same | same | same |
| a database `Pool`, a Redis `Cluster`, the `Listener` of a PostgreSQL pool | by the grants it was **made** under | each connection it opens, whichever task needs one: handed to granted work, it is a capability for its server. A refusal goes to the task that met it and is not kept (`grants.rs` in the tests of each crate) | same | same | same |
| a `Client` of one server | no | a value handed in is a capability for that server | - | - | - |
| giong-grpc clients, giong-web's OTLP export | yes | through giong-http's client | same | same | same |
| giong-http `Acme::start` | by the grants it was **started** under | the state directory, no link followed: made, read, locked and written, for the answer to a handshake as for a renewal (`giong-http/tests/acme.rs`). Its requests to the authority go through the client | in the open directory | same | each directory held |
| giong-durable `FileJournal::open` | by the grants it was **opened** under | the journal's file and the one that takes its place when it is rewritten, no link followed, whichever task writes the entry that has it rewritten (`giong-durable/src/file/tests.rs`, `tests/context.rs`) | in the open directory | same | each directory held |
| giong-durable over a pool | by the grants of the pool | the connection that renews the lease of an engine while its pool is full as well | same | same | same |
| giong-mcp `Config::start` | yes | the address, or the socket's path, no link followed (`giong-mcp/tests/mcp.rs`) | made and removed in the open directory | by the path where no granted work can change where it leads, refused elsewhere | each directory held |
| a tool, prompt or resource of giong-mcp-server | by the grants of the server | the crate opens nothing itself: the handler runs on the task that serves its call, or on one started there (`giong-mcp-server/tests/grants.rs`) | same | same | same |
| giong-quic `Endpoint::client`, `server` | yes | through `UdpSocket::bind`, and for a server on port 0 the local address too, which that does not ask about; the server's datagrams go where its clients' came from. The task that drives the endpoint after another one panicked has the same grants and the same socket | same | same | same |
| giong-quic `Endpoint::connect`, `connect_early` | yes | the address, before anything goes there (`giong-quic/tests/grants.rs`). The endpoint's driver sends, each datagram checked by the grants the endpoint was made under: `connect` asks those as well, so that it fails at once where nothing would go out | same | same | same |
| giong-gateway: a request to an engine | yes | through giong-http's client. A refusal does not count as a failure of the engine. A request waits for the engines that it may ask as if there were no others, and none of the others is started for it. The refusal is its answer where it may ask none, and says to the client of the gateway that there was one, not what the grant allows (`giong-gateway/tests/grants.rs`) | same | same | same |
| giong-gateway: the health of an engine, the start of one (`Launch`) | by the grants the gateway was **made** under | the address of the engine, and the program with its variables (same tests) | same | same | same |
| giong-gateway: its configuration, keys, receipts and log of jobs; giong-cli, giong-grpc-build | **no** | they have no grants feature: their own file and process work (`std::fs`, `std::process`) is that of the program that runs them | - | - | - |

A companion crate checks the effects of its own (the requests of giong-http's client, the
address of giong-mcp) in every build, with giong's `unstable-grants` alone to turn the grants on.
Cargo gives a crate no way to see whether a feature of its dependency is on, so one that had a
feature of its own for its checks would be unchecked when somebody forgot it, and nothing would say
so. What a companion crate asks with is public (`grant::check`, `Effect`, `is_refusal`) or in the
hidden module `giong::companion`, whose items do nothing in a build without the feature. The
`unstable-grants` of giong-http, giong-tls and the database clients is for secrets alone, and that
of giong-mcp for its `grants` tool.

### Secrets as handles

A `Secret` holds bytes (zeroed on drop, `Debug` prints only its name). The trusted code that
builds a grant binds each secret to destinations: `.secret(&key, "api.example.com:443")`.
Granted code gets a handle, never the bytes:

```rust,no_run
use giong::net::TcpStream;

async fn ask(request: &mut Vec<u8>) -> std::io::Result<TcpStream> {
    let key = giong::grant::secret("WEATHER_KEY")?; // SecretRef, GIONG-E0054 if not granted
    let stream = TcpStream::connect("api.weather.example:443").await?;
    key.reveal_to(&stream, |bytes| request.extend_from_slice(bytes))?;
    Ok(stream)
}
```

`reveal_to(conn, f)` gives `f` the bytes only when `conn`'s destination matches a destination the
secret is bound to; otherwise `GIONG-E0054`. giong records a connection's destination when it
connects by name inside a grant that has secrets (recording it costs an allocation, which work
without secrets does not pay); a connection made elsewhere has none, and `reveal_to` refuses it. A
refusal is counted and logged as every other. `conn` is anything that implements
`grant::Destination`, a trait whose only method returns a `&Peer`, which only giong can make:
giong-tls's `TlsStream`, giong-http's client connection and the database clients implement it by
returning their TCP stream's peer. The companion crates take a `SecretRef` where they take a
credential, so the bytes go from the `Secret` into the connection's write buffer without passing
through tool code at all (see [Companion crates](#companion-crates)).

The guarantee is about where the program **routes** the secret, which is what a prompt
injection controls: a tool that is told to send the key to `attacker.example` cannot, because
that connection's peer does not match. Code that deliberately copies the bytes out of `f` gets
them; that is visible in review, and `unsafe` code can read process memory anyway (see the
threat model). Nor is it about who listens on the way: the bytes go over whatever the connection
is, and over one without TLS (`http://`) in clear. Bind secrets to ports that speak TLS.

### Companion crates

Each has an `unstable-grants` feature (off by default), which is for secrets alone and turns on
giong's:

- **giong-tls**: `TlsStream` implements `Destination`. The client side says where it goes
  only when `TlsConnector::connect` was given, as the server's name, the host its TCP
  connection was made to by name (case and a trailing dot aside). Otherwise a server sharing
  the address (a CDN, a virtual host) could present its own valid certificate for another
  name and receive a secret bound to the first. The server side never says.
- **giong-postgres, giong-mysql, giong-redis**: `Config::password_secret(SecretRef)`. The
  password is revealed to the connection (TCP, or TLS as above; never a Unix socket) when the
  server asks for it, PostgreSQL only then, MySQL and Redis at the start of logging in; a
  refusal fails the login with `ErrorKind::Auth` and `GIONG-E0054` in its source. A password
  given with `Config::password` is used first. A pool's connections reveal it each time they
  log in, so a pool made under a grant keeps that grant's binding.
- **giong-http's client**: `RequestBuilder::header_secret(name, SecretRef)`. The value is
  revealed for each connection the request goes over (HTTP/1.1 and HTTP/2; the HTTP/2
  connection keeps its TCP or TLS stream's peer), only when the request names the bound host
  (a `Host` header naming another host on the same server is refused, or the secret would go to
  whoever that is; of several, each has to name it, as HTTP/1.1 sends them all. This is about
  requests with a secret: a rule says which hosts are connected to, and not which of the sites
  behind one address a request asks for). Connections opened for
  work whose grants have secrets are pooled apart from the others, which do not know where they
  go: a client that was used before the scope works inside it, and `max_connections_per_host`
  holds for each of the two pools. Such a request does not use HTTP/3 (a QUIC connection does
  not say where it goes yet). Through a proxy it is refused before anything is sent, whatever the
  secret is bound to: the proxy reads the request, or takes the bytes of a tunnel where it likes.
  A redirect to another origin drops the header, as it drops `Authorization`. `Host` cannot be a
  secret header.

Tests: `giong-tls` (the TLS name must match the TCP host), `giong-http/tests/client_grants.rs`
(HTTP/1.1, HTTP/2 over cleartext and TLS, by address, a `Host` naming another host, a client
that was used before), and one test per database client against its real server
(`tests/*/grants.rs`).

### Audit mode

`Grant::builder(label).audit()` refuses nothing: each effect it would refuse is in the journal with
the verdict `Audited`, and each rule that is missing is one JSON line on stderr:

```json
{"giong":"grant-audit","grant":"plugin:docs","rule":"files /srv/docs read-only","for":"open /srv/docs/a.md"}
{"giong":"grant-audit","grant":"plugin:docs","rule":null,"why":"/srv/docs/x is a symbolic link"}
```

`rule` is a line that `GrantBuilder::rules` takes, by itself, as things are now: it is written by what
writes `Grant::rules`, and `build` is asked about it first. `for` is the first effect that needed it. It
is `null` where there is none, and `why` says so: a path through a link (also beneath a granted
directory), a directory that another took the place of, a file directly in `/` or in `/dev`, `/proc` or
`/sys`, a program without a path, a variable with a new value, a link-local address or a metadata
service, an effect that another grant in force refuses.

A name has its line when it is looked up, before anybody knows where it leads. So one that leads into a
private network has two, `connect` and then `connect_private`, of which the second is enough; one that
leads to this machine has one more, for the address (`localhost` has not: its rule gives loopback). The
addresses that the lines give are then known, as they would be under those rules, and a connect to one
that was looked up writes nothing.

The lines are a draft. **What the work tried is not what it needs**: its input chose the targets, so
someone reads them before they go into a grant. The same holds for the rule that a refusal names,
which is the same line, and for that in the journal (`Decision::rule`, and `rule` in giong-mcp's
`grants` tool).

What has nothing to reveal fails in this mode too: a secret no grant has, a connection that does not
say where it goes.

Each rule is one line on stderr for each label, however often it is missed, and there are at most 1024;
one more says for each label that there would have been others. The grants built under one that
refuses share 1024 of their own, whatever others are built around them, so that such work uses up none of the
program's. A line that nobody reads, as stderr is closed, is lost, and nothing else happens.

### Refusals in the errors of companion crates

The error of a refusal has a source of a private type, and `grant::is_refusal` looks for that along
`source()`: through any wrapper that passes its source on, whatever crate it is from. A code that
someone else puts on an error of their own is no refusal. So each companion crate passes it on, with a
test in each:

- **giong-http, giong-postgres, giong-mysql, giong-redis, giong-quic, giong-tls, giong-mcp, giong-web**:
  the error has the `io::Error` as its source, also when advice or context was added to it. A search
  for the primary of a Redis Sentinel ends at once where a grant refuses every sentinel, or the
  primary and there is nothing else to wait for. Where a sentinel is out of reach, or names a server
  that is down, it goes on, as that one may name another. Then the error is that the time is up, with
  the refusal in its text and not as its source: the same may work a moment later.
- **giong-grpc**: a `Status` that a grant is behind is `INTERNAL`, with `error_code()` `GIONG-E0053`. Not
  `UNAVAILABLE`, which asks the caller to try again, and not `PERMISSION_DENIED`, which would speak of
  the rights of whoever called. The refusal is its source on this side of the call only: a handler that
  passes the status on sends its message, as with every other.
- **giong-durable**: the error of a refused journal has it as its source. What a *step* or a workflow
  fails with is written to the journal as text, and reads back as text after a crash. So it is text
  from the start, and `is_refusal` says `false` of it: a workflow that asked would otherwise take
  another way when it is run again than it took the first time. Ask inside the step.

## Journal

Each check that runs under a grant is a decision: the effect, the target, the verdict, the grant's
label. Decisions go to the grant log. Durable workflows (giong-durable) are not a destination: a workflow runs in the
context its engine was opened in, before and after a crash, not under the grant of the task that
started it. A grant that should bind it is entered in the workflow's own code, which runs again
when it is resumed.

**The grant log.** A refusal, and an effect a grant in audit mode lets through, is kept in an
in-memory ring of the last 1024 per process (`giong::grant::decisions()` takes them,
`recent_decisions()` leaves them). Of a target, or a label, longer than 1 KiB it keeps the first
KiB and the length: what is refused is often what somebody sent, and a thousand hosts of a
megabyte each would be the process's memory.

Work under a grant reads the part about itself: what was decided under all of the grants it runs
under, by any of them, for work under further grants inside too. It takes nothing out, since its
own refusals are what the code that granted it wants to see: read the journal outside the grants.
`grant::live()` gives such work only the grants it runs under.

The label of a grant that granted work builds starts with those of the grants that hold the work,
the oldest first (`service/tenant:42/its own`), so that no entry can pass for another tenant's, in
whatever order the work puts them. (Of more than eight, the oldest eight: those the work was given
are older than those it builds.) Such work can still push old entries out by being refused 1024
times. The counts stay: a refusal counts for every grant in force that refuses anything, and not
only for the one that refused, which may be one the work made for itself.

A grant that is built once and shared by several pieces of work, which each have a grant of their
own around it, was built under none of these. What it refuses is written down after the labels of
those in force (`tenant:42/plugin`), or an entry would not say whose work it was.

An allowed effect is only counted, on the innermost grant (`Grant::stats()`: allowed, refused,
audited): the first prototype logged every allowed effect too, and the lock, the clock read and two
string copies that cost were most of a check (measured: +3,700 instructions per connect by address
before, +290 after).

## giong-mcp

A read-only tool, `grants` (giong-mcp's `unstable-grants` feature), lists the grants alive in the
process (`grant::live()`: label, rules as `Grant::rules()` writes them, allowed, refused and
audited counts) and the latest decisions (`grant::recent_decisions()`, which leaves the journal as
it was), refusals first, newest first. (A giong-mcp started under a grant answers under it, and so shows that grant's part.)
An agent debugging "why did my tool fail" reads the refusal and the rule that would fix it, in the
same place it already reads tasks and slow requests. Grants are never created or widened through
MCP: giong-mcp only reads (its existing rule).

On the tool-call boundary, giong-mcp-server, the library an MCP **server** is written with, could
attach a grant to each tool (see [What may come after](#what-may-come-after)), so that the policy layer of
CaMeL/Progent (which decides the grant from the trusted query) and the runtime layer (which enforces it
on every effect) meet in one place.

## Kernel backstop

Linux's mechanisms act on kernel tasks (threads): Landlock domains, per-task io_uring
restrictions (Linux 7.0), io_uring cBPF filters (7.0; `CONNECT` populated from 7.2), seccomp.
A giong worker is one thread running many giong tasks, so the kernel cannot enforce one task's
grant while the next task on the same thread runs under another. The backstop therefore has two
shapes:

1. **The process ceiling.** `Builder::effects(Grant)` gives the process an effect manifest: the
   union of what its work may touch, written as one grant (`GrantBuilder::rules` reads the text of a file).
   `sandbox::seal()` (`src/sandbox.rs`) turns it into kernel rules for every thread: Landlock
   filesystem rules for its directories and Landlock network rules (ABI 4, TCP connect and bind by
   port) for its ports; and where every connect rule is an address or a range, a cBPF filter on
   io_uring's `connect` (7.2.11 and newer) keeps to those. Code that bypasses giong is then held to
   the manifest, which is what a compromise of the whole process could reach anyway. Host names
   cannot be enforced in the kernel, which sees only addresses: that is giong's layer. A later
   `Builder::grant_ceiling(Grant)` could be the outermost grant of every task as well, and the
   opcodes the rings may use could be taken from it (no `IORING_OP_OPENAT` at all when it grants no
   files).

2. **Confined lanes** (not built). A confined form of `g.scope(work)` runs the work on a dedicated
   thread of a confined pool, whose Landlock domain and io_uring task restrictions are derived
   from `g` itself: per-scope kernel enforcement, for the cost of a hop to another thread and a
   ring of its own. The fork-template sandboxes of the research report (#5) extend this to a
   separate process when even memory must be isolated.

## Rules as text

`Grant::rules` writes the rules, `GrantBuilder::rules` reads them (`src/grant/text.rs`). One rule a
line: the name of the builder's method and its arguments. All but comments is ASCII.

```text
text    = { line (LF | CRLF) } [ line ]
line    = [ blank ] [ rule ] [ blank ] [ "#" comment ]     "#" only at the start or after a blank
rule    = "connect" blank target
        | "connect_private" blank name ":" port
        | "connect_unix" blank path
        | "listen" blank ip ":" ( "0" | port )             IPv6 in [ ]
        | "files" blank path blank ( "read-only" | "read-write" )
        | "run" blank path
target  = host ":" port         port = 1 to 65535 without sign or leading zero, or "*" for any
host    = name | "*." name | IPv4 | IPv4 "/" 0-32 | "[" IPv6 "]" | "[" IPv6 "/" 0-128 "]"
blank   = ( space | tab )+      before a word at most 16 columns wide, a tab being 8
path    = bare | '"' { quoted } '"'
bare    = visible ASCII, but not  "  #  \
quoted  = bare character | space | "#" | \\ | \" | \xNN    NN: two digits, 0-9 a-f
```

A manifest is reviewed by people, and what they see has to be what is granted. Unicode has letters that
show as a blank, letters that reorder the rest of a line, and letters that look like others, and which
character is a letter changes with the compiler. So:

- What the reader does not know is an error, with the number of its line: an unknown first word, a word
  too many, an access that is none. An older giong refuses a newer manifest and does not read half of it.
- A path has one spelling: absolute, without an empty name, `.`, `..` or a slash at its end, also in code.
  Every byte that is not visible ASCII is `\xNN`, and only those are: `"/bin/\x73h"` is refused.
- Control characters (but the tab), bidirectional controls and line separators are refused everywhere,
  comments included.
- A word more than 16 columns to the right of what is before it is refused: an editor shows the start of
  a line, and a rule behind two hundred blanks was granted and not seen. Before a comment, and at the end
  of a line, blanks hide nothing.
- There is no `~`, no variable, no `include` and no version line. The label, audit mode and secrets are
  not in the text, and have a message of their own.

`giong sandbox check` has a reader of its own (`giong-cli/src/grant_rules.rs`), since the command is not
built with giong. `tests/manifests/` holds what both have to take, and to refuse, and the fuzz target
`grant_rules` holds the two against each other.

## The stable API

Everything of `giong::grant` is a draft today. This is the part that is to be promised for the rest of
1.x, once there is a feature `grants` for it, and the reason for each decision. One rule decides most of
them: **what is refused now can be allowed later, and what is allowed now stays allowed.** So where a
rule could be read in two ways the first version takes the stricter one, and the error says what to write
instead.

| Item | What it is |
|---|---|
| `grant::check(Effect) -> io::Result<()>` | the check, for companion crates and libraries with effects of their own. In every build: without the feature it is `Ok(())` |
| `Effect` | opaque, in every build: `connect(addr)`, `connect_unix(path)`, `listen(addr)`, `read(path)`, `write(path)`, `run(&std::process::Command)` |
| `grant::is_refusal(&dyn Error) -> bool` | whether a grant refused, behind whatever wrapper, in every build |
| `Grant` | an immutable set of allowed effects; `Clone + Send + Sync` |
| `Grant::builder(label) -> GrantBuilder` | the one way to make a grant |
| `GrantBuilder::connect(&str)` | `"host:port"`, `"*.suffix:port"`, `"host:*"`, `"[v6]:port"`, `"1.2.3.4:port"`, `"10.0.0.0/8:port"`, `"[fd00::/8]:port"` |
| `GrantBuilder::connect_private(&str)` | a host name or `"*.suffix:port"` that may lead into a private network too |
| `GrantBuilder::connect_unix(path)` | one Unix socket path |
| `GrantBuilder::listen(&str)` | a local address a listener may bind (`"127.0.0.1:8080"`, and port 0 for any free one) |
| `GrantBuilder::files(dir, Access)` | a directory tree, `Access::ReadOnly` or `Access::ReadWrite` (`#[non_exhaustive]`, without an order) |
| `GrantBuilder::run(program)` | a program `process::Command` may start |
| `GrantBuilder::rules(&str)` | rules as text, one a line, added to the others; see [the text form](#rules-as-text) |
| `GrantBuilder::audit()` | refuse nothing, say which rules are missing |
| `GrantBuilder::build() -> io::Result<Grant>` | `GIONG-E0059` naming a rule that is not taken, its line in a text, and what to write |
| `Grant::rules() -> String` | the rules as one text, which `GrantBuilder::rules` reads |
| `Grant::scope(&self, impl FnOnce() -> F) -> GrantScope<F>` | call work under the grant and those in force |
| `GrantScope<F>` | the future of that: `Send`, `Sync` and `Unpin` if the work's is |

### The promise

It is in [STABILITY.md](../STABILITY.md#capability-grants), and takes effect with the feature. It is worded
against the *documentation* of a rule and not against its behaviour, since a rule that builds must be able
to work in more cases later. A directory whose files are reached through a link that stays inside is
refused today and may be opened one day; that is still "what lies beneath the directory".

Promised, each with a test:

- every grant around the work has to allow an effect;
- an effect that was refused did not start;
- work that outlives its scope keeps its grants until it ends;
- no path leaves a granted directory, through a link or otherwise;
- a directory that takes the place of a granted one is not covered;
- a UDP socket bound to port 0 needs no rule;
- handles opened outside may be used inside.

Left open on purpose, so that nobody builds on it: which of several grants a refusal names; the text of
messages; which rule `build` names when it takes several of them not; how long resolved addresses are known; how many audit lines there are; the order of the lines in
`Grant::rules`; that a link which stays inside is refused; whether the files of a directory that was
replaced can still be reached.

### Why it is as it is

- **`check`, `Effect` and `is_refusal` are in every build.** Cargo gives a crate no way to see whether a
  feature of its dependency is on. A library with a feature of its own for its checks is unchecked when
  somebody forgets it, and nothing says so. The feature stays off by default because of what it costs a
  program without a grant ([Cost](#cost)). Until grants are stable they are `#[doc(hidden)]` in a build
  without the feature, with `Code::GrantInvalid`: neither a reader nor the semver gate takes them for a
  promise there.
- **`Effect` is opaque.** A variant with public fields can never get another field. `read` and `write` are
  two functions, since a `bool` at the call is where the mistake happens, and `run` takes the command,
  since its variables are part of the answer. A *name* has no effect of its own: code that connects by
  itself looks it up with `net::lookup_host`, which asks the grants, and asks `check` about each address.
- **One `connect` for hosts, addresses and ranges.** An address and a range are the same thing with
  another prefix, and a rule in code reads as it does in text. A host from a setting can turn out to be a
  range, but whoever may choose it can choose `10.0.0.7` or `*.internal` already: rules are not made from
  such data.
- **A word of its own for a name that leads into a private network.** Whoever answers for the name chooses
  the address, and nobody who reads `connect api.weather.example:443` would see that this gives a host
  inside. It is also the one place where the laxer reading could never be taken back.
- **No rule for every host.** "Any public address" has no settled meaning: the standard library has kept
  `Ipv4Addr::is_global` unstable for ten years because the reserved ranges change, and the machine's own
  public addresses are in no table. Under the promise, a definition that gives too much could be corrected
  only as a security fix. A proxy does not help either: giong-http's client asks for the host of the
  request as well as for the proxy.
- **A program is a path, and its variables are the service's.** A name is looked up in a `PATH` that can
  change, and there is no end to the variables that make a program run something else.
- **`build` compares a program with the rules of its own grant only.** Which other grants exist at that
  moment depends on the order in which the service builds them, and a rule must not build on one day and
  fail on the next.
- **`scope` takes a function**, and calls it at once: see [Grants and narrowing](#grants-and-narrowing).
  Its future has a name, since `Send` and `Unpin` are part of the API, and cargo-semver-checks sees that
  of a named type and not of an `impl Future`.
- **Several grants are nested, and not given as a list**, which would read as "any of these".
- **A rule that misleads is an error and never a warning.** Not errors are a grant without rules, a rule
  twice, and a socket or a server that is not there yet.
- **The text is ASCII and has one rule a line**: see [Rules as text](#rules-as-text).

### What stays behind `unstable-grants`

| Item | What it is |
|---|---|
| `Secret`, `SecretRef`, `grant::secret(name)`, `GrantBuilder::secret(&Secret, "host:port")`, `Grant::secrets()` | secrets as handles, bound to destinations; `GIONG-E0054`. Until a secret goes out only over TLS, to loopback or over a Unix socket, unless a method of its own says otherwise |
| `Destination`, `Peer` | the trait a connection implements to say where it goes; `Peer` only giong makes |
| giong-tls `impl Destination for TlsStream` | when the TLS name is the TCP connection's host |
| giong-postgres, giong-mysql, giong-redis `Config::password_secret(SecretRef)` | the password as a secret |
| giong-http `RequestBuilder::header_secret(name, SecretRef)` | a header value as a secret |
| `Decision`, `Verdict`, `grant::decisions()`, `grant::recent_decisions()` | the journal: refusals and audited effects, taken out or left as they are |
| `Grant::stats() -> GrantStats`, `Grant::label()`, `Grant::is_audit()`, `grant::live()` | what giong-mcp's `grants` tool shows |
| `Builder::effects(Grant)` | the effect manifest of the process, which `sandbox::seal()` gives to the kernel |

What companion crates use beside the public API is in the hidden module `giong::companion`. giong keeps it
working for every companion crate of the same major version: `scripts/companions.sh`, a step of CI's
`semver` job, builds the companion crates of an older release against the current giong, from the release
on that it is told to start with. cargo-semver-checks does not look at hidden items.

### What can be added without a break

All of this is an error or refused now:

| Point | Later |
|---|---|
| `connect` | `connect_public(port)`, the first addition to expect; ranges that touch a special block; several ports and port ranges; `xn--` made by giong |
| `run` | names looked up in `PATH`, variables that a rule names, limits on arguments, a program in a kernel sandbox |
| `files` | links that stay beneath the directory, a rule for one file, exceptions, append only, links in the path of a rule where only the owner can write |
| `listen` | `*`, ranges, names, `listen_unix` |
| `check` | more constructors, `Clone` and `Copy` of `Effect`, a question that writes no journal entry, relative paths, a name to connect to |
| `scope` | `Scope::grant`, a form for code that does not await, a context to carry from a task to a pool's own thread, once a pool outside giong shows which grants it needs there (giong's own connect under the grants they were made under) |
| text | first words and words after a rule that are unknown today, `include`, letters of a table that giong fixes itself, `rules_file(path)` |
| `is_refusal` | a function that gives the missing rule as text |
| `audit` | another place than stderr, a function that is called, more keys in a line |
| the features | on by default; features `grants` of companion crates |

## Cost

Instructions per operation under callgrind (2,000 against 4,000 operations, one io_uring worker,
one rule), the median of three runs, which lie within 28 of each other; Linux 6.18, rustc 1.100.0,
`bench/grants`. "Before" is the prototype this page described first (commit 2930195), measured on
2026-12-24, "now" is with every escape that `tests/grant_escape.rs` tries closed, measured on
2026-12-25 with the same compiler. A grant's cost is a mode inside `Grant::scope` minus the same
mode without it. The prototype entered a grant with a `Scope`, which was about 100 of the
instructions in each column. The totals of every run are in `bench/results/grants/before-2930195/`
and `bench/results/grants/now/`.

| Build or mode | connect by address | connect by name | file open | metadata | spawn |
|---|---:|---:|---:|---:|---:|
| feature off, before | 4,856 | 6,552 | 1,914 | 2,152 | 866 |
| feature off, main (e82f729) | 4,840 | 6,537 | 1,913 | 2,157 | 866 |
| feature off, now | 4,839 | 6,508 | 1,908 | 2,149 | 866 |
| feature on, no grant, added, before | +57 (1.2%) | +67 (1.0%) | +49 (2.6%) | +42 (2.0%) | +32 (3.7%) |
| feature on, no grant, added, now | +109 (2.3%) | +194 (3.0%) | +113 (5.9%) | +144 (6.7%) | +75 (8.7%) |
| inside a grant, added, before | +197 (4.0%) | +339 (5.1%) | +388 (19.8%) | +535 (24.4%) | +335 (37.3%) |
| inside a grant, added, now | +348 (7.0%) | +1,076 (16.1%) | +551 (27.3%) | +2,560 (112%) | +387 (41.1%) |

`bench/results/grants/summary.txt` (2026-11-29) is of an older giong, and does not say which
compiler: it does not compare with these rows.

In CPU time (user and system, runs inside a scope and inside a grant in turn, median of 15 ratios on
a loaded machine), a granted open costs 1.055 times one in a plain scope (quartiles 1.02 and 1.10),
a granted spawn 1.13 times (1.11 and 1.16), a loopback connect by address 1.01 times (0.99 and 1.11)
and one by name 1.00 times (0.97 and 1.07): for the connects, no difference that this shows. This
was measured before the grant followed wakers and results (see
[Inheritance](#inheritance-grants-follow-every-task-unlike-deadlines)), and not again since.

- **Feature off**: `check`, `is_refusal` and what companion crates use do nothing and are inlined, and
  the rest is not compiled, so giong's default build costs nothing. A function that asks `check` before
  a connect, an open or a process start of `std` compiles to the same instructions as one that does
  not ask, and `is_refusal` to `false` (rustc 1.97.0, 2026-12-25). giong's own operations cost what
  they did before these items were in every build: connect by address 4,935 and 4,933 instructions,
  by name 6,849 and 6,846, open 1,913 and 1,912, metadata 2,149 and 2,148, spawn 864 and 864.
  What companion crates keep for a grant (`MadeUnder`, `KeptRefusal` and the like) has no size, so a
  `Status` of giong-grpc and an `Error` of giong-durable are as large as before. Where a crate finds
  its connections another way now, every build has that. A request of giong-http's client over
  HTTP/1.1 takes 16,195 instructions where it took 16,140 (epoll: 16,837 and 16,796), and its future
  has 1,880 bytes where it had 1,856; that of `Client::preconnect` has 432 where it had 400 (with
  `http3` 768 and 608). Connecting with giong-mysql, also through its pool, has 56 bytes more of about
  4,400, connecting with giong-redis 16 more of 5,072, and a command on a `Cluster` 56 more of 5,632
  (`scripts/instr.py`, median of three rounds; rustc's `-Zprint-type-sizes`; 2026-12-26).
- **Feature on, no grant in force**: one thread-local read and a branch per connect, resolve, open,
  bind, process start and spawn, and where the driver or a timer keeps a waker, one more; the rest
  is the compiler inlining differently around the extra branches. When they were taken apart, on
  2026-12-24, 31 to 33 of each column's added instructions were the benchmark's own closure. An
  operation's submission was a call of its own (48, about 20 of which its caller lost), and so were
  `File`'s destructor (41) and a `JoinHandle`'s (26). Tried and not kept, because they cost more or
  changed nothing: boxing the granted path of an open, and an inline hint on `File`'s destructor.
- **Inside a grant**: what keeps the checks at this cost:
  - *Opens*: a byte-prefix fast path (see [Files](#files)) instead of the lexical walk and the rule
    lookup; the kernel resolves `..` beneath the directory descriptor; the `open_how` comes from a
    per-thread free list instead of an allocation; the check is made before the open's future
    starts, so the plain open keeps its one operation type.
  - *Connects by name*: one walk of the grant chain for the name and its resolved addresses
    (`check_name`), which keeps the chain it asked and walks it again only when an address comes
    back that not every name leads to, as for the `localhost` of this benchmark. Judging and
    remembering what the name led to is about 1,010 of its instructions; the DNS lookup under a grant is boxed so the plain lookup's future keeps its size;
    the connect's two paths share one `connect_first`.
  - *Connects by address*: a check for addresses alone instead of the generic one, which loaded
    every effect's fields first.
  - *Wakers and results*: what giong keeps for granted work is kept with the chain. The waker of a
    spawned task is giong's own and needs nothing; any other (of a combinator from another
    library, and of the root future of `block_on`, in which this benchmark runs) is wrapped with
    the grants it belongs to. That is about 100 instructions for an operation that waits, and
    most of what each column gained over the prototype.
  - *Metadata* costs twice what it did. `statx` by a path follows links on the way and has no flag
    that keeps it beneath a directory, so it is an `openat2` of the path (`O_PATH`), a `statx` of
    what that opened, and a close: two operations through the driver instead of one, each with its
    submission, completion and wake. Work that looks at many files under a grant pays it for each;
    `fs::read_dir` gives a file's type without. Doing the open in place, on the worker's thread,
    would save one of the two and block the worker on a slow file system.
  - *Spawns*: the out-of-line wrapper and its allocation. A task spawned under a grant is wrapped
    out of line, as a budget's task is, so each spawned future's poll is compiled once.

  **It misses the 1% target in instructions** (7-41% of each operation's own instructions, and 112%
  for metadata). What could still be saved: the spawn wrapper's allocation (a grant pointer in the
  task header instead would cost every task 8 bytes, granted or not), and per-(grant, host) and
  per-directory decision caches, which would keep a decision past the moment it was made. Neither
  is a clear gain.

## Measuring it

- `scripts/instr.py` with the feature off (must be 0) and on without a grant (within 1%).
- `bench/grants.sh`: loopback TCP connects (by address and by name), file opens, a file's
  metadata and spawns, plain and inside `Grant::scope` (`RULES=10` or `100` for a longer grant
  with the matching rule last); instructions by callgrind and the median wall time of seven runs
  (`ROUNDS=0`: instructions alone, for a machine with other work); `OFF=1` adds the build without
  the feature. Raw data in `bench/results/grants/`: `instructions.tsv` has the total of every run.
- What a rule may say (`tests/grant_paths.rs`): the rules that `build` refuses, with a mount
  namespace for proc and devpts; what `check` answers for a path; a directory that another took the
  place of, for one grant and for two; and each audit line, which is built and tried again
  (`tests/grant_audit.rs`).
- What a grant does (`tests/grant.rs`): each effect allowed and refused; narrowing; names that lead
  to loopback; a symbolic link planted inside a granted directory; a secret revealed to the bound
  host and refused for another; audit mode; the journal, the rules as text and what work under a
  grant sees of others.
- The ways out (`tests/grant_escape.rs`): under a grant of nothing every effect fails with
  `GIONG-E0053` and leaves nothing behind (no connection reaches the listener, no datagram the
  socket, no name the name server, the files outside are as they were); every way to start or drop
  work elsewhere keeps the grant; a name that leads to an address of the cloud's metadata service
  is refused; and paths through links, `..`, `/proc/self/fd`, `/proc/self/root`, two slashes, after
  a change of directory, over a boundary, and with a directory swapped for a link while the
  operations run.
- Later, the research report's measurable win: attack success on an AgentDojo- or MCP-style
  suite whose tools are giong tasks, with grants off and on, including the "tool opens its own
  socket" case that wrapper-only enforcement misses.

## Before it is stable

- *Windows*: the part of `tests/grant_escape.rs` about files runs there, or `files` and `connect_unix`
  stay refused (see [Files](#files)). *macOS*: the escape suite passes there.
- An attack round on the finished state by someone who did not write it. A serious finding leads back to
  the point it is about, and then to another round.
- A feature `grants` that CI tests without `unstable-grants`.
- The first release whose companion crates are kept working, in `scripts/companions.sh`.

Known, and harmless for a decision: an HTTP request on a new connection is counted twice in
`Grant::stats` (the request, then the connect).

## What may come after

None of it is built, and none is promised.

- **giong-mcp-server**: a grant for each tool of an MCP server (`Tool::grant`). Until then the tool
  itself runs its work in `grant.scope`.
- **A ceiling**: `Builder::grant_ceiling`, which goes further than `Builder::effects` (see
  [Kernel backstop](#kernel-backstop)).
- **The recording and durable tasks**: decisions as an event of the recording (`unstable-record`), checked
  again on the replayed inputs, so that a replay whose decision differs is a divergence; and the grant, by
  its label and a digest of its rules, in the journal of a durable task, so that a resume under another
  grant is refused.
- **Confined lanes**, and processes made from a template.
- **The measurement that matters**: how often an attack succeeds on an AgentDojo- or MCP-style suite whose
  tools are giong tasks, with grants off and on, with the case that a tool opens its own socket, which a
  check in the wrapper misses.

## Prior work

- Debenedetti et al., *Defeating Prompt Injections by Design* (CaMeL), arXiv 2503.18813, 2025.
- Shi et al., *Progent: Securing AI Agents with Privilege Control*, arXiv 2504.11703, 2025-26.
- *PACE: Provenance-Aware Capability Enforcement for Tool-Using LLM Agents*, arXiv 2610.01349.
- Obelisk (2026): secrets injected by the host into a Wasm guest's outgoing requests.
- Linux Landlock (ABI 4 network rules), per-task io_uring restrictions and cBPF filters
  (7.0-7.2); giong's 1.6 sandbox (`src/sandbox.rs`).
- Capsicum and the object-capability tradition: holding a descriptor is the right to use it.
